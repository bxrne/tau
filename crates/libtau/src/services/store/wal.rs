//! Write-ahead log for durable append semantics.
//!
//! # Design
//!
//! The WAL sits between `Database` and `Store`:
//!
//! ```text
//! Database::append
//!     └─► Wal::append   (fsync to disk first)
//!     └─► Store::append (then update in-memory state)
//! ```
//!
//! On startup, `Wal::replay` feeds every persisted entry back into a
//! fresh `Store` so the in-memory view is reconstructed from durable
//! state before any new writes are accepted.
//!
//! # Serialisation
//!
//! Each WAL entry is one line: checksum header + serialized payload.
//!
//! ```text
//! <crc32> <layer_id> <written_at_ms> <lens_name> <start0>:<end0>:<value0> …
//! ```
//!
//! The CRC32 covers everything after the checksum field itself.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use std::collections::HashSet;

use crate::crc32;
use crate::model::{Layer, LayerId, Tau, Timestamp};
use crate::services::store::Store;

/// Encode a single value `V` to/from a string token with no whitespace or
/// colons. Implementations ship for the primitive numeric types below.
pub trait Codec: Sized {
    fn encode(&self) -> String;
    fn decode(s: &str) -> Option<Self>;
    /// Write the encoded form directly into `buf` without an intermediate `String` allocation.
    fn encode_into(&self, buf: &mut String) {
        buf.push_str(&self.encode());
    }
}

macro_rules! impl_codec_display_parse {
    ($($t:ty),+) => {
        $(impl Codec for $t {
            fn encode(&self) -> String { self.to_string() }
            fn decode(s: &str) -> Option<Self> { s.parse().ok() }
            fn encode_into(&self, buf: &mut String) {
                use std::fmt::Write as _;
                _ = write!(buf, "{}", self);
            }
        })+
    };
}

impl_codec_display_parse!(
    i8, i16, i32, i64, i128, u8, u16, u32, u64, u128, f32, f64, bool
);

fn checksum_str(data: &str) -> u32 {
    crc32::crc32(data.as_bytes())
}

fn write_u32(w: &mut impl io::Write, n: u32) -> io::Result<()> {
    let mut digits = [0u8; 10];
    let mut count = 0usize;
    let mut val = n;
    loop {
        let digit = u8::try_from(val.checked_rem(10).unwrap_or(0)).unwrap_or(0);
        let Some(slot) = digits.get_mut(count) else {
            break;
        };
        *slot = b'0'.saturating_add(digit);
        count = count.saturating_add(1);
        val = val.checked_div(10).unwrap_or(0);
        if val == 0 {
            break;
        }
    }
    for byte in digits.get(..count).unwrap_or(&[]).iter().rev() {
        w.write_all(&[*byte])?;
    }
    Ok(())
}

/// Write one serialised data entry.
fn write_data_line<V: Codec>(w: &mut impl Write, entry: &WalEntry<V>) -> io::Result<()> {
    writeln!(w, "{}", entry.serialise())
}

/// One serialised append record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalEntry<V> {
    pub layer_id: LayerId,
    /// Wall-clock milliseconds since Unix epoch when this layer was written.
    pub written_at: i64,
    pub lens: String,
    /// One entry per tau: the per-axis `(lo, hi)` coordinates (axis 0 is valid
    /// time; single-element for classic 1-D taus) and the value.
    pub taus: Vec<(Vec<(Timestamp, Timestamp)>, V)>,
}

impl<V: Clone> WalEntry<V> {
    /// Snapshot a layer as a WAL entry (Arc-backed taus make the clone cheap).
    #[must_use]
    pub fn from_layer(lens: &str, layer: &Layer<V>) -> Self {
        Self {
            layer_id: layer.id,
            written_at: layer.written_at,
            lens: lens.to_string(),
            taus: layer
                .taus
                .iter()
                .map(|t| {
                    (
                        t.coords.iter().map(|b| (b.lo, b.hi)).collect(),
                        t.value.clone(),
                    )
                })
                .collect(),
        }
    }
}

