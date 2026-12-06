//! Dynamic runtime value stored by every base lens.
//!
//! Every base lens stores `Value`s, so a single `Database<Value>` can back
//! any declared lens type (`int`, `float`, `str`, `bool`). The db service
//! enforces, per lens, that appended values match the declared type - derived
//! lenses are unconstrained because their type is determined by the
//! expression they wrap.
//!
//! `Codec` is implemented so values can flow through the WAL.  The encoding
//! is a one-character tag followed by the payload:
//!
//! ```text
//! i<int>     i42
//! f<float>   f3.14
//! s<escaped> shello%20world      (space, ':', '%', '\n', '\r' and '\t' are
//!                                percent-escaped)
//! b<0|1>     b1
//! n          n
//! ```
//!
//! The escape set keeps the WAL's newline-framed, whitespace- and
//! colon-separated wire format unambiguous: no encoded payload may contain a
//! line break, a raw space, or a raw colon, or replay would mis-tokenise the
//! record.

use std::io::{self, Read, Write};
use std::sync::Arc;

use crate::expr::Type;
use crate::services::store::Codec;
use crate::services::store::codec::Codec as DiskCodec;

/// Dynamic value carried by every lens.
///
/// `Str` uses `Arc<str>` so that cloning a value (e.g. materialising range
/// segments) is an atomic reference-count bump rather than a heap allocation.
/// Creation cost is unchanged - one allocation bundles the Arc header and
/// string bytes together.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    Bool(bool),
    Null,
}

impl Value {
    /// Returns the [`Type`] tag that matches this variant, or `None` for
    /// `Null` (which is type-compatible with any declared type).
    #[must_use]
    pub const fn ty(&self) -> Option<Type> {
        match self {
            Self::Int(_) => Some(Type::Int),
            Self::Float(_) => Some(Type::Float),
            Self::Str(_) => Some(Type::Str),
            Self::Bool(_) => Some(Type::Bool),
            Self::Null => None,
        }
    }

    /// Human-readable tag, used in executor error messages.
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
            Self::Bool(_) => "bool",
            Self::Null => "null",
        }
    }
}

impl From<i64> for Value {
    fn from(i: i64) -> Self {
        Self::Int(i)
    }
}

impl From<f64> for Value {
    fn from(f: f64) -> Self {
        Self::Float(f)
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::Str(Arc::from(s))
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Self::Str(Arc::from(s.as_str()))
    }
}

impl From<Arc<str>> for Value {
    fn from(s: Arc<str>) -> Self {
        Self::Str(s)
    }
}

impl From<()> for Value {
    fn from((): ()) -> Self {
        Self::Null
    }
}

/// Write the percent-encoded form of `s` directly into `buf` with no intermediate allocation.
///
/// The WAL is newline-framed with space/colon separators, so every character
/// that could break framing is escaped: '%', ' ', ':', '\n', '\r' and '\t'.
/// [`unescape`] decodes arbitrary `%XX`, so the extension stays
/// round-trip compatible with previously written records.
fn escape_into(s: &str, buf: &mut String) {
    for ch in s.chars() {
        match ch {
            '%' => buf.push_str("%25"),
            ' ' => buf.push_str("%20"),
            ':' => buf.push_str("%3A"),
            '\n' => buf.push_str("%0A"),
            '\r' => buf.push_str("%0D"),
            '\t' => buf.push_str("%09"),
            c => buf.push(c),
        }
    }
}

/// Inverse of [`escape`]. Returns `None` on a malformed escape.
fn unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let a = chars.next()?.to_digit(16)?;
        let b = chars.next()?.to_digit(16)?;
        out.push(char::from_u32(a.checked_mul(16)?.checked_add(b)?)?);
    }
    Some(out)
}

impl Codec for Value {
    fn encode(&self) -> String {
        let mut out = String::new();
        self.encode_into(&mut out);
        out
    }

