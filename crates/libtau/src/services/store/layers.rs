use crate::model::{Layer, Tau, Timestamp};
use std::collections::{BinaryHeap, HashSet};

/// A sweep-line event: `(time, is_end, layer_idx, tau_idx)`.
type Event = (Timestamp, bool, usize, usize);

/// Build sweep-line events from `layers`: one start and one end event per tau.
///
/// Sorting by `(time, is_end)` ensures starts fire before ends at the same `t`.
fn build_sweep_events<V>(layers: &[Layer<V>]) -> Vec<Event> {
    let total: usize = layers.iter().map(|l| l.taus.len()).sum();
    let mut events: Vec<Event> = Vec::with_capacity(total.saturating_mul(2));
    for (layer_idx, layer) in layers.iter().enumerate() {
        for (tau_idx, tau) in layer.taus.iter().enumerate() {
            events.push((tau.start(), false, layer_idx, tau_idx));
            events.push((tau.end(), true, layer_idx, tau_idx));
        }
    }
    events.sort_unstable_by_key(|e| (e.0, e.1));
    events
}

/// Borrow the tau named by an event index, if it still exists.
fn tau_at<V>(layers: &[Layer<V>], (layer_idx, tau_idx): (usize, usize)) -> Option<&Tau<V>> {
    layers.get(layer_idx)?.taus.get(tau_idx)
}

/// Pop lazily-closed entries off the top of `active`.
fn drain_stale(active: &mut BinaryHeap<(usize, usize)>, closed: &mut HashSet<(usize, usize)>) {
    while let Some(&top) = active.peek() {
        if closed.remove(&top) {
            active.pop();
        } else {
            break;
        }
    }
}

/// Emit a merged segment `[cursor, t)` if there is an active tau at that interval.
fn maybe_emit_segment<V>(
    cursor: Option<Timestamp>,
    t: Timestamp,
    active: &mut BinaryHeap<(usize, usize)>,
    closed: &mut HashSet<(usize, usize)>,
    merged: &mut Vec<Tau<V>>,
    layers: &[Layer<V>],
) where
    V: Clone + PartialEq,
{
    if let Some(c) = cursor
        && c < t
    {
        drain_stale(active, closed);
        if let Some(&top) = active.peek()
            && let Some(tau) = tau_at(layers, top)
        {
            let v = tau.value.clone();
            match merged.last_mut() {
                Some(last) if last.end() == c && last.value == v => {
                    // The segment was built in this sweep, so its interval is
                    // uniquely owned. Move the end forward instead of allocating
                    // another one-element `Arc`.
                    if let Some(bound) = std::sync::Arc::get_mut(&mut last.coords)
                        .and_then(|coords| coords.first_mut())
                    {
                        bound.hi = t;
                    } else {
                        *last = Tau::new(last.start(), t, v);
                    }
                }
                _ => merged.push(Tau::new(c, t, v)),
            }
        }
    }
}

/// Apply all events that share timestamp `t`, advancing `i`.
fn apply_events_at(
    events: &[Event],
    i: &mut usize,
    t: Timestamp,
    active: &mut BinaryHeap<(usize, usize)>,
    closed: &mut HashSet<(usize, usize)>,
) {
    while let Some(&(time, is_end, layer_idx, tau_idx)) = events.get(*i) {
        if time != t {
            break;
        }
        if is_end {
            closed.insert((layer_idx, tau_idx));
        } else {
            active.push((layer_idx, tau_idx));
        }
        *i = i.saturating_add(1);
    }
}

/// Sweep events in order, producing a merged tau sequence.
fn run_sweep<V>(events: &[Event], layers: &[Layer<V>]) -> Vec<Tau<V>>
where
    V: Clone + PartialEq,
{
    let mut active: BinaryHeap<(usize, usize)> = BinaryHeap::new();
    let mut closed: HashSet<(usize, usize)> = HashSet::default();
    let mut merged: Vec<Tau<V>> = Vec::new();
    let mut cursor: Option<Timestamp> = None;
    let mut i = 0;
    while let Some(&(t, ..)) = events.get(i) {
        maybe_emit_segment(cursor, t, &mut active, &mut closed, &mut merged, layers);
        cursor = Some(t);
        apply_events_at(events, &mut i, t, &mut active, &mut closed);
    }
    merged
}