/// Encode one tau token. 1-D keeps `lo:hi:value`; N-D writes `N<k>:lo:hi:…:value`.
fn encode_tau_token<V: Codec>(coords: &[(Timestamp, Timestamp)], v: &V) -> String {
    use std::fmt::Write as _;
    if let [(s, e)] = coords {
        return format!("{}:{}:{}", s, e, v.encode());
    }
    let mut tok = format!("N{}", coords.len());
    for (lo, hi) in coords {
        _ = write!(&mut tok, ":{lo}:{hi}");
    }
    tok.push(':');
    tok.push_str(&v.encode());
    tok
}

/// Decode one tau token (both forms of [`encode_tau_token`]).
fn decode_tau_token<V: Codec>(tok: &str) -> Option<(Vec<(Timestamp, Timestamp)>, V)> {
    if let Some(rest) = tok.strip_prefix('N') {
        let (k_str, rest) = rest.split_once(':')?;
        let k: usize = k_str.parse().ok()?;
        if k < 2 {
            return None;
        }
        let mut parts = rest.splitn(k.saturating_mul(2).saturating_add(1), ':');
        let mut coords = Vec::with_capacity(k);
        for _ in 0..k {
            let lo: Timestamp = parts.next()?.parse().ok()?;
            let hi: Timestamp = parts.next()?.parse().ok()?;
            coords.push((lo, hi));
        }
        let v = V::decode(parts.next()?)?;
        return Some((coords, v));
    }
    let mut parts = tok.splitn(3, ':');
    let s: Timestamp = parts.next()?.parse().ok()?;
    let e: Timestamp = parts.next()?.parse().ok()?;
    let v = V::decode(parts.next()?)?;
    Some((vec![(s, e)], v))
}

impl<V: Codec> WalEntry<V> {
    /// Serialise to the WAL line format with checksum prefix.
    /// Format: `<crc32> <layer_id> <written_at_ms> <lens_name> [<taus>]`
    #[must_use]
    pub fn serialise(&self) -> String {
        let taus_str = self
            .taus
            .iter()
            .map(|(coords, v)| encode_tau_token(coords, v))
            .collect::<Vec<_>>()
            .join(" ");
        let payload = if self.taus.is_empty() {
            format!("{} {} {}", self.layer_id, self.written_at, self.lens)
        } else {
            format!(
                "{} {} {} {}",
                self.layer_id, self.written_at, self.lens, taus_str
            )
        };
        let checksum = checksum_str(&payload);
        format!("{checksum} {payload}")
    }

    /// Deserialise from one line of the log file, verifying checksum.
    /// Format: `<crc32> <layer_id> <written_at_ms> <lens_name> [<taus>]`.
    pub fn deserialise(line: &str) -> Option<Self> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }

        let (checksum_str_tok, payload) = line.split_once(' ')?;

        let checksum: u32 = checksum_str_tok.parse().ok()?;
        let expected = checksum_str(payload);
        if checksum != expected {
            return None;
        }

        let mut tokens = payload.splitn(4, ' ');
        let layer_id: LayerId = tokens.next()?.parse().ok()?;
        let written_at: i64 = tokens.next()?.parse().ok()?;
        let lens = tokens.next()?.to_string();
        let rest_str = tokens.next().unwrap_or("");

        let taus = if rest_str.is_empty() {
            vec![]
        } else {
            rest_str
                .split(' ')
                .map(decode_tau_token)
                .collect::<Option<Vec<_>>>()?
        };

        Some(Self {
            layer_id,
            written_at,
            lens,
            taus,
        })
    }
}

/// Validate the checksum in `inner` (`"<crc32> <op>"`) and push `op` into `out` if valid.
fn validate_schema_checksum(inner: &str, out: &mut Vec<String>) {
    if let Some((ck_str, stmt)) = inner.split_once(' ')
        && let Ok(ck) = ck_str.parse::<u32>()
        && ck == checksum_str(stmt)
    {
        out.push(stmt.to_string());
    }
}

/// Append-only write-ahead log backed by a single flat file.
pub struct Wal {
    writer: BufWriter<File>,
    path: PathBuf,
    fsync_each: bool,
    scratch: String,
    max_bytes: Option<u64>,
    injector: Option<std::sync::Arc<super::FaultInjector>>,
}

impl Wal {
    /// Attach a fault injector consulted before every write.
    pub fn set_fault_injector(&mut self, injector: std::sync::Arc<super::FaultInjector>) {
        self.injector = Some(injector);
    }

