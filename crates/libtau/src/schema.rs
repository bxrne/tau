//! Self-contained binary-safe text codec for persisting lens schema operations
//! in the WAL and SSTable manifest without any SQL parser or external deps.

use std::sync::Arc;

use crate::expr::{AggFunc, BinOp, Expr, Type, UnOp};
use crate::model::Timestamp;
use crate::services::store::Codec;
use crate::value::Value;

const MAX_EXPR_DEPTH: usize = 256;

/// Persisted schema DDL operation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SchemaOp {
    CreateLens {
        name: String,
        ty: Type,
        axes: Vec<String>,
    },
    DeriveLens {
        name: String,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    },
    XderiveLens {
        name: String,
        expr: Expr,
        range: Option<(Timestamp, Timestamp)>,
    },
    DropLens {
        name: String,
    },
    SetTtl {
        name: String,
        secs: i64,
    },
    UnsetTtl {
        name: String,
    },
    SetCompact {
        name: String,
        threshold: usize,
    },
    UnsetCompact {
        name: String,
    },
}

fn escape_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            ' ' => out.push_str("%20"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            '\t' => out.push_str("%09"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_token(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let a = chars.next()?.to_digit(16)?;
        let b = chars.next()?.to_digit(16)?;
        out.push(char::from_u32(a * 16 + b)?);
    }
    Some(out)
}

fn binop_tag(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        BinOp::Eq => "==",
        BinOp::NotEq => "!=",
        BinOp::Lt => "<",
        BinOp::LtEq => "<=",
        BinOp::Gt => ">",
        BinOp::GtEq => ">=",
        BinOp::And => "&&",
        BinOp::Or => "||",
    }
}

fn parse_binop(tag: &str) -> Option<BinOp> {
    match tag {
        "+" => Some(BinOp::Add),
        "-" => Some(BinOp::Sub),
        "*" => Some(BinOp::Mul),
        "/" => Some(BinOp::Div),
        "%" => Some(BinOp::Mod),
        "==" => Some(BinOp::Eq),
        "!=" => Some(BinOp::NotEq),
        "<" => Some(BinOp::Lt),
        "<=" => Some(BinOp::LtEq),
        ">" => Some(BinOp::Gt),
        ">=" => Some(BinOp::GtEq),
        "&&" => Some(BinOp::And),
        "||" => Some(BinOp::Or),
        _ => None,
    }
}

fn encode_expr_into(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Lit(v) => {
            out.push("L".to_string());
            out.push(v.encode());
        }
        Expr::Ident(name) => {
            out.push("I".to_string());
            out.push(escape_token(name));
        }
        Expr::Unary { op, expr } => {
            out.push("U".to_string());
            out.push(
                match op {
                    UnOp::Neg => "-",
                    UnOp::Not => "!",
                }
                .to_string(),
            );
            encode_expr_into(expr, out);
        }
        Expr::Binary { op, lhs, rhs } => {
            out.push("B".to_string());
            out.push(binop_tag(*op).to_string());
            encode_expr_into(lhs, out);
            encode_expr_into(rhs, out);
        }
        Expr::Agg {
            func,
            lens,
            rel_start,
            rel_end,
        } => {
            out.push("A".to_string());
            out.push(func.as_str().to_string());
            out.push(escape_token(lens));
            out.push(rel_start.to_string());
            out.push(rel_end.to_string());
        }
    }
}

fn decode_expr_tokens<'a>(
    tokens: &mut impl Iterator<Item = &'a str>,
    depth: usize,
) -> Option<Expr> {
    if depth > MAX_EXPR_DEPTH {
        return None;
    }
    match tokens.next()? {
        "L" => Some(Expr::Lit(Value::decode(tokens.next()?)?)),
        "I" => Some(Expr::Ident(unescape_token(tokens.next()?)?)),
        "U" => {
            let op = match tokens.next()? {
                "-" => UnOp::Neg,
                "!" => UnOp::Not,
                _ => return None,
            };
            let inner = decode_expr_tokens(tokens, depth + 1)?;
            Some(Expr::Unary {
                op,
                expr: Box::new(inner),
            })
        }
        "B" => {
            let op = parse_binop(tokens.next()?)?;
            let lhs = decode_expr_tokens(tokens, depth + 1)?;
            let rhs = decode_expr_tokens(tokens, depth + 1)?;
            Some(Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            })
        }
        "A" => {
            let func = AggFunc::parse(tokens.next()?)?;
            let lens = unescape_token(tokens.next()?)?;
            let rel_start = tokens.next()?.parse().ok()?;
            let rel_end = tokens.next()?.parse().ok()?;
            Some(Expr::Agg {
                func,
                lens,
                rel_start,
                rel_end,
            })
        }
        _ => None,
    }
}