    fn encode_into(&self, buf: &mut String) {
        use std::fmt::Write as _;
        match self {
            Self::Int(i) => {
                buf.push('i');
                _ = write!(buf, "{i}");
            }
            Self::Float(f) => {
                buf.push('f');
                _ = write!(buf, "{f}");
            }
            Self::Str(s) => {
                buf.push('s');
                escape_into(s, buf);
            }
            Self::Bool(b) => buf.push_str(if *b { "b1" } else { "b0" }),
            Self::Null => buf.push('n'),
        }
    }

    fn decode(s: &str) -> Option<Self> {
        let mut chars = s.chars();
        let tag = chars.next()?;
        let rest: String = chars.collect();
        match tag {
            'i' => rest.parse().ok().map(Value::Int),
            'f' => rest.parse().ok().map(Value::Float),
            's' => unescape(&rest).map(|s| Self::Str(Arc::from(s.as_str()))),
            'b' => match rest.as_str() {
                "1" => Some(Self::Bool(true)),
                "0" => Some(Self::Bool(false)),
                _ => None,
            },
            'n' if rest.is_empty() => Some(Self::Null),
            _ => None,
        }
    }
}

// Tag bytes for the binary disk encoding.
const TAG_INT: u8 = 1;
const TAG_FLOAT: u8 = 2;
const TAG_STR: u8 = 3;
const TAG_BOOL: u8 = 4;
const TAG_NULL: u8 = 5;

