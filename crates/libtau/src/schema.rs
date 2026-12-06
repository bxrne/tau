//! Self-contained binary-safe text codec for persisting lens schema operations
//! in the WAL and `SSTable` manifest without any SQL parser or external deps.

use std::sync::Arc;

use crate::expr::{AggFunc, BinOp, Expr, Type, UnOp};
use crate::model::Timestamp;
use crate::services::store::Codec;
use crate::value::Value;

const MAX_EXPR_DEPTH: usize = 256;

/// Height of `expr`: the number of edges on the longest root-to-leaf path.
/// Mirrors the recursion depth [`SchemaOp::decode`] tracks, so an expression
/// within the limit always encodes and replays cleanly. Saturates just above
/// [`MAX_EXPR_DEPTH`] so hostile in-memory trees cannot overflow the stack
/// before the limit rejects them.
pub fn expr_depth(expr: &Expr) -> usize {
    fn go(e: &Expr, depth: usize) -> usize {
        if depth > MAX_EXPR_DEPTH {
            return depth;
        }
        match e {
            Expr::Lit(_) | Expr::Ident(_) | Expr::Agg { .. } => depth,
            Expr::Unary { expr, .. } => go(expr, depth.saturating_add(1)),
            Expr::Binary { lhs, rhs, .. } => {
                go(lhs, depth.saturating_add(1)).max(go(rhs, depth.saturating_add(1)))
            }
        }
    }
    go(expr, 0)
}

/// `Err` when `expr` is deeper than [`MAX_EXPR_DEPTH`]; such an expression
/// would encode but then silently fail to replay, so persistence rejects it.
pub fn ensure_expr_depth(expr: &Expr) -> Result<(), String> {
    let depth = expr_depth(expr);
    if depth > MAX_EXPR_DEPTH {
        Err(format!(
            "expression depth {depth} exceeds the supported maximum of {MAX_EXPR_DEPTH}"
        ))
    } else {
        Ok(())
    }
}

/// Persisted schema DDL operation.
#[derive(Debug, Clone, PartialEq)]
pub enum SchemaOp {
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
        out.push(char::from_u32(a.checked_mul(16)?.checked_add(b)?)?);
    }
    Some(out)
}

const fn binop_tag(op: BinOp) -> &'static str {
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
            let inner = decode_expr_tokens(tokens, depth.saturating_add(1))?;
            Some(Expr::Unary {
                op,
                expr: Box::new(inner),
            })
        }
        "B" => {
            let op = parse_binop(tokens.next()?)?;
            let lhs = decode_expr_tokens(tokens, depth.saturating_add(1))?;
            let rhs = decode_expr_tokens(tokens, depth.saturating_add(1))?;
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

#[expect(
    clippy::option_option,
    reason = "an outer None is a parse error, an inner None is an absent range token"
)]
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
            Self::CreateLens { name, ty, axes } => {
                tokens.push("CREATE".to_string());
                tokens.push(escape_token(name));
                tokens.push(ty.as_str().to_string());
                for axis in axes {
                    tokens.push(escape_token(axis));
                }
            }
            Self::DeriveLens { name, expr, range } => {
                tokens.push("DERIVE".to_string());
                tokens.push(escape_token(name));
                push_range(&mut tokens, *range);
                encode_expr_into(expr, &mut tokens);
            }
            Self::XderiveLens { name, expr, range } => {
                tokens.push("XDERIVE".to_string());
                tokens.push(escape_token(name));
                push_range(&mut tokens, *range);
                encode_expr_into(expr, &mut tokens);
            }
            Self::DropLens { name } => {
                tokens.push("DROP".to_string());
                tokens.push(escape_token(name));
            }
            Self::SetTtl { name, secs } => {
                tokens.push("SETTTL".to_string());
                tokens.push(escape_token(name));
                tokens.push(secs.to_string());
            }
            Self::UnsetTtl { name } => {
                tokens.push("UNSETTTL".to_string());
                tokens.push(escape_token(name));
            }
            Self::SetCompact { name, threshold } => {
                tokens.push("SETCOMPACT".to_string());
                tokens.push(escape_token(name));
                tokens.push(threshold.to_string());
            }
            Self::UnsetCompact { name } => {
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
                Self::CreateLens { name, ty, axes }
            }
            "DERIVE" => {
                let name = unescape_token(tokens.next()?)?;
                let range = parse_range(&mut tokens)?;
                let expr = decode_expr_tokens(&mut tokens, 0)?;
                if tokens.next().is_some() {
                    return None;
                }
                Self::DeriveLens { name, expr, range }
            }
            "XDERIVE" => {
                let name = unescape_token(tokens.next()?)?;
                let range = parse_range(&mut tokens)?;
                let expr = decode_expr_tokens(&mut tokens, 0)?;
                if tokens.next().is_some() {
                    return None;
                }
                Self::XderiveLens { name, expr, range }
            }
            "DROP" => {
                let name = unescape_token(tokens.next()?)?;
                if tokens.next().is_some() {
                    return None;
                }
                Self::DropLens { name }
            }
            "SETTTL" => {
                let name = unescape_token(tokens.next()?)?;
                let secs = tokens.next()?.parse().ok()?;
                if tokens.next().is_some() {
                    return None;
                }
                Self::SetTtl { name, secs }
            }
            "UNSETTTL" => {
                let name = unescape_token(tokens.next()?)?;
                if tokens.next().is_some() {
                    return None;
                }
                Self::UnsetTtl { name }
            }
            "SETCOMPACT" => {
                let name = unescape_token(tokens.next()?)?;
                let threshold = tokens.next()?.parse().ok()?;
                if tokens.next().is_some() {
                    return None;
                }
                Self::SetCompact { name, threshold }
            }
            "UNSETCOMPACT" => {
                let name = unescape_token(tokens.next()?)?;
                if tokens.next().is_some() {
                    return None;
                }
                Self::UnsetCompact { name }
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
pub fn parse_csv_value(raw: &str) -> Option<Value> {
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
        let inner = s.get(1..s.len().saturating_sub(1)).unwrap_or("");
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

    #[hegel::test]
    fn pbt_decode_never_panics(tc: TestCase) {
        let s = tc.draw(gs::text().max_size(256));
        drop(SchemaOp::decode(&s));
    }

    /// A chain of `n` nested unary wrappers around a literal.
    fn unary_chain(n: usize) -> Expr {
        let mut expr = Expr::Lit(Value::Int(1));
        for _ in 0..n {
            expr = Expr::unary(UnOp::Neg, expr);
        }
        expr
    }

    #[test]
    fn expr_depth_counts_nesting_edges() {
        assert_eq!(expr_depth(&Expr::Lit(Value::Int(1))), 0);
        assert_eq!(expr_depth(&unary_chain(3)), 3);
    }

    #[test]
    fn deep_expr_at_limit_256_encodes_and_decodes() {
        let expr = unary_chain(256);
        assert_eq!(expr_depth(&expr), 256);
        let op = SchemaOp::DeriveLens {
            name: "d".into(),
            expr,
            range: None,
        };
        let encoded = op.encode();
        assert_eq!(SchemaOp::decode(&encoded), Some(op));
    }

    #[test]
    fn deep_expr_beyond_limit_257_fails_decode() {
        let op = SchemaOp::DeriveLens {
            name: "d".into(),
            expr: unary_chain(257),
            range: None,
        };
        // decode (the replay path) rejects it; the db layer must reject it at
        // derive time so such an expression is never persisted.
        assert_eq!(SchemaOp::decode(&op.encode()), None);
    }
}
