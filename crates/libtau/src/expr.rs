//! Composable temporal expressions, types, and aggregate functions.
//!
//! Expressions are built directly in Rust (or via `pytau` Python operator
//! composition) without a text SQL parser:
//!
//! ```
//! use libtau::expr::{avg, lens};
//!
//! let fahrenheit = lens("temp") * 1.8 + 32.0;
//! let hot = lens("temp").gt(25.0).and(avg("temp", -3600, 0).gt(20.0));
//! ```

use std::fmt;
use std::ops::{Add, Div, Mul, Neg, Not, Rem, Sub};

use crate::model::Timestamp;
use crate::value::Value;

/// Declared value type for a base lens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
    Int,
    Float,
    Str,
    Bool,
}

impl Type {
    /// Short lowercase tag used in schema persistence and error messages.
    pub fn as_str(self) -> &'static str {
        match self {
            Type::Int => "int",
            Type::Float => "float",
            Type::Str => "str",
            Type::Bool => "bool",
        }
    }

    /// Parse from `"int"`, `"float"`, `"str"`, or `"bool"`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "int" => Some(Type::Int),
            "float" => Some(Type::Float),
            "str" => Some(Type::Str),
            "bool" => Some(Type::Bool),
            _ => None,
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Aggregation function applied to a lens over a time range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFunc {
    Min,
    Max,
    Avg,
    Sum,
    Count,
}

impl AggFunc {
    pub fn as_str(self) -> &'static str {
        match self {
            AggFunc::Min => "min",
            AggFunc::Max => "max",
            AggFunc::Avg => "avg",
            AggFunc::Sum => "sum",
            AggFunc::Count => "count",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "min" => Some(AggFunc::Min),
            "max" => Some(AggFunc::Max),
            "avg" => Some(AggFunc::Avg),
            "sum" => Some(AggFunc::Sum),
            "count" => Some(AggFunc::Count),
            _ => None,
        }
    }
}

impl fmt::Display for AggFunc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

/// Composable expression tree used by derived lenses and range filters.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Lit(Value),
    Ident(String),
    Unary {
        op: UnOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    /// Aggregate `lens` over the relative window `[t + rel_start, t + rel_end)`.
    Agg {
        func: AggFunc,
        lens: String,
        rel_start: Timestamp,
        rel_end: Timestamp,
    },
}

/// Reference another lens by name inside an expression.
pub fn lens(name: impl Into<String>) -> Expr {
    Expr::Ident(name.into())
}

/// Wrap a constant value as an expression.
pub fn lit(v: impl Into<Value>) -> Expr {
    Expr::Lit(v.into())
}

/// Aggregate `lens` over `[t + rel_start, t + rel_end)` relative to evaluation time `t`.
pub fn agg(
    func: AggFunc,
    lens: impl Into<String>,
    rel_start: Timestamp,
    rel_end: Timestamp,
) -> Expr {
    Expr::Agg {
        func,
        lens: lens.into(),
        rel_start,
        rel_end,
    }
}

pub fn min(lens: impl Into<String>, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
    agg(AggFunc::Min, lens, rel_start, rel_end)
}

pub fn max(lens: impl Into<String>, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
    agg(AggFunc::Max, lens, rel_start, rel_end)
}

pub fn avg(lens: impl Into<String>, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
    agg(AggFunc::Avg, lens, rel_start, rel_end)
}

pub fn sum(lens: impl Into<String>, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
    agg(AggFunc::Sum, lens, rel_start, rel_end)
}

pub fn count(lens: impl Into<String>, rel_start: Timestamp, rel_end: Timestamp) -> Expr {
    agg(AggFunc::Count, lens, rel_start, rel_end)
}

impl Expr {
    pub fn binary(op: BinOp, lhs: impl Into<Expr>, rhs: impl Into<Expr>) -> Self {
        Expr::Binary {
            op,
            lhs: Box::new(lhs.into()),
            rhs: Box::new(rhs.into()),
        }
    }

    pub fn unary(op: UnOp, expr: impl Into<Expr>) -> Self {
        Expr::Unary {
            op,
            expr: Box::new(expr.into()),
        }
    }

    pub fn eq(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinOp::Eq, self, rhs)
    }

    pub fn ne(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinOp::NotEq, self, rhs)
    }

    pub fn lt(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinOp::Lt, self, rhs)
    }

    pub fn le(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinOp::LtEq, self, rhs)
    }

    pub fn gt(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinOp::Gt, self, rhs)
    }

    pub fn ge(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinOp::GtEq, self, rhs)
    }

    pub fn and(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinOp::And, self, rhs)
    }

    pub fn or(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinOp::Or, self, rhs)
    }
}

impl<V: Into<Value>> From<V> for Expr {
    fn from(v: V) -> Self {
        Expr::Lit(v.into())
    }
}

impl<R: Into<Expr>> Add<R> for Expr {
    type Output = Expr;
    fn add(self, rhs: R) -> Expr {
        Expr::binary(BinOp::Add, self, rhs)
    }
}

impl<R: Into<Expr>> Sub<R> for Expr {
    type Output = Expr;
    fn sub(self, rhs: R) -> Expr {
        Expr::binary(BinOp::Sub, self, rhs)
    }
}

impl<R: Into<Expr>> Mul<R> for Expr {
    type Output = Expr;
    fn mul(self, rhs: R) -> Expr {
        Expr::binary(BinOp::Mul, self, rhs)
    }
}

impl<R: Into<Expr>> Div<R> for Expr {
    type Output = Expr;
    fn div(self, rhs: R) -> Expr {
        Expr::binary(BinOp::Div, self, rhs)
    }
}

impl<R: Into<Expr>> Rem<R> for Expr {
    type Output = Expr;
    fn rem(self, rhs: R) -> Expr {
        Expr::binary(BinOp::Mod, self, rhs)
    }
}

impl Neg for Expr {
    type Output = Expr;
    fn neg(self) -> Expr {
        Expr::unary(UnOp::Neg, self)
    }
}

impl Not for Expr {
    type Output = Expr;
    fn not(self) -> Expr {
        Expr::unary(UnOp::Not, self)
    }
}