fn push_range(tokens: &mut Vec<String>, range: Option<(Timestamp, Timestamp)>) {
    match range {
        None => tokens.push("0".to_string()),
        Some((s, e)) => {
            tokens.push("1".to_string());
            tokens.push(s.to_string());
            tokens.push(e.to_string());
        }
    }
}

fn parse_range<'a>(
    tokens: &mut impl Iterator<Item = &'a str>,
) -> Option<Option<(Timestamp, Timestamp)>> {
    match tokens.next()? {
        "0" => Some(None),
        "1" => {
            let s = tokens.next()?.parse().ok()?;
            let e = tokens.next()?.parse().ok()?;
            Some(Some((s, e)))
        }
        _ => None,
    }
}

impl SchemaOp {
    pub(crate) fn encode(&self) -> String {
        let mut tokens: Vec<String> = Vec::new();
        match self {
            SchemaOp::CreateLens { name, ty, axes } => {
                tokens.push("CREATE".to_string());
                tokens.push(escape_token(name));
                tokens.push(ty.as_str().to_string());
                for axis in axes {
                    tokens.push(escape_token(axis));
                }
            }
            SchemaOp::DeriveLens { name, expr, range } => {
                tokens.push("DERIVE".to_string());
                tokens.push(escape_token(name));
                push_range(&mut tokens, *range);
                encode_expr_into(expr, &mut tokens);
            }
            SchemaOp::XderiveLens { name, expr, range } => {
                tokens.push("XDERIVE".to_string());
                tokens.push(escape_token(name));
                push_range(&mut tokens, *range);
                encode_expr_into(expr, &mut tokens);
            }
            SchemaOp::DropLens { name } => {
                tokens.push("DROP".to_string());
                tokens.push(escape_token(name));
            }
            SchemaOp::SetTtl { name, secs } => {
                tokens.push("SETTTL".to_string());
                tokens.push(escape_token(name));
                tokens.push(secs.to_string());
            }
            SchemaOp::UnsetTtl { name } => {
                tokens.push("UNSETTTL".to_string());
                tokens.push(escape_token(name));
            }
            SchemaOp::SetCompact { name, threshold } => {
                tokens.push("SETCOMPACT".to_string());
                tokens.push(escape_token(name));
                tokens.push(threshold.to_string());
            }
            SchemaOp::UnsetCompact { name } => {
                tokens.push("UNSETCOMPACT".to_string());
                tokens.push(escape_token(name));
            }
        }
        tokens.join(" ")
    }

    pub(crate) fn decode(s: &str) -> Option<Self> {
        let mut tokens = s.trim().split(' ');
        let tag = tokens.next()?;
        let op = match tag {
            "CREATE" => {
                let name = unescape_token(tokens.next()?)?;
                let ty = Type::parse(tokens.next()?)?;
                let mut axes = Vec::new();
                for tok in tokens.by_ref() {
                    axes.push(unescape_token(tok)?);
                }
                SchemaOp::CreateLens { name, ty, axes }
            }
            "DERIVE" => {
                let name = unescape_token(tokens.next()?)?;
                let range = parse_range(&mut tokens)?;
                let expr = decode_expr_tokens(&mut tokens, 0)?;
                if tokens.next().is_some() {
                    return None;
                }
                SchemaOp::DeriveLens { name, expr, range }
            }
            "XDERIVE" => {
                let name = unescape_token(tokens.next()?)?;
                let range = parse_range(&mut tokens)?;
                let expr = decode_expr_tokens(&mut tokens, 0)?;
                if tokens.next().is_some() {
                    return None;
                }
                SchemaOp::XderiveLens { name, expr, range }
            }
            "DROP" => {
                let name = unescape_token(tokens.next()?)?;
                if tokens.next().is_some() {
                    return None;
                }
                SchemaOp::DropLens { name }
            }
            "SETTTL" => {
                let name = unescape_token(tokens.next()?)?;
                let secs = tokens.next()?.parse().ok()?;
                if tokens.next().is_some() {
                    return None;
                }
                SchemaOp::SetTtl { name, secs }
            }
            "UNSETTTL" => {
                let name = unescape_token(tokens.next()?)?;
                if tokens.next().is_some() {
                    return None;
                }
                SchemaOp::UnsetTtl { name }
            }
            "SETCOMPACT" => {
                let name = unescape_token(tokens.next()?)?;
                let threshold = tokens.next()?.parse().ok()?;
                if tokens.next().is_some() {
                    return None;
                }
                SchemaOp::SetCompact { name, threshold }
            }
            "UNSETCOMPACT" => {
                let name = unescape_token(tokens.next()?)?;
                if tokens.next().is_some() {
                    return None;
                }
                SchemaOp::UnsetCompact { name }
            }
            _ => return None,
        };
        Some(op)
    }
}