/// Per-axis half-open `[lo, hi)` coordinates of an orthotope, used by the
/// N-dimensional compaction below.
type Coords = Vec<(Timestamp, Timestamp)>;

/// Subtract orthotope `b` from `a` (equal arity), returning the parts of `a`
/// **not** covered by `b` as point-disjoint orthotopes. Returns `[a]` when they
/// do not intersect, `[]` when `b` fully covers `a`. The standard slab
/// decomposition: for each axis, peel off the portion of the (progressively
/// clamped) remainder that lies below or above `b` on that axis, then clamp the
/// remainder to the overlap for subsequent axes.
fn subtract_box(a: &[(Timestamp, Timestamp)], b: &[(Timestamp, Timestamp)]) -> Vec<Coords> {
    if a.iter()
        .zip(b)
        .any(|(&(alo, ahi), &(blo, bhi))| alo >= bhi || blo >= ahi)
    {
        return vec![a.to_vec()];
    }
    let mut result = Vec::new();
    let mut remaining = a.to_vec();
    for axis in 0..a.len() {
        let Some(&(alo, ahi)) = remaining.get(axis) else {
            continue;
        };
        let Some(&(blo, bhi)) = b.get(axis) else {
            continue;
        };
        if alo < blo {
            let mut slab = remaining.clone();
            if let Some(slot) = slab.get_mut(axis) {
                *slot = (alo, blo);
            }
            result.push(slab);
        }
        if bhi < ahi {
            let mut slab = remaining.clone();
            if let Some(slot) = slab.get_mut(axis) {
                *slot = (bhi, ahi);
            }
            result.push(slab);
        }
        if let Some(slot) = remaining.get_mut(axis) {
            *slot = (alo.max(blo), ahi.min(bhi));
        }
    }
    result
}

/// The single axis on which `a` and `b` are mergeable: equal on every other
/// axis and exactly adjacent (touching, no gap or overlap) on this one. `None`
/// when they differ on more than one axis or are not adjacent.
fn mergeable_axis(a: &[(Timestamp, Timestamp)], b: &[(Timestamp, Timestamp)]) -> Option<usize> {
    let mut diff = None;
    for (k, (&(alo, ahi), &(blo, bhi))) in a.iter().zip(b).enumerate() {
        if (alo, ahi) == (blo, bhi) {
            continue;
        }
        if diff.is_some() {
            return None;
        }
        if ahi == blo || bhi == alo {
            diff = Some(k);
        } else {
            return None;
        }
    }
    diff
}

/// Find the first pair of cells that can merge: same value, coplanar, adjacent.
fn find_merge<V: PartialEq>(cells: &[(Coords, V)]) -> Option<(usize, usize, usize)> {
    for (i, (a_coords, a_value)) in cells.iter().enumerate() {
        for (j, (b_coords, b_value)) in cells.iter().enumerate().skip(i.saturating_add(1)) {
            if a_value != b_value {
                continue;
            }
            if let Some(axis) = mergeable_axis(a_coords, b_coords) {
                return Some((i, j, axis));
            }
        }
    }
    None
}