impl DiskCodec for Value {
    fn write_encoded<W: Write>(&self, w: &mut W) -> io::Result<()> {
        match self {
            Self::Int(i) => {
                w.write_all(&[TAG_INT])?;
                w.write_all(&i.to_le_bytes())
            }
            Self::Float(f) => {
                w.write_all(&[TAG_FLOAT])?;
                w.write_all(&f.to_le_bytes())
            }
            Self::Str(s) => {
                w.write_all(&[TAG_STR])?;
                let bytes = s.as_bytes();
                let len = u32::try_from(bytes.len()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "Value::Str too long to encode")
                })?;
                w.write_all(&len.to_le_bytes())?;
                w.write_all(bytes)
            }
            Self::Bool(b) => {
                w.write_all(&[TAG_BOOL])?;
                w.write_all(&[u8::from(*b)])
            }
            Self::Null => w.write_all(&[TAG_NULL]),
        }
    }

    fn read_encoded<R: Read>(r: &mut R) -> io::Result<Self> {
        let mut tag = [0u8; 1];
        r.read_exact(&mut tag)?;
        match tag[0] {
            TAG_INT => {
                let mut buf = [0u8; 8];
                r.read_exact(&mut buf)?;
                Ok(Self::Int(i64::from_le_bytes(buf)))
            }
            TAG_FLOAT => {
                let mut buf = [0u8; 8];
                r.read_exact(&mut buf)?;
                Ok(Self::Float(f64::from_le_bytes(buf)))
            }
            TAG_STR => {
                let mut len_buf = [0u8; 4];
                r.read_exact(&mut len_buf)?;
                let len = u32::from_le_bytes(len_buf);
                // `len` is untrusted (it comes straight off disk and may be
                // corrupted); read incrementally rather than pre-allocating it,
                // so a bogus length cannot trigger an oversized allocation. A
                // short read is a clean InvalidData error.
                let expected = usize::try_from(len).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "Value::Str length too large")
                })?;
                let mut buf = Vec::new();
                let read = r.take(u64::from(len)).read_to_end(&mut buf)?;
                if read != expected {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated Value::Str on read",
                    ));
                }
                String::from_utf8(buf)
                    .map(|s| Self::Str(Arc::from(s.as_str())))
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            }
            TAG_BOOL => {
                let mut buf = [0u8; 1];
                r.read_exact(&mut buf)?;
                let [byte] = buf;
                Ok(Self::Bool(byte != 0))
            }
            TAG_NULL => Ok(Self::Null),
            t => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown Value tag: {t}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::cast_lossless,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        clippy::float_cmp
    )]
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;
    use hegel::generators::Generator;
    use pretty_assertions::assert_eq;

    /// Generator over every `Value` variant.  Strings stay small and finite to
    /// keep counterexamples readable; floats avoid NaN because round-trip
    /// equality on NaN is intentionally false.
    fn value_gen() -> impl Generator<Value> {
        gs::one_of(vec![
            gs::integers::<i64>().map(Value::Int).boxed(),
            gs::floats::<f64>()
                .filter(|f| !f.is_nan())
                .map(Value::Float)
                .boxed(),
            gs::text()
                .max_size(64)
                .map(|s| Value::Str(Arc::from(s.as_str())))
                .boxed(),
            gs::booleans().map(Value::Bool).boxed(),
            gs::just(Value::Null).boxed(),
        ])
    }

    #[hegel::test]
    fn pbt_type_name_matches_variant(tc: TestCase) {
        let v = tc.draw(value_gen());
        let expected = match &v {
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Str(_) => "str",
            Value::Bool(_) => "bool",
            Value::Null => "null",
        };
        assert_eq!(v.type_name(), expected);
    }

    #[hegel::test]
    fn pbt_ty_returns_type_for_non_null(tc: TestCase) {
        let v = tc.draw(value_gen());
        let expected = match &v {
            Value::Int(_) => Some(Type::Int),
            Value::Float(_) => Some(Type::Float),
            Value::Str(_) => Some(Type::Str),
            Value::Bool(_) => Some(Type::Bool),
            Value::Null => None,
        };
        assert_eq!(v.ty(), expected);
    }

    #[hegel::test]
    fn pbt_from_primitives_roundtrips(tc: TestCase) {
        let i = tc.draw(gs::integers::<i64>());
        assert_eq!(Value::from(i), Value::Int(i));
        let b = tc.draw(gs::booleans());
        assert_eq!(Value::from(b), Value::Bool(b));
        let s = tc.draw(gs::text().max_size(32));
        assert_eq!(Value::from(s.as_str()), Value::Str(Arc::from(s.as_str())));
        assert_eq!(Value::from(()), Value::Null);
    }

    #[hegel::test]
    fn pbt_codec_roundtrips_every_value(tc: TestCase) {
        let v = tc.draw(value_gen());
        // Float NaN is filtered out by the generator; for everything else
        // PartialEq must hold across encode + decode.
        let encoded = v.encode();
        let decoded = Value::decode(&encoded).expect("decode must succeed for produced encoding");
        assert_eq!(v, decoded);
    }

    #[hegel::test]
    fn pbt_codec_encode_into_matches_encode(tc: TestCase) {
        let v = tc.draw(value_gen());
        let mut buf = String::new();
        v.encode_into(&mut buf);
        assert_eq!(buf, v.encode());
    }

    #[hegel::test]
    fn pbt_read_encoded_str_with_bogus_length_is_clean_error(tc: TestCase) {
        use std::io::Cursor;
        // A corrupted TAG_STR length prefix must produce a clean InvalidData
        // error, not an oversized allocation, when only a few bytes follow.
        let tail = tc.draw(gs::text().max_size(8));
        let extra = tc.draw(gs::integers::<u32>().min_value(1).max_value(1024));
        let len = u32::try_from(tail.len()).unwrap_or(0).saturating_add(extra);
        let mut bytes = vec![TAG_STR];
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(tail.as_bytes());
        let mut cur = Cursor::new(bytes);
        let err = <Value as DiskCodec>::read_encoded(&mut cur).expect_err("truncated str");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[hegel::test]
    fn pbt_read_encoded_str_round_trips(tc: TestCase) {
        use std::io::Cursor;
        let s = tc.draw(gs::text().max_size(64));
        let mut buf = Vec::new();
        Value::Str(Arc::from(s.as_str()))
            .write_encoded(&mut buf)
            .expect("write into a Vec cannot fail");
        let mut cur = Cursor::new(buf);
        let got = <Value as DiskCodec>::read_encoded(&mut cur).expect("decode own encoding");
        assert_eq!(got, Value::Str(Arc::from(s.as_str())));
    }

    #[hegel::test]
    fn pbt_codec_str_encoding_never_contains_separators(tc: TestCase) {
        let s = tc.draw(gs::text().max_size(128));
        let v = Value::Str(Arc::from(s.as_str()));
        let enc = v.encode();
        // The WAL line format uses space and colon as separators - neither
        // may appear in an encoded value or replay would mis-tokenise.
        assert!(
            !enc.get(1..).unwrap_or("").contains(' '),
            "encoded str must not contain raw space: {enc:?}"
        );
        assert!(
            !enc.get(1..).unwrap_or("").contains(':'),
            "encoded str must not contain raw colon: {enc:?}"
        );
        for sep in ['\n', '\r', '\t'] {
            assert!(
                !enc.get(1..).unwrap_or("").contains(sep),
                "encoded str must not contain raw line break or tab: {enc:?}"
            );
        }
    }

    #[test]
    fn codec_str_roundtrips_every_control_character() {
        // Every C0 control character plus DEL must survive encode + decode.
        for code in 0x00u32..=0x1F {
            let c = char::from_u32(code).expect("u32 below 0x20 is a valid char");
            let s = format!("a{c}b");
            let v = Value::Str(Arc::from(s.as_str()));
            assert_eq!(Value::decode(&v.encode()), Some(v));
        }
        let del = Value::Str(Arc::from("a\u{7f}b"));
        assert_eq!(Value::decode(&del.encode()), Some(del));
        // The wire-dangerous controls must never appear raw in an encoding:
        // the WAL is newline-framed and space/colon separated.
        for c in ['\n', '\r', '\t', ' ', ':'] {
            let v = Value::Str(Arc::from(format!("a{c}b").as_str()));
            let enc = v.encode();
            assert!(
                !enc.get(1..).unwrap_or("").contains(c),
                "raw separator {c:?} leaked into encoding: {enc:?}"
            );
        }
    }

    #[test]
    fn codec_str_escapes_newline_carriage_return_and_tab() {
        let v = Value::Str(Arc::from("a\nb\rc\td"));
        assert_eq!(v.encode(), "sa%0Ab%0Dc%09d");
        assert_eq!(Value::decode("sa%0Ab%0Dc%09d"), Some(v));
    }

    #[test]
    fn codec_str_encoding_never_contains_a_line_break() {
        // The WAL is newline-framed: a raw '\n' or '\r' inside an encoded
        // value would silently corrupt records on replay.
        let v = Value::Str(Arc::from("row1\nrow2\rrow3\tend"));
        let enc = v.encode();
        assert!(!enc.contains('\n'));
        assert!(!enc.contains('\r'));
    }

    #[hegel::test]
    fn pbt_codec_decode_never_panics_on_arbitrary_input(tc: TestCase) {
        let s = tc.draw(gs::text().max_size(128));
        drop(Value::decode(&s));
    }

    #[hegel::test]
    fn pbt_codec_rejects_unknown_or_malformed_tags(tc: TestCase) {
        // Any first byte outside the known tag set must yield None.
        let known: [char; 5] = ['i', 'f', 's', 'b', 'n'];
        let tag = tc.draw(gs::characters().filter(move |c| !known.contains(c)));
        let payload = tc.draw(gs::text().max_size(16));
        let mut bytes = String::with_capacity(payload.len().saturating_add(4));
        bytes.push(tag);
        bytes.push_str(&payload);
        assert!(
            Value::decode(&bytes).is_none(),
            "tag {tag:?} should be rejected"
        );
    }
}
