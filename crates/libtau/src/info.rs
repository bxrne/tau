//! Summary info for lenses and databases, in the style of pandas
//! `DataFrame.info()` and `Series.describe()`.
//!
//! [`LensInfo`] reports schema facts (name, kind, declared dtype, axes, TTL),
//! storage facts (layer count, stored tau count, write-time range) and a
//! [`LensStats`] summary computed over the resolved segment view: the same
//! merged segments a full-axis `range` scan returns. Statistics are per
//! segment, so they match a `describe()` of the exported frame. They are not
//! duration-weighted; use `avg` for the time-weighted mean.
//!
//! The stats variant follows the values seen: all-numeric segments give
//! [`LensStats::Numeric`], all-string [`LensStats::Text`], all-bool
//! [`LensStats::Bool`], anything else [`LensStats::Mixed`]. A lens with no
//! usable values falls back to its declared type; a lazy derived lens with
//! no data reports mixed counts of zero.
//!
//! `null_segments` counts resolved segments whose value is `Null`. Numeric
//! stats additionally skip non-finite floats (`inf`, `NaN`), reported
//! separately as `non_finite`.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;

use crate::expr::Type;
use crate::model::Timestamp;
use crate::value::Value;

/// Whether a lens stores facts, evaluates an expression on read, or stores
/// its expression result (materialised).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensKind {
    /// Declared base lens created with `create_lens`.
    Base,
    /// Lazy derived lens created with `derive`. Stores nothing.
    Derived,
    /// Materialised derived lens created with `xderive`.
    Materialised,
}

impl LensKind {
    /// Short lowercase tag: `base`, `derived` or `materialised`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Derived => "derived",
            Self::Materialised => "materialised",
        }
    }
}

impl fmt::Display for LensKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Value summary of a lens, dynamic on the dtype of the resolved segments.
#[derive(Debug, Clone, PartialEq)]
pub enum LensStats {
    /// All usable values were `Int` or finite `Float`.
    Numeric(NumericStats),
    /// All usable values were `Str`.
    Text(TextStats),
    /// All usable values were `Bool`.
    Bool(BoolStats),
    /// Values spanned more than one category (only derived lenses can).
    Mixed(MixedStats),
}

/// Numeric summary over finite `Int`/`Float` segment values.
#[derive(Debug, Clone, PartialEq)]
pub struct NumericStats {
    /// Segments with a finite numeric value.
    pub count: usize,
    /// Segments whose value is `Null`.
    pub missing: usize,
    /// Segments whose float value is non-finite (`inf` or `NaN`).
    pub non_finite: usize,
    /// Smallest value.
    pub min: Option<f64>,
    /// Largest value.
    pub max: Option<f64>,
    /// Arithmetic mean over segments.
    pub mean: Option<f64>,
    /// Sample standard deviation (`n - 1` denominator); `None` below 2 values.
    pub stddev: Option<f64>,
    /// 25th percentile, linear interpolation (numpy/pandas default).
    pub p25: Option<f64>,
    /// Median, 50th percentile.
    pub p50: Option<f64>,
    /// 75th percentile, linear interpolation.
    pub p75: Option<f64>,
}

/// String summary over `Str` segment values.
#[derive(Debug, Clone, PartialEq)]
pub struct TextStats {
    /// Segments with a string value.
    pub count: usize,
    /// Segments whose value is `Null`.
    pub missing: usize,
    /// Number of distinct strings.
    pub distinct: usize,
    /// Most frequent string and its segment count. Ties resolve to the
    /// lexicographically smallest string.
    pub most_frequent: Option<(String, usize)>,
    /// Shortest string length in characters.
    pub min_len: Option<usize>,
    /// Longest string length in characters.
    pub max_len: Option<usize>,
    /// Mean string length in characters.
    pub mean_len: Option<f64>,
}

/// Bool summary over `Bool` segment values.
#[derive(Debug, Clone, PartialEq)]
pub struct BoolStats {
    /// Segments with a bool value.
    pub count: usize,
    /// Segments whose value is `Null`.
    pub missing: usize,
    /// Segments with value `true`.
    pub true_count: usize,
    /// Segments with value `false`.
    pub false_count: usize,
    /// `true_count / count`; `None` when count is zero.
    pub true_fraction: Option<f64>,
}

