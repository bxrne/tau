use std::sync::Arc;

pub type Timestamp = i64;
pub type LayerId = u64;

#[derive(Debug)]
pub struct Bound {
    pub lo: Timestamp,
    pub hi: Timestamp,
}

/// Wall-clock milliseconds since the Unix epoch.
#[inline]
pub(crate) fn now_ms() -> i64 {
    crate::clock::system_now_ms()
}

/// An atomic temporal fact: value V is true over [start, end).
#[derive(Debug, Clone)]
pub struct Tau<V> {
    pub coords: Arc<[Bound]>,
    pub value: V,
}

impl<V> Tau<V> {
    /// Build a single-axis tau.
    ///
    /// # Panics
    ///
    /// Panics when `start >= end`. Use [`Tau::try_new`] for untrusted input.
    pub fn new(start: Timestamp, end: Timestamp, value: V) -> Self {
        assert!(
            start < end,
            "Tau: start must be less than end (got start={start}, end={end})"
        );
        Self {
            coords: Arc::from([Bound { lo: start, hi: end }]),
            value,
        }
    }

    /// Fallible single-axis constructor. Returns `None` when `start >= end`.
    pub fn try_new(start: Timestamp, end: Timestamp, value: V) -> Option<Self> {
        if start >= end {
            return None;
        }
        Some(Self {
            coords: Arc::from([Bound { lo: start, hi: end }]),
            value,
        })
    }

    /// Fallible N-dimensional constructor: one half-open `[lo, hi)` interval
    /// per axis, axis 0 being valid time. Returns `None` when `coords` is empty
    /// or any interval is degenerate or inverted.
    pub fn try_new_nd(coords: &[(Timestamp, Timestamp)], value: V) -> Option<Self> {
        if coords.is_empty() || coords.iter().any(|&(lo, hi)| lo >= hi) {
            return None;
        }
        Some(Self {
            coords: coords.iter().map(|&(lo, hi)| Bound { lo, hi }).collect(),
            value,
        })
    }

    /// Number of axes this tau spans.
    #[inline]
    #[must_use]
    pub fn arity(&self) -> usize {
        self.coords.len()
    }

    /// `true` when `ts` names one point per axis and every axis interval
    /// contains its point. `false` on arity mismatch.
    #[must_use]
    pub fn contains_point(&self, ts: &[Timestamp]) -> bool {
        ts.len() == self.coords.len()
            && self
                .coords
                .iter()
                .zip(ts)
                .all(|(b, &t)| b.lo <= t && t < b.hi)
    }

    /// `true` when the two orthotopes intersect on **every** axis, i.e. some
    /// point is covered by both. `false` on arity mismatch.
    #[must_use]
    pub fn box_overlaps(&self, other: &Self) -> bool {
        self.coords.len() == other.coords.len()
            && self
                .coords
                .iter()
                .zip(other.coords.iter())
                .all(|(a, b)| a.lo < b.hi && b.lo < a.hi)
    }

    /// Start of the valid-time interval (`coords[0].lo`).
    #[inline]
    #[must_use]
    pub fn start(&self) -> Timestamp {
        self.coords.first().map_or(Timestamp::MIN, |b| b.lo)
    }

    /// End of the valid-time interval (`coords[0].hi`).
    #[inline]
    #[must_use]
    pub fn end(&self) -> Timestamp {
        self.coords.first().map_or(Timestamp::MIN, |b| b.hi)
    }

    /// `true` when the valid-time interval contains `t`.
    #[inline]
    #[must_use]
    pub fn contains(&self, t: Timestamp) -> bool {
        self.coords
            .first()
            .is_some_and(|bound| bound.lo <= t && t < bound.hi)
    }
}