/// Merge coplanar, adjacent, equal-value cells to a fixpoint. Inputs are
/// point-disjoint; each merge replaces two cells with their bounding box (which
/// equals their union), preserving disjointness.
fn merge_cells<V: PartialEq>(cells: &mut Vec<(Coords, V)>) {
    while let Some((i, j, axis)) = find_merge(cells) {
        let (Some(alo), Some(ahi), Some(blo), Some(bhi)) = (
            cells.get(i).and_then(|c| c.0.get(axis)).map(|&(lo, _)| lo),
            cells.get(i).and_then(|c| c.0.get(axis)).map(|&(_, hi)| hi),
            cells.get(j).and_then(|c| c.0.get(axis)).map(|&(lo, _)| lo),
            cells.get(j).and_then(|c| c.0.get(axis)).map(|&(_, hi)| hi),
        ) else {
            break;
        };
        if let Some(slot) = cells.get_mut(i).and_then(|c| c.0.get_mut(axis)) {
            *slot = (alo.min(blo), ahi.max(bhi));
        }
        cells.remove(j);
    }
}

/// Compact one transaction-time generation of a multi-axis lens: resolve
/// newest-wins across the group's layers by subtracting every strictly-newer
/// orthotope from each tau's box, then merge the resulting fragments. The output
/// covers exactly the same N-space region as the input with the same value at
/// every point (lossless), as point-disjoint orthotopes.
fn compact_generation_nd<V: Clone + PartialEq>(group: &[Layer<V>]) -> Vec<Tau<V>> {
    // Append order = age; taus within one layer are already point-disjoint, so
    // only strictly-newer taus (later in this flat order) can occlude.
    let all: Vec<(Coords, V)> = group
        .iter()
        .flat_map(|l| l.taus.iter())
        .map(|t| {
            (
                t.coords.iter().map(|b| (b.lo, b.hi)).collect::<Coords>(),
                t.value.clone(),
            )
        })
        .collect();

    let mut cells: Vec<(Coords, V)> = Vec::new();
    for (i, (coords, value)) in all.iter().enumerate() {
        let mut frags = vec![coords.clone()];
        let newer = all.get(i.saturating_add(1)..).unwrap_or(&[]);
        for (occluder, _) in newer {
            if frags.is_empty() {
                break;
            }
            frags = frags
                .iter()
                .flat_map(|f| subtract_box(f, occluder))
                .collect();
        }
        for frag in frags {
            cells.push((frag, value.clone()));
        }
    }

    merge_cells(&mut cells);
    cells
        .into_iter()
        .filter_map(|(c, v)| Tau::try_new_nd(&c, v))
        .collect()
}

/// Compact `layers` **within each transaction-time generation**, preserving the
/// same query results, including `AT AS OF` and `HISTORY`, exactly.
///
/// A *generation* is a maximal run of layers that share a `written_at`
/// transaction timestamp. Within a generation the sweep-line collapses the
/// layers to one canonical layer (every unique tau boundary is a potential
/// split point; the effective value at each sub-interval comes from the
/// most-recently appended layer of that generation; adjacent equal values are
/// merged). Generations are **never** merged with one another: distinct
/// `written_at` stamps must survive so a lookup `AS OF` a past transaction time
/// still sees the belief that was current then. This is the lossless-compaction
/// invariant: the previous behaviour collapsed every layer into one stamped
/// `max(written_at)` and silently destroyed the transaction-time axis.
///
/// Layers are stored in append order and `written_at` is monotonic
/// non-decreasing with append order, so equal-`written_at` layers form
/// contiguous runs and can be grouped in a single linear pass.
///
/// Implementation: per generation, a sweep-line over `(time, start/end,
/// layer_idx)` events, O(E log E) where E = 2 times the total tau count.
pub fn compact_layers<V>(layers: &mut Vec<Layer<V>>)
where
    V: Clone + PartialEq,
{
    if layers.len() <= 1 {
        return;
    }
    let total_taus: usize = layers.iter().map(|l| l.taus.len()).sum();
    if total_taus == 0 {
        layers.clear();
        return;
    }
    // A lens has a single arity (enforced at append), so the first tau decides
    // the path: axis-0 sweep-line for 1-D, orthotope subtraction for N-D.
    let arity = layers
        .iter()
        .flat_map(|l| l.taus.iter())
        .next()
        .map_or(1, Tau::arity);
    let mut result: Vec<Layer<V>> = Vec::new();
    let mut i = 0;
    while let Some(layer) = layers.get(i) {
        let generation = layer.written_at;
        let mut j = i.saturating_add(1);
        while layers.get(j).is_some_and(|l| l.written_at == generation) {
            j = j.saturating_add(1);
        }
        let group = layers.get(i..j).unwrap_or(&[]);
        let max_id = group.iter().map(|l| l.id).max().unwrap_or(0);
        if arity <= 1 {
            let events = build_sweep_events(group);
            let merged = run_sweep(&events, group);
            if !merged.is_empty() {
                result.push(Layer::new_at(max_id, merged, generation));
            }
        } else {
            let merged = compact_generation_nd(group);
            // The output is point-disjoint by construction; if a future edge
            // case ever violated that, keep the generation's layers uncompacted
            // rather than panicking. The result is still lossless, just not
            // compacted.
            match Layer::try_new_nd_at(max_id, merged, generation) {
                Some(layer) if !layer.taus.is_empty() => result.push(layer),
                Some(_) => {}
                None => result.extend(group.iter().cloned()),
            }
        }
        i = j;
    }
    *layers = result;
}