/// Per-type counts for mixed-type values.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MixedStats {
    /// Segments with a non-null value, of any type.
    pub count: usize,
    /// Segments whose value is `Null`.
    pub missing: usize,
    /// Segments with an `Int` value.
    pub int_count: usize,
    /// Segments with a `Float` value, finite or not.
    pub float_count: usize,
    /// Segments with a `Str` value.
    pub str_count: usize,
    /// Segments with a `Bool` value.
    pub bool_count: usize,
}

/// Summary of one lens: schema, storage, and value stats over the resolved
/// view (live, or pinned when `as_of` is set).
#[derive(Debug, Clone, PartialEq)]
pub struct LensInfo {
    /// Lens name.
    pub name: String,
    /// Base, lazy derived or materialised.
    pub kind: LensKind,
    /// Declared value type. `None` only for lazy derived lenses.
    pub dtype: Option<Type>,
    /// Multi-axis names; empty for 1-D lenses.
    pub axes: Vec<String>,
    /// TTL in seconds, when set.
    pub ttl_secs: Option<i64>,
    /// Transaction-time pin used for the segment view; `None` for live.
    pub as_of: Option<i64>,
    /// Stored layers (0 for lazy derived lenses).
    pub layers: usize,
    /// Taus stored across all layers, before newest-wins resolution.
    pub stored_taus: usize,
    /// Earliest layer `written_at`; `None` when nothing is stored.
    pub first_written_at: Option<i64>,
    /// Latest layer `written_at`; `None` when nothing is stored.
    pub last_written_at: Option<i64>,
    /// Start of the first resolved segment. For multi-axis lenses, the
    /// stored axis-0 extent instead. `None` when the view is empty.
    pub valid_from: Option<Timestamp>,
    /// End of the last resolved segment. `None` when the view is empty.
    pub valid_to: Option<Timestamp>,
    /// Resolved segments in the view. 0 for multi-axis lenses.
    pub segments: usize,
    /// Sum of resolved segment durations. 0 for multi-axis lenses.
    pub covered: i64,
    /// Resolved segments whose value is `Null`.
    pub null_segments: usize,
    /// Value summary by dtype. `None` for multi-axis lenses, whose values
    /// have no single resolved segment list.
    pub stats: Option<LensStats>,
}

/// Summary of one database: its lens infos, sorted by lens name.
#[derive(Debug, Clone, PartialEq)]
pub struct DatabaseInfo {
    /// Database name.
    pub name: String,
    /// Whether this database is the active one.
    pub active: bool,
    /// Per-lens summaries, sorted by lens name.
    pub lenses: Vec<LensInfo>,
}

/// Coerce an `Int` to `f64` for statistics. Lossy above 2^53, as numeric
/// promotion elsewhere in the engine.
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "i64 to f64 is the documented numeric-promotion rule for expressions"
)]
const fn int_to_f64(i: i64) -> f64 {
    i as f64
}

/// Linear-interpolation percentile of a sorted slice (numpy/pandas default).
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the percentile rank is a non-negative fraction of the value count"
)]
fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    let n = sorted.len();
    if n == 0 {
        return None;
    }
    let rank = p * (n.saturating_sub(1) as f64);
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    let lo_v = *sorted.get(lo)?;
    let hi_v = *sorted.get(hi)?;
    Some((hi_v - lo_v).mul_add(rank - lo as f64, lo_v))
}

/// Arithmetic mean and sample standard deviation.
#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "segment counts convert to f64 for mean and variance"
)]
fn mean_stddev(values: &[f64]) -> (Option<f64>, Option<f64>) {
    if values.is_empty() {
        return (None, None);
    }
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    if values.len() < 2 {
        return (Some(mean), None);
    }
    let ss: f64 = values.iter().map(|v| (v - mean) * (v - mean)).sum();
    (Some(mean), Some((ss / (n - 1.0)).sqrt()))
}