    fn check_write_fault(&self) -> io::Result<()> {
        self.injector
            .as_ref()
            .map_or(Ok(()), |inj| inj.check_wal_write())
    }

    /// Open (or create) the WAL at `path`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when the file cannot be opened or created.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            writer: BufWriter::with_capacity(256 * 1024, file),
            path,
            fsync_each: true,
            scratch: String::with_capacity(256),
            max_bytes: None,
            injector: None,
        })
    }

    /// Toggle per-record `fsync`.
    pub const fn set_fsync_each(&mut self, on: bool) {
        self.fsync_each = on;
    }

    /// Set a soft file-size cap in bytes.
    pub const fn set_max_bytes(&mut self, bytes: u64) {
        self.max_bytes = Some(bytes);
    }

    /// Return the current on-disk size of the WAL file in bytes, or `0`.
    #[must_use]
    pub fn size_bytes(&self) -> u64 {
        fs::metadata(&self.path).map_or(0, |m| m.len())
    }

    /// Returns `true` when a max-bytes limit is configured and reached.
    #[must_use]
    pub fn needs_rotation(&self) -> bool {
        let Some(max) = self.max_bytes else {
            return false;
        };
        fs::metadata(&self.path).is_ok_and(|m| m.len() >= max)
    }

    /// Explicitly flush and `sync_data` the underlying file.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the flush or the sync.
    pub fn sync(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.writer.get_ref().sync_data()
    }

    fn maybe_sync(&mut self) -> io::Result<()> {
        if self.fsync_each { self.sync() } else { Ok(()) }
    }

    /// Write one entry to disk, syncing if `fsync_each` is enabled.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the write or the sync, and the error of an
    /// armed fault injector.
    pub fn append<V: Codec>(&mut self, entry: &WalEntry<V>) -> io::Result<()> {
        self.check_write_fault()?;
        write_data_line(&mut self.writer, entry)?;
        self.maybe_sync()
    }

    /// Fast path: serialise a [`Layer`] directly into the WAL without
    /// constructing an intermediate `WalEntry`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the write or the sync, and the error of an
    /// armed fault injector.
    pub fn append_layer<V: Codec + Clone>(
        &mut self,
        lens: &str,
        layer: &crate::model::Layer<V>,
    ) -> io::Result<()> {
        use std::fmt::Write as _;

        self.check_write_fault()?;

        self.scratch.clear();
        _ = write!(
            &mut self.scratch,
            "{} {} {}",
            layer.id, layer.written_at, lens
        );
        for tau in layer.taus.iter() {
            if let [b] = &*tau.coords {
                _ = write!(&mut self.scratch, " {}:{}:", b.lo, b.hi);
            } else {
                _ = write!(&mut self.scratch, " N{}", tau.coords.len());
                for b in tau.coords.iter() {
                    _ = write!(&mut self.scratch, ":{}:{}", b.lo, b.hi);
                }
                self.scratch.push(':');
            }
            tau.value.encode_into(&mut self.scratch);
        }
        let checksum = checksum_str(&self.scratch);
        write_u32(&mut self.writer, checksum)?;
        self.writer.write_all(b" ")?;
        self.writer.write_all(self.scratch.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.maybe_sync()
    }

    /// Replay every persisted entry into `store` in write order.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading the log, and the error of the store
    /// when it rejects a replayed layer.
    pub fn replay<V>(&self, store: &mut dyn Store<V>) -> io::Result<()>
    where
        V: Codec + Clone + Send + Sync + 'static,
    {
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);

        for line in reader.lines() {
            let line = line?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("S:") {
                if let Some((_, op_text)) = rest.split_once(' ')
                    && let Some(crate::schema::SchemaOp::DropLens { name }) =
                        crate::schema::SchemaOp::decode(op_text)
                {
                    store.drop_lens(&name);
                }
                continue;
            }

            if let Some(entry) = WalEntry::<V>::deserialise(line) {
                let taus: Option<Vec<Tau<V>>> = entry
                    .taus
                    .into_iter()
                    .map(|(coords, v)| Tau::try_new_nd(&coords, v))
                    .collect();
                let Some(layer) =
                    taus.and_then(|t| Layer::try_new_nd_at(entry.layer_id, t, entry.written_at))
                else {
                    continue;
                };

                store.append(&entry.lens, layer).map_err(|e| {
                    io::Error::other(format!(
                        "WAL replay: failed to apply layer {} for lens {:?}: {e}",
                        entry.layer_id, entry.lens
                    ))
                })?;
            }
        }
        Ok(())
    }

    /// Append a schema operation string to the log (`S:<crc32> <op>`).
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the write or the sync, and the error of an
    /// armed fault injector.
    pub fn append_schema(&mut self, op_text: &str) -> io::Result<()> {
        self.check_write_fault()?;
        let ck = checksum_str(op_text);
        writeln!(self.writer, "S:{ck} {op_text}")?;
        self.maybe_sync()
    }

    /// Return the raw `S:` lines as they appear in the WAL file.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading the log.
    pub fn raw_schema_lines(&self) -> io::Result<Vec<String>> {
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut lines = Vec::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.starts_with("S:") {
                lines.push(line);
            }
        }
        Ok(lines)
    }

    /// Return the decoded schema operation strings stored in the WAL.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading the log.
    pub fn replay_schemas(&self) -> io::Result<Vec<String>> {
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut stmts = Vec::new();

        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("S:") {
                validate_schema_checksum(rest, &mut stmts);
            }
        }
        Ok(stmts)
    }

    /// Rotate the WAL: archive the current file to `<path>.<unix_ms>`, then
    /// write a fresh file containing `raw_schema_lines` followed by `entries`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the flush, the write, the sync or the rename.
    pub fn rotate<V: Codec>(
        &mut self,
        raw_schema_lines: &[String],
        entries: &[WalEntry<V>],
    ) -> io::Result<()> {
        self.writer.flush()?;

        let tmp = PathBuf::from(format!("{}.tmp", self.path.display()));
        {
            let tmp_file = File::create(&tmp)?;
            let mut writer = BufWriter::new(tmp_file);
            for line in raw_schema_lines {
                writeln!(writer, "{line}")?;
            }
            for entry in entries {
                write_data_line(&mut writer, entry)?;
            }
            writer.flush()?;
            writer.get_ref().sync_data()?;
        }

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let archive = PathBuf::from(format!("{}.{ts}", self.path.display()));
        fs::rename(&self.path, &archive)?;
        fs::rename(&tmp, &self.path)?;

        let file = OpenOptions::new().append(true).open(&self.path)?;
        self.writer = BufWriter::with_capacity(256 * 1024, file);
        Ok(())
    }

    /// Return the set of layer IDs present as data entries in the WAL.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading the log.
    #[cfg(test)]
    pub fn data_layer_ids(&self) -> io::Result<HashSet<LayerId>> {
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut ids = HashSet::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("S:") {
                continue;
            }
            let mut parts = trimmed.splitn(3, ' ');
            let _ = parts.next();
            if let Some(id_str) = parts.next()
                && let Ok(id) = id_str.parse::<LayerId>()
            {
                ids.insert(id);
            }
        }
        Ok(ids)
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
    use crate::services::store::memory::InMemory;
    use hegel::TestCase;
    use hegel::generators as gs;
    use hegel::generators::Generator;
    use pretty_assertions::assert_eq;
    use tempfile::NamedTempFile;

    fn lens_name_gen() -> impl Generator<String> {
        gs::from_regex("[a-z][a-z0-9_]{0,8}").fullmatch(true)
    }

    fn entry_gen_i64() -> impl Generator<WalEntry<i64>> {
        lens_name_gen().flat_map(|name| {
            gs::integers::<u64>()
                .min_value(1)
                .max_value(10_000)
                .flat_map(move |layer_id| {
                    let name = name.clone();
                    gs::vecs(
                        gs::integers::<i64>()
                            .min_value(1)
                            .max_value(50)
                            .flat_map(|width| {
                                gs::integers::<i64>().min_value(0).max_value(20).flat_map(
                                    move |gap| gs::integers::<i64>().map(move |v| (width, gap, v)),
                                )
                            }),
                    )
                    .max_size(8)
                    .map(move |specs| {
                        let mut taus = Vec::with_capacity(specs.len());
                        let mut cursor: i64 = 0;
                        for (width, gap, v) in specs {
                            let s = cursor.saturating_add(gap);
                            let e = s.saturating_add(width);
                            taus.push((vec![(s, e)], v));
                            cursor = e;
                        }
                        WalEntry::<i64> {
                            layer_id,
                            written_at: 0,
                            lens: name.clone(),
                            taus,
                        }
                    })
                })
        })
    }

    #[hegel::test]
    fn pbt_entry_serialise_deserialise_roundtrips_i64(tc: TestCase) {
        let entry = tc.draw(entry_gen_i64());
        let line = entry.serialise();
        let decoded = WalEntry::<i64>::deserialise(&line).expect("decode own serialisation");
        assert_eq!(decoded, entry);
    }

    #[hegel::test]
    fn pbt_entry_serialise_starts_with_checksum_digits(tc: TestCase) {
        let entry = tc.draw(entry_gen_i64());
        let line = entry.serialise();
        assert!(
            line.chars().next().unwrap().is_ascii_digit(),
            "checksum must be a leading decimal integer: {line:?}"
        );
    }

    #[hegel::test]
    fn pbt_entry_deserialise_never_panics_on_arbitrary_text(tc: TestCase) {
        let s = tc.draw(gs::text().max_size(256));
        drop(WalEntry::<i64>::deserialise(&s));
        drop(WalEntry::<bool>::deserialise(&s));
    }

    #[hegel::test]
    fn pbt_entry_deserialise_rejects_checksum_corruption(tc: TestCase) {
        let entry = tc.draw(entry_gen_i64());
        let line = entry.serialise();
        let delta = tc.draw(gs::integers::<u32>().min_value(1).max_value(8));
        let Some(&first_byte) = line.as_bytes().first() else {
            return;
        };
        let d = u8::try_from(delta).unwrap_or(0);
        let corrupted_first = first_byte
            .wrapping_sub(b'0')
            .wrapping_add(d)
            .wrapping_rem(10)
            .wrapping_add(b'0');
        if corrupted_first == first_byte {
            return;
        }
        let mut corrupted = String::from(char::from(corrupted_first));
        corrupted.push_str(line.get(1..).unwrap_or(""));
        assert!(WalEntry::<i64>::deserialise(&corrupted).is_none());
    }

    #[hegel::test]
    fn pbt_codec_i64_roundtrips_every_value(tc: TestCase) {
        let v = tc.draw(gs::integers::<i64>());
        assert_eq!(i64::decode(&v.encode()), Some(v));
    }

    #[hegel::test]
    fn pbt_codec_f64_roundtrips_finite_values(tc: TestCase) {
        let v = tc.draw(gs::floats::<f64>().filter(|f| f.is_finite()));
        let decoded = f64::decode(&v.encode()).unwrap();
        assert!((decoded - v).abs() <= f64::EPSILON * v.abs().max(1.0));
    }

    #[hegel::test]
    fn pbt_codec_bool_roundtrips(tc: TestCase) {
        let v = tc.draw(gs::booleans());
        assert_eq!(bool::decode(&v.encode()), Some(v));
    }

    fn check_encode_into<V: Codec>(v: &V) {
        let mut buf = String::new();
        v.encode_into(&mut buf);
        assert_eq!(buf, v.encode());
    }

    #[hegel::test]
    fn pbt_codec_i64_encode_into_matches_encode(tc: TestCase) {
        check_encode_into(&tc.draw(gs::integers::<i64>()));
    }

    #[hegel::test]
    fn pbt_codec_f64_encode_into_matches_encode(tc: TestCase) {
        check_encode_into(&tc.draw(gs::floats::<f64>().filter(|f| f.is_finite())));
    }

    #[hegel::test]
    fn pbt_codec_bool_encode_into_matches_encode(tc: TestCase) {
        check_encode_into(&tc.draw(gs::booleans()));
    }

    #[hegel::test]
    fn pbt_write_u32_matches_decimal_display(tc: TestCase) {
        let n = tc.draw(gs::integers::<u32>());
        let mut buf = Vec::new();
        super::write_u32(&mut buf, n).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), n.to_string());
    }

    #[hegel::test]
    fn pbt_codec_i64_decode_returns_none_on_unparseable(tc: TestCase) {
        let s = tc
            .draw(gs::text().max_size(32))
            .replace(|c: char| c.is_ascii_digit() || c == '-', "x");
        if s.is_empty() {
            return;
        }
        assert_eq!(i64::decode(&s), None);
    }

    #[hegel::test]
    fn pbt_wal_replay_matches_inmemory(tc: TestCase) {
        let entries: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(0).max_value(5)))
            .map(|_| tc.draw(entry_gen_i64()))
            .collect();
        let tmp = NamedTempFile::new().unwrap();
        {
            let mut wal = Wal::open(tmp.path()).unwrap();
            for e in &entries {
                wal.append(e).unwrap();
            }
        }
        let mut replayed: InMemory<i64> = InMemory::with_threshold(1024);
        Wal::open(tmp.path())
            .unwrap()
            .replay(&mut replayed)
            .unwrap();

        let mut reference: InMemory<i64> = InMemory::with_threshold(1024);
        for e in &entries {
            if e.taus.is_empty() {
                continue;
            }
            let layer = Layer::new(
                e.layer_id,
                e.taus
                    .iter()
                    .map(|(c, v)| Tau::new(c[0].0, c[0].1, *v))
                    .collect(),
            );
            reference.append(&e.lens, layer).unwrap();
        }

        let probe = tc.draw(gs::integers::<i64>().min_value(-100).max_value(2000));
        for e in &entries {
            assert_eq!(replayed.at(&e.lens, probe), reference.at(&e.lens, probe));
        }
    }

    struct FailingStore;

    impl<V: Clone + Send + Sync + 'static> Store<V> for FailingStore {
        fn append(&mut self, _lens: &str, _layer: Layer<V>) -> io::Result<bool> {
            Err(io::Error::other("forced failure"))
        }

        fn layers(&self, _lens: &str) -> Option<std::sync::Arc<[Layer<V>]>> {
            None
        }
    }

    #[hegel::test]
    fn pbt_replay_returns_err_when_store_append_fails(tc: TestCase) {
        let tmp = NamedTempFile::new().unwrap();
        {
            let mut wal = Wal::open(tmp.path()).unwrap();
            let value = tc.draw(gs::integers::<i64>());
            let entry = WalEntry::<i64> {
                layer_id: 7,
                written_at: 0,
                lens: "myLens".to_string(),
                taus: vec![(vec![(0, 10)], value)],
            };
            wal.append(&entry).unwrap();
        }

        let wal = Wal::open(tmp.path()).unwrap();
        let mut store = FailingStore;
        let err = wal.replay::<i64>(&mut store).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains('7'), "error message: {msg}");
        assert!(msg.contains("myLens"), "error message: {msg}");
    }

    #[hegel::test]
    fn pbt_wal_open_creates_file_if_missing(tc: TestCase) {
        let name = tc.draw(lens_name_gen());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{name}.wal"));
        assert!(!path.exists());
        Wal::open(&path).unwrap();
        assert!(path.exists());
    }

    #[hegel::test]
    fn pbt_wal_replay_on_empty_file_is_a_noop(tc: TestCase) {
        let lens = tc.draw(lens_name_gen());
        let t = tc.draw(gs::integers::<i64>());
        let tmp = NamedTempFile::new().unwrap();
        let mut store: InMemory<i64> = InMemory::new();
        Wal::open(tmp.path()).unwrap().replay(&mut store).unwrap();
        assert_eq!(store.at(&lens, t), None);
    }

    #[hegel::test]
    fn pbt_wal_skips_corrupted_entries_during_replay(tc: TestCase) {
        let good_a = tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty()));
        let good_b = tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty()));
        let tmp = NamedTempFile::new().unwrap();
        {
            let mut f = OpenOptions::new().write(true).open(tmp.path()).unwrap();
            writeln!(f, "{}", good_a.serialise()).unwrap();
            writeln!(f, "999999 1 corrupt 0:10:42").unwrap();
            writeln!(f, "{}", good_b.serialise()).unwrap();
        }
        let mut store: InMemory<i64> = InMemory::with_threshold(1024);
        Wal::open(tmp.path()).unwrap().replay(&mut store).unwrap();

        let mut reference: InMemory<i64> = InMemory::with_threshold(1024);
        for e in [&good_a, &good_b] {
            let layer = Layer::new(
                e.layer_id,
                e.taus
                    .iter()
                    .map(|(c, v)| Tau::new(c[0].0, c[0].1, *v))
                    .collect(),
            );
            reference.append(&e.lens, layer).unwrap();
        }
        for e in [&good_a, &good_b] {
            if let Some((c, _)) = e.taus.first() {
                let s = c[0].0;
                assert_eq!(store.at(&e.lens, s), reference.at(&e.lens, s));
            }
        }
        assert_eq!(store.at("corrupt", 0), None);
    }

    #[hegel::test]
    fn pbt_wal_schema_roundtrips(tc: TestCase) {
        let stmts = tc.draw(
            gs::vecs(gs::from_regex(r"CREATE [a-z]+ (int|float|str|bool)").fullmatch(true))
                .max_size(5),
        );
        let tmp = NamedTempFile::new().unwrap();
        {
            let mut wal = Wal::open(tmp.path()).unwrap();
            for s in &stmts {
                wal.append_schema(s).unwrap();
            }
        }
        let wal = Wal::open(tmp.path()).unwrap();
        assert_eq!(wal.replay_schemas().unwrap(), stmts);
    }

    #[hegel::test]
    fn pbt_wal_rotate_creates_archive_with_pre_rotation_layers(tc: TestCase) {
        let initial: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(1).max_value(4)))
            .map(|_| tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty())))
            .collect();
        let live_entries: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(0).max_value(3)))
            .map(|_| tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty())))
            .collect();

        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");
        let mut wal = Wal::open(&wal_path).unwrap();
        for e in &initial {
            wal.append(e).unwrap();
        }

        let schema_lines = wal.raw_schema_lines().unwrap();
        wal.rotate(&schema_lines, &live_entries).unwrap();

        let archives: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| {
                let name = e.file_name();
                let s = name.to_string_lossy();
                s.starts_with("test.wal.") && s != "test.wal"
            })
            .collect();
        assert_eq!(archives.len(), 1, "exactly one archive must be created");

        let archive_path = archives[0].path();
        let mut archived_store: InMemory<i64> = InMemory::with_threshold(1024);
        Wal::open(&archive_path)
            .unwrap()
            .replay(&mut archived_store)
            .unwrap();

        let mut reference: InMemory<i64> = InMemory::with_threshold(1024);
        for e in &initial {
            if e.taus.is_empty() {
                continue;
            }
            let layer = Layer::new(
                e.layer_id,
                e.taus
                    .iter()
                    .map(|(c, v)| Tau::new(c[0].0, c[0].1, *v))
                    .collect(),
            );
            reference.append(&e.lens, layer).unwrap();
        }

        for e in &initial {
            if let Some((c, _)) = e.taus.first() {
                let s = c[0].0;
                assert_eq!(
                    archived_store.at(&e.lens, s),
                    reference.at(&e.lens, s),
                    "archive must replay to pre-rotation state"
                );
            }
        }
    }

    #[hegel::test]
    fn pbt_wal_rotate_retains_only_supplied_entries(tc: TestCase) {
        let schemas =
            tc.draw(gs::vecs(gs::from_regex(r"CREATE [a-z]+ int").fullmatch(true)).max_size(3));
        let initial: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(1).max_value(5)))
            .map(|_| tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty())))
            .collect();
        let live_entries: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(0).max_value(3)))
            .map(|_| tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty())))
            .collect();
        let tmp = NamedTempFile::new().unwrap();
        let mut wal = Wal::open(tmp.path()).unwrap();
        for s in &schemas {
            wal.append_schema(s).unwrap();
        }
        for e in &initial {
            wal.append(e).unwrap();
        }

        let schema_lines = wal.raw_schema_lines().unwrap();
        wal.rotate(&schema_lines, &live_entries).unwrap();

        let post_stmts = wal.replay_schemas().unwrap();
        assert_eq!(post_stmts, schemas);
        let ids = wal.data_layer_ids().unwrap();
        let expected: std::collections::HashSet<u64> =
            live_entries.iter().map(|e| e.layer_id).collect();
        assert_eq!(ids, expected);
    }
}