/// Index range of taus that overlap `[range_start, range_end)`.
///
/// Taus are sorted by start. `end` is not monotone, so the upper bound is
/// "start still inside the query" and a tau that starts earlier but ends
/// inside the window is included by the lower bound on `end`.
fn overlapping_span<V>(
    taus: &[Tau<V>],
    range_start: Timestamp,
    range_end: Timestamp,
) -> (usize, usize) {
    let lo = taus.partition_point(|t| t.end() <= range_start);
    let hi = taus.partition_point(|t| t.start() < range_end);
    (lo, hi)
}

/// Build sweep-line events restricted to the half-open interval `[range_start, range_end)`.
///
/// Each tau is clamped to the query range so the sweep produces output
/// segments that stay within `[range_start, range_end)`.  Taus that do not
/// overlap the range at all are skipped.
fn build_sweep_events_in_range<V>(
    layers: &[Layer<V>],
    range_start: Timestamp,
    range_end: Timestamp,
) -> Vec<Event> {
    let mut event_count = 0usize;
    for layer in layers {
        if layer.max_end <= range_start || layer.min_start >= range_end {
            continue;
        }
        let (lo, hi) = overlapping_span(&layer.taus, range_start, range_end);
        event_count = event_count.saturating_add(hi.saturating_sub(lo));
    }
    let mut events = Vec::with_capacity(event_count.saturating_mul(2));
    for (layer_idx, layer) in layers.iter().enumerate() {
        if layer.max_end <= range_start || layer.min_start >= range_end {
            continue;
        }
        let taus = &layer.taus;
        let (lo, hi) = overlapping_span(taus, range_start, range_end);
        for tau_idx in lo..hi {
            let Some(tau) = taus.get(tau_idx) else {
                continue;
            };
            let eff_start = tau.start().max(range_start);
            let eff_end = tau.end().min(range_end);
            if eff_start < eff_end {
                events.push((eff_start, false, layer_idx, tau_idx));
                events.push((eff_end, true, layer_idx, tau_idx));
            }
        }
    }
    events.sort_unstable_by_key(|e| (e.0, e.1));
    events
}