fn numeric_stats(mut values: Vec<f64>, missing: usize, non_finite: usize) -> NumericStats {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let (mean, stddev) = mean_stddev(&values);
    NumericStats {
        count: values.len(),
        missing,
        non_finite,
        min: values.first().copied(),
        max: values.last().copied(),
        mean,
        stddev,
        p25: percentile(&values, 0.25),
        p50: percentile(&values, 0.5),
        p75: percentile(&values, 0.75),
    }
}

/// Running tallies over segment values, folded into a [`LensStats`] by
/// [`Tally::finish`].
#[derive(Default)]
struct Tally {
    missing: usize,
    numeric: Vec<f64>,
    non_finite: usize,
    int_count: usize,
    float_count: usize,
    str_count: usize,
    bool_count: usize,
    true_count: usize,
    freq: HashMap<String, usize>,
    len_total: usize,
    min_len: Option<usize>,
    max_len: Option<usize>,
}

impl Tally {
    fn add(&mut self, value: &Value) {
        match value {
            Value::Null => self.missing = self.missing.saturating_add(1),
            Value::Int(i) => {
                self.int_count = self.int_count.saturating_add(1);
                self.numeric.push(int_to_f64(*i));
            }
            Value::Float(f) => {
                self.float_count = self.float_count.saturating_add(1);
                if f.is_finite() {
                    self.numeric.push(*f);
                } else {
                    self.non_finite = self.non_finite.saturating_add(1);
                }
            }
            Value::Str(s) => {
                self.str_count = self.str_count.saturating_add(1);
                let len = s.chars().count();
                self.len_total = self.len_total.saturating_add(len);
                self.min_len = Some(self.min_len.map_or(len, |m: usize| m.min(len)));
                self.max_len = Some(self.max_len.map_or(len, |m: usize| m.max(len)));
                let count = self.freq.entry(s.to_string()).or_insert(0);
                *count = count.saturating_add(1);
            }
            Value::Bool(b) => {
                self.bool_count = self.bool_count.saturating_add(1);
                if *b {
                    self.true_count = self.true_count.saturating_add(1);
                }
            }
        }
    }

    fn finish(self, declared: Option<Type>) -> LensStats {
        let has_numeric = self.int_count > 0 || self.float_count > 0;
        let categories = usize::from(has_numeric)
            .saturating_add(usize::from(self.str_count > 0))
            .saturating_add(usize::from(self.bool_count > 0));
        if categories > 1 {
            return LensStats::Mixed(MixedStats {
                count: self
                    .int_count
                    .saturating_add(self.float_count)
                    .saturating_add(self.str_count)
                    .saturating_add(self.bool_count),
                missing: self.missing,
                int_count: self.int_count,
                float_count: self.float_count,
                str_count: self.str_count,
                bool_count: self.bool_count,
            });
        }
        if self.str_count > 0 {
            return LensStats::Text(self.text_stats());
        }
        if self.bool_count > 0 {
            return LensStats::Bool(BoolStats {
                count: self.bool_count,
                missing: self.missing,
                true_count: self.true_count,
                false_count: self.bool_count.saturating_sub(self.true_count),
                true_fraction: true_fraction(self.true_count, self.bool_count),
            });
        }
        if has_numeric {
            return LensStats::Numeric(numeric_stats(self.numeric, self.missing, self.non_finite));
        }
        match declared {
            Some(Type::Str) => LensStats::Text(TextStats {
                count: 0,
                missing: self.missing,
                distinct: 0,
                most_frequent: None,
                min_len: None,
                max_len: None,
                mean_len: None,
            }),
            Some(Type::Bool) => LensStats::Bool(BoolStats {
                count: 0,
                missing: self.missing,
                true_count: 0,
                false_count: 0,
                true_fraction: None,
            }),
            Some(Type::Int | Type::Float) => {
                LensStats::Numeric(numeric_stats(Vec::new(), self.missing, 0))
            }
            None => LensStats::Mixed(MixedStats {
                missing: self.missing,
                ..MixedStats::default()
            }),
        }
    }