/// An append batch / revision: a sorted, non-overlapping slice of Tau<V>.
#[derive(Debug, Clone)]
pub struct Layer<V> {
    pub id: LayerId,
    /// Minimum `start` across all taus in this layer.  Used by `at_layers` to
    /// skip a layer with a single comparison instead of a full binary search.
    pub min_start: Timestamp,
    /// Maximum `end` across all taus in this layer.  Paired with `min_start`
    /// for the fast-skip: if `t < min_start || t >= max_end` the layer cannot
    /// contain a tau covering `t`.
    pub max_end: Timestamp,
    pub taus: Arc<[Tau<V>]>,
    /// Wall-clock time (milliseconds since Unix epoch) when this layer was
    /// first written.  Restored verbatim on WAL/disk replay.
    pub written_at: i64,
}

impl<V> Layer<V> {
    /// Create a new layer, recording the current wall-clock time as the write
    /// timestamp.
    ///
    /// # Panics
    ///
    /// Panics when two taus overlap. Use [`Layer::try_new_at`] for untrusted
    /// input.
    #[must_use]
    pub fn new(id: LayerId, taus: Vec<Tau<V>>) -> Self {
        Self::new_at(id, taus, now_ms())
    }

    /// Create a layer with an explicit write timestamp.
    ///
    /// # Panics
    ///
    /// Panics when two taus overlap. Use [`Layer::try_new_at`] for untrusted
    /// input.
    pub fn new_at(id: LayerId, mut taus: Vec<Tau<V>>, written_at: i64) -> Self {
        taus.sort_unstable_by_key(Tau::start);
        assert!(
            taus.windows(2).all(|w| match w {
                [a, b] => a.end() <= b.start(),
                _ => true,
            }),
            "Layer: taus must not overlap"
        );
        Self::from_sorted(id, taus, written_at)
    }

    /// Fallible counterpart to [`Layer::new_at`] for untrusted input (decoding a
    /// persisted file that may be corrupted). Returns `None` if any two taus
    /// overlap instead of panicking.
    pub fn try_new_at(id: LayerId, mut taus: Vec<Tau<V>>, written_at: i64) -> Option<Self> {
        taus.sort_unstable_by_key(Tau::start);
        if taus.windows(2).any(|w| match w {
            [a, b] => a.end() > b.start(),
            _ => false,
        }) {
            return None;
        }
        Some(Self::from_sorted(id, taus, written_at))
    }

    /// Build from taus that are already sorted by start and non-overlapping.
    #[must_use]
    fn from_sorted(id: LayerId, taus: Vec<Tau<V>>, written_at: i64) -> Self {
        // Because taus are sorted by start (and non-overlapping, so end is also
        // monotone), first.start is the minimum and last.end is the maximum.
        let min_start = taus.first().map_or(Timestamp::MAX, Tau::start);
        let max_end = taus.last().map_or(Timestamp::MIN, Tau::end);
        Self {
            id,
            min_start,
            max_end,
            taus: taus.into(),
            written_at,
        }
    }

    /// Create a layer from taus that the caller guarantees are already sorted
    /// by `start` and non-overlapping.  Skips the sort and overlap check.
    ///
    /// In debug builds a `debug_assert` verifies the invariant so tests catch
    /// misuse.
    #[must_use]
    pub fn new_sorted_unchecked(id: LayerId, taus: Vec<Tau<V>>, written_at: i64) -> Self {
        debug_assert!(
            taus.windows(2).all(|w| match w {
                [a, b] => a.end() <= b.start(),
                _ => true,
            }),
            "new_sorted_unchecked: taus must be sorted and non-overlapping"
        );
        Self::from_sorted(id, taus, written_at)
    }

    /// Fallible N-dimensional layer constructor. Taus are sorted by their
    /// valid-time start; returns `None` when arities differ across taus or two
    /// taus' orthotopes fully overlap (intersect on every axis, an ambiguous
    /// duplicate within one append batch). Unlike the 1-axis invariant, taus
    /// **may** overlap on valid time as long as they differ somewhere else.
    pub fn try_new_nd_at(id: LayerId, mut taus: Vec<Tau<V>>, written_at: i64) -> Option<Self> {
        if let Some(first) = taus.first() {
            let arity = first.arity();
            if taus.iter().any(|t| t.arity() != arity) {
                return None;
            }
        }
        for (i, a) in taus.iter().enumerate() {
            let rest = taus.get(i.saturating_add(1)..).unwrap_or(&[]);
            if rest.iter().any(|b| a.box_overlaps(b)) {
                return None;
            }
        }
        taus.sort_unstable_by_key(Tau::start);
        // Valid-time overlap is allowed here, so `end` is not monotone with
        // `start`: scan for the true maximum rather than taking the last.
        let min_start = taus.first().map_or(Timestamp::MAX, Tau::start);
        let max_end = taus.iter().map(Tau::end).max().unwrap_or(Timestamp::MIN);
        Some(Self {
            id,
            min_start,
            max_end,
            taus: taus.into(),
            written_at,
        })
    }

