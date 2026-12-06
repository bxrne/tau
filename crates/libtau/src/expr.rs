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
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Int => "int",
            Self::Float => "float",
            Self::Str => "str",
            Self::Bool => "bool",
        }
    }

    /// Parse from `"int"`, `"float"`, `"str"`, or `"bool"`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "int" => Some(Self::Int),
            "float" => Some(Self::Float),
            "str" => Some(Self::Str),
            "bool" => Some(Self::Bool),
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
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Min => "min",
            Self::Max => "max",
            Self::Avg => "avg",
            Self::Sum => "sum",
            Self::Count => "count",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "min" => Some(Self::Min),
            "max" => Some(Self::Max),
            "avg" => Some(Self::Avg),
            "sum" => Some(Self::Sum),
            "count" => Some(Self::Count),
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
        expr: Box<Self>,
    },
    Binary {
        op: BinOp,
        lhs: Box<Self>,
        rhs: Box<Self>,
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
    pub fn binary(op: BinOp, lhs: impl Into<Self>, rhs: impl Into<Self>) -> Self {
        Self::Binary {
            op,
            lhs: Box::new(lhs.into()),
            rhs: Box::new(rhs.into()),
        }
    }

    pub fn unary(op: UnOp, expr: impl Into<Self>) -> Self {
        Self::Unary {
            op,
            expr: Box::new(expr.into()),
        }
    }

    #[must_use]
    pub fn eq(self, rhs: impl Into<Self>) -> Self {
        Self::binary(BinOp::Eq, self, rhs)
    }

    #[must_use]
    pub fn ne(self, rhs: impl Into<Self>) -> Self {
        Self::binary(BinOp::NotEq, self, rhs)
    }

    #[must_use]
    pub fn lt(self, rhs: impl Into<Self>) -> Self {
        Self::binary(BinOp::Lt, self, rhs)
    }

    #[must_use]
    pub fn le(self, rhs: impl Into<Self>) -> Self {
        Self::binary(BinOp::LtEq, self, rhs)
    }

    #[must_use]
    pub fn gt(self, rhs: impl Into<Self>) -> Self {
        Self::binary(BinOp::Gt, self, rhs)
    }

    #[must_use]
    pub fn ge(self, rhs: impl Into<Self>) -> Self {
        Self::binary(BinOp::GtEq, self, rhs)
    }

    #[must_use]
    pub fn and(self, rhs: impl Into<Self>) -> Self {
        Self::binary(BinOp::And, self, rhs)
    }

    #[must_use]
    pub fn or(self, rhs: impl Into<Self>) -> Self {
        Self::binary(BinOp::Or, self, rhs)
    }
}

impl<V: Into<Value>> From<V> for Expr {
    fn from(v: V) -> Self {
        Self::Lit(v.into())
    }
}

impl<R: Into<Self>> Add<R> for Expr {
    type Output = Self;
    fn add(self, rhs: R) -> Self {
        Self::binary(BinOp::Add, self, rhs)
    }
}

impl<R: Into<Self>> Sub<R> for Expr {
    type Output = Self;
    fn sub(self, rhs: R) -> Self {
        Self::binary(BinOp::Sub, self, rhs)
    }
}

impl<R: Into<Self>> Mul<R> for Expr {
    type Output = Self;
    fn mul(self, rhs: R) -> Self {
        Self::binary(BinOp::Mul, self, rhs)
    }
}

impl<R: Into<Self>> Div<R> for Expr {
    type Output = Self;
    fn div(self, rhs: R) -> Self {
        Self::binary(BinOp::Div, self, rhs)
    }
}

impl<R: Into<Self>> Rem<R> for Expr {
    type Output = Self;
    fn rem(self, rhs: R) -> Self {
        Self::binary(BinOp::Mod, self, rhs)
    }
}

impl Neg for Expr {
    type Output = Self;
    fn neg(self) -> Self {
        Self::unary(UnOp::Neg, self)
    }
}

impl Not for Expr {
    type Output = Self;
    fn not(self) -> Self {
        Self::unary(UnOp::Not, self)
    }
}