    fn text_stats(self) -> TextStats {
        #[expect(
            clippy::as_conversions,
            clippy::cast_precision_loss,
            reason = "segment counts convert to f64 for mean length"
        )]
        let mean_len = Some(self.len_total as f64 / self.str_count as f64);
        let distinct = self.freq.len();
        let most_frequent =
            self.freq
                .into_iter()
                .fold(
                    Option::<(String, usize)>::None,
                    |best, (value, count)| match best {
                        None => Some((value, count)),
                        Some((bv, bc)) if count > bc || (count == bc && value < bv) => {
                            Some((value, count))
                        }
                        Some(prev) => Some(prev),
                    },
                );
        TextStats {
            count: self.str_count,
            missing: self.missing,
            distinct,
            most_frequent,
            min_len: self.min_len,
            max_len: self.max_len,
            mean_len,
        }
    }
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "bool counts convert to f64 for the true fraction"
)]
fn true_fraction(true_count: usize, bool_count: usize) -> Option<f64> {
    if bool_count == 0 {
        None
    } else {
        Some(true_count as f64 / bool_count as f64)
    }
}

/// Summarise resolved `(start, end, value)` segments.
///
/// Classification follows the non-null values present. With no usable
/// values, `declared` picks the variant (zero counts); a lazy derived lens
/// with no data and no declared type reports [`LensStats::Mixed`] zeros.
#[must_use]
pub fn stats_from_segments(
    segments: &[(Timestamp, Timestamp, Value)],
    declared: Option<Type>,
) -> LensStats {
    let mut tally = Tally::default();
    for (_, _, value) in segments {
        tally.add(value);
    }
    tally.finish(declared)
}

fn fmt_opt_f64(v: Option<f64>) -> String {
    v.map_or_else(|| "none".to_string(), |x| x.to_string())
}

impl fmt::Display for LensInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let dtype = self.dtype.map_or("unknown", Type::as_str);
        write!(f, "Lens '{}' ({}, dtype={}", self.name, self.kind, dtype)?;
        if let Some(a) = self.as_of {
            write!(f, ", as of {a}")?;
        }
        writeln!(f, ")")?;
        if !self.axes.is_empty() {
            writeln!(f, "  axes:         {}", self.axes.join(", "))?;
        }
        match (self.valid_from, self.valid_to) {
            (Some(lo), Some(hi)) => writeln!(f, "  valid time:   [{lo}, {hi})")?,
            _ => writeln!(f, "  valid time:   none")?,
        }
        writeln!(
            f,
            "  segments:     {} (covered {}, null {})",
            self.segments, self.covered, self.null_segments
        )?;
        write!(
            f,
            "  layers:       {} (stored taus {}",
            self.layers, self.stored_taus
        )?;
        if let (Some(first), Some(last)) = (self.first_written_at, self.last_written_at) {
            write!(f, ", written {first}..{last}")?;
        }
        writeln!(f, ")")?;
        match self.ttl_secs {
            Some(secs) => writeln!(f, "  ttl:          {secs}s")?,
            None => writeln!(f, "  ttl:          none")?,
        }
        match &self.stats {
            None => write!(f, "  stats:        unavailable (multi-axis lens)"),
            Some(stats) => {
                writeln!(f, "  stats (per segment):")?;
                match stats {
                    LensStats::Numeric(s) => {
                        writeln!(f, "    count       {}", s.count)?;
                        writeln!(f, "    missing     {}", s.missing)?;
                        if s.non_finite > 0 {
                            writeln!(f, "    non-finite  {}", s.non_finite)?;
                        }
                        writeln!(f, "    min         {}", fmt_opt_f64(s.min))?;
                        writeln!(f, "    max         {}", fmt_opt_f64(s.max))?;
                        writeln!(f, "    mean        {}", fmt_opt_f64(s.mean))?;
                        writeln!(f, "    stddev      {}", fmt_opt_f64(s.stddev))?;
                        writeln!(f, "    25%         {}", fmt_opt_f64(s.p25))?;
                        writeln!(f, "    50%         {}", fmt_opt_f64(s.p50))?;
                        write!(f, "    75%         {}", fmt_opt_f64(s.p75))
                    }
                    LensStats::Text(s) => {
                        writeln!(f, "    count       {}", s.count)?;
                        writeln!(f, "    missing     {}", s.missing)?;
                        writeln!(f, "    distinct    {}", s.distinct)?;
                        match &s.most_frequent {
                            Some((value, count)) => {
                                writeln!(f, "    most frequent {value:?} ({count})")?;
                            }
                            None => writeln!(f, "    most frequent none")?,
                        }
                        writeln!(
                            f,
                            "    len         {}..{} (mean {})",
                            s.min_len
                                .map_or_else(|| "none".to_string(), |x| x.to_string()),
                            s.max_len
                                .map_or_else(|| "none".to_string(), |x| x.to_string()),
                            fmt_opt_f64(s.mean_len)
                        )
                    }
                    LensStats::Bool(s) => {
                        writeln!(f, "    count       {}", s.count)?;
                        writeln!(f, "    missing     {}", s.missing)?;
                        writeln!(f, "    true        {}", s.true_count)?;
                        writeln!(f, "    false       {}", s.false_count)?;
                        write!(f, "    true frac   {}", fmt_opt_f64(s.true_fraction))
                    }
                    LensStats::Mixed(s) => {
                        writeln!(f, "    count       {}", s.count)?;
                        writeln!(f, "    missing     {}", s.missing)?;
                        writeln!(f, "    int         {}", s.int_count)?;
                        writeln!(f, "    float       {}", s.float_count)?;
                        writeln!(f, "    str         {}", s.str_count)?;
                        write!(f, "    bool        {}", s.bool_count)
                    }
                }
            }
        }
    }
}