/// Single-pass range query using the sweep-line algorithm restricted to
/// `[start, end)`.
///
/// Returns merged `Tau` segments with newest-wins semantics applied across all
/// `layers`.  This is O(E log E) where E is the number of tau boundaries
/// within the range, which is significantly better than calling `at()` at every
/// boundary (O(M × N × log n) with M boundaries and N layers).
///
/// The returned `Tau`s use the clamped boundaries: they are always contained
/// within `[start, end)`.
#[must_use]
pub fn sweep_range<V>(layers: &[Layer<V>], start: Timestamp, end: Timestamp) -> Vec<Tau<V>>
where
    V: Clone + PartialEq,
{
    if layers.is_empty() || start >= end {
        return Vec::new();
    }
    let events = build_sweep_events_in_range(layers, start, end);
    if events.is_empty() {
        return Vec::new();
    }
    run_sweep(&events, layers)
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

    fn nd(coords: &[(i64, i64)], v: i32) -> Tau<i32> {
        Tau::try_new_nd(coords, v).expect("valid nd tau")
    }

    /// Newest-wins point lookup over a raw layer stack, restricted to layers
    /// written at or before `as_of`: the ground truth the compacted stack must
    /// reproduce for every point and every as-of.
    fn brute_at_as_of(layers: &[Layer<i32>], pt: &[i64], as_of: i64) -> Option<i32> {
        layers
            .iter()
            .rev()
            .filter(|l| l.written_at <= as_of)
            .find_map(|l| l.at_nd(pt))
            .copied()
    }

    fn box_gen() -> impl Generator<Coords> {
        gs::vecs(
            gs::integers::<i64>()
                .min_value(-10)
                .max_value(10)
                .flat_map(|lo| {
                    gs::integers::<i64>()
                        .min_value(1)
                        .max_value(10)
                        .map(move |w| (lo, lo.saturating_add(w)))
                }),
        )
        .min_size(1)
        .max_size(3)
    }

    fn contains(boxes: &[Coords], point: &[i64]) -> bool {
        boxes.iter().any(|b| {
            b.iter().zip(point).all(|(&(lo, hi), &p)| lo <= p && p < hi) && b.len() == point.len()
        })
    }

    #[hegel::test]
    fn pbt_subtract_box_forms_disjoint_partition_of_set_difference(tc: TestCase) {
        let arity = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
        let a: Coords = tc
            .draw(box_gen())
            .iter()
            .cycle()
            .take(arity)
            .copied()
            .collect();
        let b: Coords = tc
            .draw(box_gen())
            .iter()
            .cycle()
            .take(arity)
            .copied()
            .collect();
        let point: Vec<i64> = (0..arity)
            .map(|_| tc.draw(gs::integers::<i64>().min_value(-12).max_value(12)))
            .collect();
        let frags = subtract_box(&a, &b);
        let in_a = contains(std::slice::from_ref(&a), &point);
        let in_b = contains(std::slice::from_ref(&b), &point);
        let covered = contains(&frags, &point);
        assert_eq!(covered, in_a && !in_b, "point {point:?}");
        for i in 0..frags.len() {
            for j in i.saturating_add(1)..frags.len() {
                let (Some(fi), Some(fj)) = (frags.get(i), frags.get(j)) else {
                    continue;
                };
                let overlaps = fi
                    .iter()
                    .zip(fj)
                    .all(|(&(alo, ahi), &(blo, bhi))| alo < bhi && blo < ahi);
                assert!(!overlaps, "fragments overlap");
            }
        }
    }

    #[hegel::test]
    fn pbt_merge_cells_joins_only_coplanar_adjacent_equal(tc: TestCase) {
        let v = tc.draw(gs::integers::<i32>());
        let split = tc.draw(gs::integers::<i64>().min_value(1).max_value(9));
        let mut cells = vec![
            (vec![(0, split), (0, 10)], v),
            (vec![(split, 10), (0, 10)], v),
        ];
        merge_cells(&mut cells);
        assert_eq!(cells.len(), 1, "adjacent coplanar equal cells merge");
        assert_eq!(cells.first().map(|c| &c.0), Some(&vec![(0, 10), (0, 10)]));
    }

    #[hegel::test]
    fn pbt_merge_cells_keeps_gapped_or_unequal(tc: TestCase) {
        let v = tc.draw(gs::integers::<i32>());
        let other = tc.draw(gs::integers::<i32>().filter(move |x| *x != v));
        let gap = tc.draw(gs::integers::<i64>().min_value(1).max_value(5));
        let mut gapped = vec![
            (vec![(0, 5), (0, 10)], v),
            (vec![(5_i64.saturating_add(gap), 10), (0, 10)], v),
        ];
        merge_cells(&mut gapped);
        assert_eq!(gapped.len(), 2, "a gap prevents merging");

        let mut diff_val = vec![(vec![(0, 5), (0, 10)], v), (vec![(5, 10), (0, 10)], other)];
        merge_cells(&mut diff_val);
        assert_eq!(diff_val.len(), 2, "different values do not merge");
    }

    /// Generator: a stack of 2-axis layers spread across a few transaction-time
    /// generations, each layer a handful of small boxes.
    fn nd_stack_gen() -> impl Generator<Vec<Layer<i32>>> {
        gs::vecs(
            gs::vecs(
                gs::integers::<i64>()
                    .min_value(0)
                    .max_value(8)
                    .flat_map(|x0| {
                        gs::integers::<i64>()
                            .min_value(1)
                            .max_value(6)
                            .flat_map(move |w| {
                                gs::integers::<i64>().min_value(0).max_value(8).flat_map(
                                    move |y0| {
                                        gs::integers::<i64>().min_value(1).max_value(6).flat_map(
                                            move |h| {
                                                gs::integers::<i32>()
                                                    .min_value(0)
                                                    .max_value(3)
                                                    .map(move |v| (x0, x0 + w, y0, y0 + h, v))
                                            },
                                        )
                                    },
                                )
                            })
                    }),
            )
            .min_size(1)
            .max_size(4),
        )
        .min_size(1)
        .max_size(6)
        .map(|batches| {
            // Assign generations: 2 consecutive layers share a written_at.
            let mut layers = Vec::new();
            for (i, boxes) in batches.into_iter().enumerate() {
                // Boxes within one layer must be point-disjoint; drop any that
                // clash with an earlier box in the same batch.
                let mut taus: Vec<Tau<i32>> = Vec::new();
                for (x0, x1, y0, y1, v) in boxes {
                    let cand = nd(&[(x0, x1), (y0, y1)], v);
                    if !taus.iter().any(|t| t.box_overlaps(&cand)) {
                        taus.push(cand);
                    }
                }
                if let Some(layer) = Layer::try_new_nd_at(
                    u64::try_from(i).unwrap_or(0).saturating_add(1),
                    taus,
                    i64::try_from(i).unwrap_or(0) / 2 + 1,
                ) {
                    layers.push(layer);
                }
            }
            layers
        })
    }

    #[hegel::test]
    fn pbt_nd_compaction_is_lossless(tc: TestCase) {
        let layers = tc.draw(nd_stack_gen().filter(|v| !v.is_empty()));
        let mut compacted = layers.clone();
        compact_layers(&mut compacted);

        // Compaction preserves the transaction-time generation set.
        let gens = |ls: &[Layer<i32>]| {
            let mut g: Vec<i64> = ls.iter().map(|l| l.written_at).collect();
            g.sort_unstable();
            g.dedup();
            g
        };
        assert_eq!(gens(&layers), gens(&compacted), "generations must survive");

        // AT / AS OF are identical at every point and as-of boundary.
        for x in -1..11 {
            for y in -1..11 {
                for as_of in [0i64, 1, 2, 3, i64::MAX] {
                    assert_eq!(
                        brute_at_as_of(&layers, &[x, y], as_of),
                        brute_at_as_of(&compacted, &[x, y], as_of),
                        "diverged at ({x},{y}) as_of {as_of}"
                    );
                }
            }
        }

        // Compacted taus within a layer are point-disjoint.
        for layer in &compacted {
            for i in 0..layer.taus.len() {
                for j in i.saturating_add(1)..layer.taus.len() {
                    let (Some(a), Some(b)) = (layer.taus.get(i), layer.taus.get(j)) else {
                        continue;
                    };
                    assert!(!a.box_overlaps(b), "compacted layer has overlapping taus");
                }
            }
        }
    }
}