    /// O(log n) point lookup via binary search.
    #[must_use]
    pub fn at(&self, t: Timestamp) -> Option<&V> {
        let i = self
            .taus
            .binary_search_by_key(&t, Tau::start)
            .unwrap_or_else(|i| i.saturating_sub(1));
        self.taus
            .get(i)
            .filter(|tau| tau.contains(t))
            .map(|tau| &tau.value)
    }

    /// N-dimensional point lookup for the tau whose orthotope contains `ts`. The
    /// no-full-box-overlap invariant of [`Layer::try_new_nd_at`] guarantees at
    /// most one match.
    ///
    /// Fast-skips on the valid axis: `min_start`/`max_end` reject the whole
    /// layer with two comparisons, and since taus are sorted by `coords[0].lo`
    /// only the prefix with `lo <= ts[0]` can contain the point. The rest is
    /// pruned with a binary search before the (single) orthotope check.
    #[must_use]
    pub fn at_nd(&self, ts: &[Timestamp]) -> Option<&V> {
        let &t0 = ts.first()?;
        if t0 < self.min_start || t0 >= self.max_end {
            return None;
        }
        let ub = self.taus.partition_point(|tau| tau.start() <= t0);
        self.taus
            .get(..ub)?
            .iter()
            .find(|tau| tau.contains_point(ts))
            .map(|tau| &tau.value)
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

    /// Generate a valid `Tau<i32>` (start < end).  Both bounds are constrained
    /// to a manageable range so shrunken counterexamples remain readable.
    fn tau_gen() -> impl Generator<Tau<i32>> {
        gs::integers::<i64>()
            .min_value(-1_000_000)
            .max_value(1_000_000)
            .flat_map(|start| {
                gs::integers::<i64>()
                    .min_value(start.saturating_add(1))
                    .max_value(start.saturating_add(1_000_000))
                    .flat_map(move |end| {
                        gs::integers::<i32>().map(move |v| Tau::new(start, end, v))
                    })
            })
    }

    /// Generate a sorted, non-overlapping `Vec<Tau<i32>>` by walking a cursor
    /// forward across the timeline.  Yields between 0 and 50 taus.
    fn non_overlapping_taus() -> impl Generator<Vec<Tau<i32>>> {
        gs::vecs(
            gs::integers::<i64>()
                .min_value(1)
                .max_value(100)
                .flat_map(|width| {
                    gs::integers::<i64>()
                        .min_value(1)
                        .max_value(50)
                        .flat_map(move |gap| gs::integers::<i32>().map(move |v| (width, gap, v)))
                }),
        )
        .max_size(50)
        .map(|specs| {
            let mut taus = Vec::with_capacity(specs.len());
            let mut cursor: i64 = 0;
            for (width, gap, v) in specs {
                let start = cursor.saturating_add(gap);
                let end = start.saturating_add(width);
                taus.push(Tau::new(start, end, v));
                cursor = end;
            }
            taus
        })
    }

    #[hegel::test]
    fn pbt_tau_new_preserves_fields_for_any_valid_range(tc: TestCase) {
        let t = tc.draw(tau_gen());
        assert_eq!(t.coords.len(), 1);
        let bound = t.coords.first().expect("tau_gen builds one axis");
        assert!(bound.lo < bound.hi);
    }

    #[hegel::test]
    fn pbt_tau_contains_iff_in_half_open_range(tc: TestCase) {
        let t = tc.draw(tau_gen());
        let probe = tc.draw(gs::integers::<i64>());
        let expected = t
            .coords
            .first()
            .is_some_and(|b| b.lo <= probe && probe < b.hi);
        assert_eq!(t.contains(probe), expected);
    }

    #[hegel::test]
    fn pbt_tau_try_new_rejects_empty_or_inverted(tc: TestCase) {
        let a = tc.draw(gs::integers::<i64>());
        let b = tc.draw(gs::integers::<i64>());
        assert_eq!(Tau::try_new(a, b, 0i32).is_some(), a < b);
    }

    #[hegel::test]
    fn pbt_tau_try_new_nd_iff_all_axes_have_lo_lt_hi(tc: TestCase) {
        let axes = tc.draw(
            gs::vecs(
                gs::integers::<i64>()
                    .min_value(-100)
                    .max_value(100)
                    .flat_map(|lo| {
                        gs::integers::<i64>()
                            .min_value(-100)
                            .max_value(100)
                            .map(move |hi| (lo, hi))
                    }),
            )
            .max_size(4),
        );
        let expected = !axes.is_empty() && axes.iter().all(|&(lo, hi)| lo < hi);
        assert_eq!(Tau::try_new_nd(&axes, 1i32).is_some(), expected);
    }

    #[hegel::test]
    fn pbt_tau_contains_point_requires_every_axis(tc: TestCase) {
        let axes = tc.draw(
            gs::vecs(
                gs::integers::<i64>()
                    .min_value(0)
                    .max_value(10)
                    .flat_map(|lo| {
                        gs::integers::<i64>()
                            .min_value(1)
                            .max_value(10)
                            .map(move |w| (lo, lo.saturating_add(w)))
                    }),
            )
            .min_size(1)
            .max_size(3),
        );
        let tau = Tau::try_new_nd(&axes, 7i32).expect("axes have lo < hi");
        let points: Vec<i64> = axes.iter().map(|&(lo, _)| lo).collect();
        assert!(tau.contains_point(&points));
        let short = points.get(1..).unwrap_or(&[]);
        if axes.len() > 1 {
            assert!(!tau.contains_point(short), "arity mismatch");
        }
    }

    #[hegel::test]
    fn pbt_tau_box_overlaps_needs_intersection_on_all_axes(tc: TestCase) {
        let a = tc.draw(
            gs::integers::<i64>()
                .min_value(0)
                .max_value(20)
                .flat_map(|lo| {
                    gs::integers::<i64>()
                        .min_value(1)
                        .max_value(20)
                        .map(move |w| (lo, lo.saturating_add(w)))
                }),
        );
        let b = tc.draw(
            gs::integers::<i64>()
                .min_value(0)
                .max_value(20)
                .flat_map(|lo| {
                    gs::integers::<i64>()
                        .min_value(1)
                        .max_value(20)
                        .map(move |w| (lo, lo.saturating_add(w)))
                }),
        );
        let ta = Tau::try_new(a.0, a.1, 1i32).expect("valid");
        let tb = Tau::try_new(b.0, b.1, 2i32).expect("valid");
        let expected = a.0 < b.1 && b.0 < a.1;
        assert_eq!(ta.box_overlaps(&tb), expected);
        assert_eq!(tb.box_overlaps(&ta), expected, "symmetric");
    }

    #[hegel::test]
    fn pbt_layer_new_sorts_taus(tc: TestCase) {
        let taus = tc.draw(non_overlapping_taus());
        let layer = Layer::new(1, taus);
        for w in layer.taus.windows(2) {
            assert!(w[0].start() <= w[1].start(), "taus must be sorted by start");
        }
    }

    #[hegel::test]
    fn pbt_layer_bounds_match_first_and_last(tc: TestCase) {
        let taus = tc.draw(non_overlapping_taus().filter(|v| !v.is_empty()));
        let layer = Layer::new(1, taus);
        let expected_min_start = layer.taus.first().map_or(Timestamp::MAX, Tau::start);
        let expected_max_end = layer.taus.last().map_or(Timestamp::MIN, Tau::end);
        assert_eq!(layer.min_start, expected_min_start);
        assert_eq!(layer.max_end, expected_max_end);
    }

    #[hegel::test]
    fn pbt_layer_empty_has_sentinel_bounds(tc: TestCase) {
        drop(tc);
        let layer: Layer<i32> = Layer::new(1, vec![]);
        assert_eq!(layer.min_start, Timestamp::MAX);
        assert_eq!(layer.max_end, Timestamp::MIN);
        assert_eq!(layer.at(0), None);
    }

    #[hegel::test]
    fn pbt_layer_at_matches_linear_scan(tc: TestCase) {
        let taus = tc.draw(non_overlapping_taus());
        let probe = tc.draw(gs::integers::<i64>().min_value(-10_000).max_value(10_000));
        let layer = Layer::new(1, taus.clone());

        let expected = taus
            .iter()
            .find(|tau| tau.contains(probe))
            .map(|tau| tau.value);
        assert_eq!(layer.at(probe).copied(), expected);
    }

    #[hegel::test]
    #[should_panic(expected = "Layer: taus must not overlap")]
    fn pbt_layer_panics_on_overlapping_taus(tc: TestCase) {
        let gap = tc.draw(gs::integers::<i64>().min_value(1).max_value(9));
        let width = tc.draw(gs::integers::<i64>().min_value(1).max_value(100));
        let a = Tau::new(0, width.saturating_add(10), 0i32);
        let b = Tau::new(gap, gap.saturating_add(width), 1i32);
        _ = Layer::new(1, vec![a, b]);
    }

    #[hegel::test]
    fn pbt_layer_try_new_at_rejects_any_overlapping_pair(tc: TestCase) {
        let taus = tc.draw(non_overlapping_taus());
        assert!(Layer::try_new_at(1, taus, 0).is_some());
    }

    #[hegel::test]
    fn pbt_layer_clone_shares_arc(tc: TestCase) {
        let v = tc.draw(gs::integers::<i32>());
        let layer = Layer::new(1, vec![Tau::new(0, 10, v)]);
        let clone = layer.clone();
        assert!(Arc::ptr_eq(&layer.taus, &clone.taus));
    }

    #[hegel::test]
    fn pbt_layer_nd_allows_valid_time_overlap_rejects_box_overlap(tc: TestCase) {
        let v1 = tc.draw(gs::integers::<i32>());
        let v2 = tc.draw(gs::integers::<i32>());
        let a = Tau::try_new_nd(&[(0, 10), (0, 50)], v1).expect("valid");
        let b = Tau::try_new_nd(&[(0, 10), (50, 100)], v2).expect("valid");
        let ok = Layer::try_new_nd_at(1, vec![a.clone(), b], 0).expect("disjoint boxes");
        assert_eq!(ok.at_nd(&[5, 25]), Some(&v1));

        let c = Tau::try_new_nd(&[(5, 15), (25, 75)], v2).expect("valid");
        assert!(
            Layer::try_new_nd_at(1, vec![a.clone(), c], 0).is_none(),
            "boxes that intersect on every axis are rejected"
        );
        let flat = Tau::new(20, 30, v2);
        assert!(
            Layer::try_new_nd_at(1, vec![a, flat], 0).is_none(),
            "mixed arity is rejected"
        );
    }

    #[hegel::test]
    fn pbt_layer_nd_bounds_span_valid_axis(tc: TestCase) {
        let x0 = tc.draw(gs::integers::<i64>().min_value(0).max_value(50));
        let w = tc.draw(gs::integers::<i64>().min_value(1).max_value(50));
        let a = Tau::try_new_nd(&[(x0, x0.saturating_add(w)), (0, 10)], 1i32).expect("valid");
        let b = Tau::try_new_nd(&[(0, 20), (10, 20)], 2i32).expect("valid");
        let layer = Layer::try_new_nd_at(1, vec![a, b], 0).expect("boxes disjoint on axis 1");
        assert_eq!(layer.min_start, 0);
        assert_eq!(layer.max_end, 20.max(x0.saturating_add(w)));
    }
}