impl fmt::Display for DatabaseInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.active {
            writeln!(f, "Database '{}' (active)", self.name)?;
        } else {
            writeln!(f, "Database '{}'", self.name)?;
        }
        if self.lenses.is_empty() {
            return write!(f, "  (no lenses)");
        }
        for (i, lens) in self.lenses.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            let dtype = lens.dtype.map_or("unknown", Type::as_str);
            write!(
                f,
                "  {} ({}, {}) segments={} layers={}",
                lens.name, lens.kind, dtype, lens.segments, lens.layers
            )?;
            if let (Some(lo), Some(hi)) = (lens.valid_from, lens.valid_to) {
                write!(f, " [{lo}, {hi})")?;
            }
        }
        Ok(())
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
    use std::sync::Arc;

    use pretty_assertions::assert_eq;

    use super::*;

    fn segs(values: &[Value]) -> Vec<(Timestamp, Timestamp, Value)> {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let start = i64::try_from(i).unwrap_or(0) * 10;
                (start, start + 10, v.clone())
            })
            .collect()
    }

    #[test]
    fn numeric_stats_are_per_segment_not_duration_weighted() {
        // Durations differ wildly; per-segment mean of [10, 20] is 15.
        let segments = vec![
            (0, 10_000, Value::Int(10)),
            (10_000, 10_001, Value::Int(20)),
        ];
        let LensStats::Numeric(s) = stats_from_segments(&segments, Some(Type::Int)) else {
            panic!("expected numeric");
        };
        assert_eq!(s.count, 2);
        assert_eq!(s.mean, Some(15.0));
        assert_eq!(s.min, Some(10.0));
        assert_eq!(s.max, Some(20.0));
        assert_eq!(s.p50, Some(15.0));
    }

    #[test]
    fn numeric_percentiles_interpolate_linearly() {
        let segments = segs(&[
            Value::Float(1.0),
            Value::Float(2.0),
            Value::Float(3.0),
            Value::Float(4.0),
        ]);
        let LensStats::Numeric(s) = stats_from_segments(&segments, Some(Type::Float)) else {
            panic!("expected numeric");
        };
        assert_eq!(s.p25, Some(1.75));
        assert_eq!(s.p50, Some(2.5));
        assert_eq!(s.p75, Some(3.25));
        // Sample stddev of 1..4 is sqrt(5/3).
        assert_eq!(s.stddev, Some((5.0f64 / 3.0).sqrt()));
    }

    #[test]
    fn mixed_int_float_values_stay_numeric() {
        let segments = segs(&[Value::Int(1), Value::Float(2.5)]);
        let LensStats::Numeric(s) = stats_from_segments(&segments, None) else {
            panic!("expected numeric");
        };
        assert_eq!(s.count, 2);
        assert_eq!(s.max, Some(2.5));
    }

    #[test]
    fn nulls_are_missing_and_non_finite_are_counted_separately() {
        let segments = segs(&[
            Value::Float(1.0),
            Value::Null,
            Value::Float(f64::INFINITY),
            Value::Float(f64::NAN),
        ]);
        let LensStats::Numeric(s) = stats_from_segments(&segments, Some(Type::Float)) else {
            panic!("expected numeric");
        };
        assert_eq!(s.count, 1);
        assert_eq!(s.missing, 1);
        assert_eq!(s.non_finite, 2);
        assert_eq!(s.stddev, None);
    }

    #[test]
    fn text_stats_count_distinct_and_break_ties_lexicographically() {
        let segments = segs(&[
            Value::Str(Arc::from("bb")),
            Value::Str(Arc::from("aa")),
            Value::Str(Arc::from("bb")),
            Value::Str(Arc::from("aa")),
            Value::Str(Arc::from("c")),
        ]);
        let LensStats::Text(s) = stats_from_segments(&segments, Some(Type::Str)) else {
            panic!("expected text");
        };
        assert_eq!(s.count, 5);
        assert_eq!(s.distinct, 3);
        assert_eq!(s.most_frequent, Some(("aa".to_string(), 2)));
        assert_eq!(s.min_len, Some(1));
        assert_eq!(s.max_len, Some(2));
        assert_eq!(s.mean_len, Some(9.0 / 5.0));
    }

    #[test]
    fn bool_stats_report_true_fraction() {
        let segments = segs(&[Value::Bool(true), Value::Bool(false), Value::Bool(true)]);
        let LensStats::Bool(s) = stats_from_segments(&segments, Some(Type::Bool)) else {
            panic!("expected bool");
        };
        assert_eq!(s.true_count, 2);
        assert_eq!(s.false_count, 1);
        assert_eq!(s.true_fraction, Some(2.0 / 3.0));
    }

    #[test]
    fn mixed_types_report_per_type_counts() {
        let segments = segs(&[Value::Int(1), Value::Str(Arc::from("x")), Value::Null]);
        let LensStats::Mixed(s) = stats_from_segments(&segments, None) else {
            panic!("expected mixed");
        };
        assert_eq!(s.count, 2);
        assert_eq!(s.missing, 1);
        assert_eq!(s.int_count, 1);
        assert_eq!(s.str_count, 1);
    }

    #[test]
    fn empty_segments_fall_back_to_declared_type() {
        let LensStats::Numeric(s) = stats_from_segments(&segs(&[Value::Null]), Some(Type::Float))
        else {
            panic!("expected numeric");
        };
        assert_eq!(s.count, 0);
        assert_eq!(s.missing, 1);
        assert_eq!(s.mean, None);

        let LensStats::Mixed(m) = stats_from_segments(&segs(&[]), None) else {
            panic!("expected mixed");
        };
        assert_eq!(m.count, 0);
    }

    #[test]
    fn display_is_pandas_shaped() {
        let stats = stats_from_segments(
            &segs(&[Value::Float(18.5), Value::Float(20.0)]),
            Some(Type::Float),
        );
        let info = LensInfo {
            name: "temp".into(),
            kind: LensKind::Base,
            dtype: Some(Type::Float),
            axes: Vec::new(),
            ttl_secs: None,
            as_of: None,
            layers: 2,
            stored_taus: 3,
            first_written_at: Some(1_000),
            last_written_at: Some(2_000),
            valid_from: Some(0),
            valid_to: Some(20),
            segments: 2,
            covered: 20,
            null_segments: 0,
            stats: Some(stats),
        };
        let text = info.to_string();
        assert!(text.contains("Lens 'temp' (base, dtype=float)"), "{text}");
        assert!(text.contains("segments:     2"), "{text}");
        assert!(text.contains("mean        19.25"), "{text}");
        assert!(text.contains("50%"), "{text}");
    }
}