/// Parse a literal cell value from CSV (`copy_csv`).
///
/// Supports `null`, `true`/`false`, quoted `"..."` strings (with `\"` and `\\`
/// unescaping), integers (`i64`), and floats (`f64`).
pub(crate) fn parse_csv_value(raw: &str) -> Option<Value> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s == "null" {
        return Some(Value::Null);
    }
    if s == "true" {
        return Some(Value::Bool(true));
    }
    if s == "false" {
        return Some(Value::Bool(false));
    }
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next()? {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
            } else {
                out.push(c);
            }
        }
        return Some(Value::Str(Arc::from(out.as_str())));
    }
    if let Ok(i) = s.parse::<i64>() {
        return Some(Value::Int(i));
    }
    if let Ok(f) = s.parse::<f64>()
        && f.is_finite()
    {
        return Some(Value::Float(f));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::{avg, lens};
    use hegel::TestCase;
    use hegel::generators as gs;
    use pretty_assertions::assert_eq;

    #[test]
    fn roundtrip_all_schema_ops() {
        let ops = vec![
            SchemaOp::CreateLens {
                name: "temp".into(),
                ty: Type::Float,
                axes: vec![],
            },
            SchemaOp::CreateLens {
                name: "grid space".into(),
                ty: Type::Int,
                axes: vec!["t".into(), "x".into(), "y".into()],
            },
            SchemaOp::DeriveLens {
                name: "f".into(),
                expr: lens("temp") * 1.8 + 32.0,
                range: Some((0, 1000)),
            },
            SchemaOp::XderiveLens {
                name: "f_mat".into(),
                expr: avg("temp", -3600, 0).gt(20.0).and(!lens("flag")),
                range: None,
            },
            SchemaOp::DropLens {
                name: "temp".into(),
            },
            SchemaOp::SetTtl {
                name: "temp".into(),
                secs: 3600,
            },
            SchemaOp::UnsetTtl {
                name: "temp".into(),
            },
            SchemaOp::SetCompact {
                name: "temp".into(),
                threshold: 16,
            },
            SchemaOp::UnsetCompact {
                name: "temp".into(),
            },
        ];
        for op in ops {
            let enc = op.encode();
            let dec = SchemaOp::decode(&enc).expect("decode schema op");
            assert_eq!(op, dec);
        }
    }

    #[hegel::test]
    fn pbt_decode_never_panics(tc: TestCase) {
        let s = tc.draw(gs::text().max_size(256));
        let _ = SchemaOp::decode(&s);
    }

    #[test]
    fn parse_csv_values() {
        assert_eq!(parse_csv_value("42"), Some(Value::Int(42)));
        assert_eq!(parse_csv_value("-7"), Some(Value::Int(-7)));
        assert_eq!(parse_csv_value("3.5"), Some(Value::Float(3.5)));
        assert_eq!(parse_csv_value("true"), Some(Value::Bool(true)));
        assert_eq!(parse_csv_value("false"), Some(Value::Bool(false)));
        assert_eq!(parse_csv_value("null"), Some(Value::Null));
        assert_eq!(
            parse_csv_value("\"hi\\\"there\""),
            Some(Value::Str(Arc::from("hi\"there")))
        );
        assert_eq!(parse_csv_value("   "), None);
    }
}
