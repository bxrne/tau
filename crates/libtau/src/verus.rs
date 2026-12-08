//! Formal verification of tau's core invariants using Verus.
//!
//! This module is part of `libtau`, gated by the `verus` cargo feature. It is
//! the single-file verification root, run directly as:
//!
//! ```text
//! verus --crate-type=lib crates/libtau/src/verus.rs
//! ```
//!
//! The module mirrors the data model (`Tau`, `Layer`, WAL entries) as
//! specifications and proves the properties the implementation relies on.
//! A proof is checked at compile time by the Verus verifier, never at run
//! time. Only the Verus verifier checks the proofs; `cargo clippy` with the
//! `verus` feature merely typechecks this file.
//!
//! Verified properties:
//!
//! Temporal model:
//! 1. Interval validity: a tau accepted by the runtime constructor has
//!    non-empty coords with `lo < hi` on every axis (`spec_tau_valid`).
//!    This is the well-formedness assumption behind every layer and WAL
//!    spec below; `spec_tau_valid_iff_constructor_accepts` pins the spec
//!    to the constructor's exact acceptance condition.
//! 2. Concatenation: two adjacent half-open intervals `[a, b)` and
//!    `[b, c)` cover `[a, c)` with no gap and no double coverage.
//! 3. Layer canonicity: all taus valid, taus sorted by valid-time start,
//!    `min_start` equals the first tau's `lo`, `max_end` equals the true
//!    maximum `hi` (a scan, not the last tau's `hi`), and the empty layer
//!    uses the sentinel bounds (`i64::MAX` / `i64::MIN`). N-D layers may
//!    overlap on axis 0. The old spec claimed pairwise valid-time
//!    non-overlap and `max_end == taus[last].hi`; the runtime
//!    (`Layer::try_new_nd_at`, used for all WAL-replayed layers) does not
//!    enforce either, so the claim is weakened here to match the runtime.
//!    A single valid tau forms a canonical layer.
//! 4. Point lookup determinism: (a) over a sequence of non-overlapping
//!    valid-time intervals, at most one interval covers any point;
//!    (b) in a layer whose taus are pairwise box-disjoint (the invariant
//!    `Layer::try_new_nd_at` enforces), at most one tau's box contains any
//!    point. This is the honest replacement for the old "at most one tau
//!    covers t" claim over canonical layers, which no longer holds once
//!    axis-0 overlap is allowed.
//! 5. Layer bounds: if some tau of a canonical layer covers `t` on axis 0,
//!    the skip check `min_start <= t < max_end` passes.
//!
//! Persistence (WAL):
//! 6. Replay preserves layer canonicity: replaying a WAL sequence in write
//!    order, skipping entries whose taus or layer cannot be rebuilt (a
//!    `Tau::try_new_nd` or `Layer::try_new_nd_at` rejection, or a corrupt
//!    line), yields a stack of canonical layers.
//!
//! Provenance (bitemporal / MVCC):
//! 7. `as_of` visibility: the visible layers are exactly those with
//!    `written_at <= as_of`, and visibility is monotone in `as_of`.
//! 8. Newest-layer-wins determinism: a layer decides `t` only when one of
//!    its own taus covers `t` (per-tau, not the layer bracket). The newest
//!    visible covering layer decides the point, and appending a
//!    non-covering (or `as_of`-invisible) layer changes nothing.

use vstd::prelude::*;

verus! {

// A coordinate interval [lo, hi).
pub struct Coord {
    pub lo: i64,
    pub hi: i64,
}

// A tau: one value over a set of coordinate axes (axis 0 is valid time).
pub struct Tau {
    pub coords: Seq<Coord>,
}

// A layer: a batch of taus sharing a transaction time.
pub struct Layer {
    pub taus: Seq<Tau>,
    pub min_start: i64,
    pub max_end: i64,
    pub written_at: i64,
}

// A WAL entry: a lens name, a layer id, a transaction time, and the taus,
// in the serialized (write) order.
pub struct WalEntry {
    pub lens: Seq<i64>,
    pub layer_id: i64,
    pub written_at: i64,
    pub taus: Seq<Tau>,
}

// A coordinate interval [start, end) is valid iff start < end.
pub open spec fn spec_interval_valid(start: i64, end: i64) -> bool {
    start < end
}

// Property 1: tau validity mirrors the runtime constructor's acceptance
// (Tau::try_new_nd): coords non-empty and lo < hi on every axis.
pub open spec fn spec_tau_valid(tau: &Tau) -> bool {
    tau.coords.len() > 0
    && forall |k: int| 0 <= k < tau.coords.len()
        ==> spec_interval_valid(tau.coords[k].lo, tau.coords[k].hi)
}

// The spec is exactly the constructor's acceptance condition.
proof fn spec_tau_valid_iff_constructor_accepts(tau: &Tau)
    ensures
        spec_tau_valid(tau)
        == (tau.coords.len() > 0
            && forall |k: int| #![trigger tau.coords[k]]
                0 <= k < tau.coords.len() ==> tau.coords[k].lo < tau.coords[k].hi)
{
}

// All intervals in a sequence are non-overlapping: for i < j,
// interval[i].hi <= interval[j].lo.
pub open spec fn spec_all_non_overlap(intervals: Seq<(i64, i64)>) -> bool {
    forall |i: int, j: int|
        0 <= i < intervals.len() && 0 <= j < intervals.len() && i < j
        ==> intervals[i].1 <= intervals[j].0
}

// At most one interval contains any point t.
pub open spec fn spec_at_most_one(intervals: Seq<(i64, i64)>, t: i64) -> bool {
    forall |i: int, j: int|
        #![trigger intervals[i], intervals[j]]
        0 <= i < intervals.len() && 0 <= j < intervals.len() && i != j
        ==> !(intervals[i].0 <= t < intervals[i].1 && intervals[j].0 <= t < intervals[j].1)
}

// Property 2: concatenation of adjacent half-open intervals.
pub open spec fn spec_covers_concat(a_lo: i64, mid: i64, c_hi: i64, t: i64) -> bool {
    (a_lo <= t < c_hi) == ((a_lo <= t < mid) || (mid <= t < c_hi))
}

proof fn spec_concat_covers(a_lo: i64, mid: i64, c_hi: i64, t: i64)
    requires a_lo <= mid <= c_hi
    ensures
        spec_covers_concat(a_lo, mid, c_hi, t),
        !((a_lo <= t < mid) && (mid <= t < c_hi))
{
}

// Property 4a: non-overlapping intervals imply at most one covers any point.
proof fn spec_non_overlap_implies_at_most_one(intervals: Seq<(i64, i64)>, t: i64)
    requires spec_all_non_overlap(intervals)
    ensures spec_at_most_one(intervals, t)
{
}

// Taus sorted by valid-time start (axis 0). Requires non-empty coords per
// tau (spec_tau_valid) so that coords[0] is in range.
pub open spec fn spec_sorted_by_lo(taus: Seq<Tau>) -> bool {
    forall |i: int, j: int|
        #![trigger taus[i], taus[j]]
        0 <= i < j < taus.len() ==> taus[i].coords[0].lo <= taus[j].coords[0].lo
}

// The maximum axis-0 hi of a tau sequence, scanned from index `from`.
// Empty (or exhausted) sequences yield i64::MIN, matching the runtime
// `taus.iter().map(Tau::end).max().unwrap_or(Timestamp::MIN)`.
// Total on all inputs: a negative `from` clamps to the empty case. Callers
// only pass `from >= 0`.
pub open spec fn spec_max_hi_from(taus: Seq<Tau>, from: int) -> i64
    decreases taus.len() - from,
{
    if from < 0 || from >= taus.len() {
        i64::MIN
    } else if taus[from].coords[0].hi >= spec_max_hi_from(taus, from + 1) {
        taus[from].coords[0].hi
    } else {
        spec_max_hi_from(taus, from + 1)
    }
}

pub open spec fn spec_max_hi(taus: Seq<Tau>) -> i64 {
    spec_max_hi_from(taus, 0)
}

// Property 3: layer canonicity, aligned with Layer::try_new_nd_at. All taus
// valid, taus sorted by valid-time start, and the cached bounds match the
// runtime's computation: min_start is the first tau's lo (after the sort) and
// max_end is the true maximum hi (the scan, since valid-time overlap is
// allowed and end is not monotone with start). The empty layer uses the
// sentinel bounds. Valid-time overlap on axis 0 is permitted; min_start <=
// max_end follows from validity plus the upper-bound conjunct.
pub open spec fn spec_layer_canonical(l: &Layer) -> bool {
    (forall |i: int| 0 <= i < l.taus.len() ==> spec_tau_valid(&l.taus[i]))
    && spec_sorted_by_lo(l.taus)
    && (if l.taus.len() == 0 {
        l.min_start == i64::MAX && l.max_end == i64::MIN
    } else {
        l.min_start == l.taus[0].coords[0].lo
        && (forall |j: int|
            #![trigger l.taus[j]]
            0 <= j < l.taus.len() ==> l.taus[j].coords[0].hi <= l.max_end)
        && (exists |j: int|
            #![trigger l.taus[j]]
            0 <= j < l.taus.len() && l.taus[j].coords[0].hi == l.max_end)
    })
}

// A single valid tau forms a canonical layer.
proof fn spec_single_tau_canonical(tau: Tau)
    requires spec_tau_valid(&tau)
    ensures spec_layer_canonical(&Layer {
        taus: seq![tau],
        min_start: tau.coords[0].lo,
        max_end: tau.coords[0].hi,
        written_at: 0,
    })
{
    // max_end is attained at index 0, so the exists conjunct has its witness.
    assert(seq![tau][0].coords[0].hi == tau.coords[0].hi);
}

// Property 5: the skip check is sound. If some tau of the layer covers t on
// axis 0, then the layer bounds bracket t: sortedness gives
// min_start == taus[0].lo <= taus[j].lo <= t and the upper-bound conjunct
// gives t < taus[j].hi <= max_end.
proof fn spec_skip_check_sound(l: &Layer, t: i64)
    requires
        spec_layer_canonical(l),
        exists |i: int|
            #![trigger l.taus[i]]
            0 <= i < l.taus.len()
            && l.taus[i].coords[0].lo <= t < l.taus[i].coords[0].hi,
    ensures l.min_start <= t < l.max_end
{
}

// Property 4b (N-D case): boxes that are disjoint on at least one axis cannot
// share a point.
pub open spec fn spec_box_overlaps(a: &Tau, b: &Tau) -> bool {
    a.coords.len() == b.coords.len()
    && forall |k: int| 0 <= k < a.coords.len()
        ==> a.coords[k].lo < b.coords[k].hi && b.coords[k].lo < a.coords[k].hi
}

pub open spec fn spec_box_contains(a: &Tau, pt: Seq<i64>) -> bool {
    a.coords.len() == pt.len()
    && forall |k: int|
        #![trigger a.coords[k]]
        0 <= k < a.coords.len() ==> a.coords[k].lo <= pt[k] < a.coords[k].hi
}

proof fn spec_disjoint_boxes_cannot_share_point(a: &Tau, b: &Tau, pt: Seq<i64>)
    requires
        a.coords.len() == b.coords.len(),
        a.coords.len() == pt.len(),
        !spec_box_overlaps(a, b),
    ensures !(spec_box_contains(a, pt) && spec_box_contains(b, pt))
{
}

// At most one box in a pairwise box-disjoint tau sequence contains any point.
pub open spec fn spec_at_most_one_box(taus: Seq<Tau>, pt: Seq<i64>) -> bool {
    forall |i: int, j: int|
        #![trigger taus[i], taus[j]]
        0 <= i < taus.len() && 0 <= j < taus.len() && i != j
        ==> !(spec_box_contains(&taus[i], pt) && spec_box_contains(&taus[j], pt))
}

// Property 4b: pairwise box-disjoint taus (the Layer::try_new_nd_at
// invariant) imply at most one tau's box contains any point.
proof fn spec_box_disjoint_implies_at_most_one_box(taus: Seq<Tau>, pt: Seq<i64>)
    requires
        forall |i: int, j: int|
            #![trigger taus[i], taus[j]]
            0 <= i < taus.len() && 0 <= j < taus.len() && i < j
            ==> !spec_box_overlaps(&taus[i], &taus[j]),
        forall |i: int|
            #![trigger taus[i]]
            0 <= i < taus.len() ==> taus[i].coords.len() == pt.len(),
    ensures spec_at_most_one_box(taus, pt)
{
    assert forall |i: int, j: int|
        #![trigger taus[i], taus[j]]
        0 <= i < taus.len() && 0 <= j < taus.len() && i != j
        implies !(spec_box_contains(&taus[i], pt) && spec_box_contains(&taus[j], pt)) by {
        // Instantiate the arity forall so the lemma's precondition on
        // equal coordinate counts is in scope.
        assert(taus[i].coords.len() == pt.len());
        assert(taus[j].coords.len() == pt.len());
        if i < j {
            spec_disjoint_boxes_cannot_share_point(&taus[i], &taus[j], pt);
        } else {
            spec_disjoint_boxes_cannot_share_point(&taus[j], &taus[i], pt);
        }
    };
}

// Property 6 (WAL replay), modeled on Wal::replay: entries are processed in
// write order; an entry is appended only when its taus and layer rebuild
// successfully, and is skipped otherwise (a Tau::try_new_nd rejection, a
// Layer::try_new_nd_at rejection, or a line that fails to deserialise, all
// modeled by spec_entry_accepted being false). The ghost spec_replay_stack
// produces the resulting layer stack; it does not model store.append
// failures, which the runtime reports as an I/O error instead of skipping.
//
// spec_entry_accepted mirrors the two runtime rejection conditions of
// Layer::try_new_nd_at: mismatched arities and full box overlap. It also
// requires the serialized taus to be in sorted order: the runtime sorts
// before computing the cached bounds, and the WAL only ever stores layers
// that were built (sorted) by Layer::try_new_nd_at, so the serialized order
// is the sorted order and the replayed layer equals the ghost construction.
pub open spec fn spec_entry_accepted(e: &WalEntry) -> bool {
    // Every tau rebuilds through Tau::try_new_nd.
    (forall |i: int| #![trigger e.taus[i]] 0 <= i < e.taus.len() ==> spec_tau_valid(&e.taus[i]))
    // All arities equal (Layer::try_new_nd_at rejects mixed arity).
    && (forall |i: int, j: int|
        #![trigger e.taus[i], e.taus[j]]
        0 <= i < e.taus.len() && 0 <= j < e.taus.len()
        ==> e.taus[i].coords.len() == e.taus[j].coords.len())
    // No two taus' boxes fully overlap (Layer::try_new_nd_at rejects these).
    && (forall |i: int, j: int|
        #![trigger e.taus[i], e.taus[j]]
        0 <= i < e.taus.len() && 0 <= j < e.taus.len() && i < j
        ==> !spec_box_overlaps(&e.taus[i], &e.taus[j]))
    // Serialized order is the sorted order (see the comment above).
    && spec_sorted_by_lo(e.taus)
}

// The layer the runtime builds from an accepted entry: taus verbatim, the
// sort making the order already sorted, min_start from the first tau, and
// max_end from the max scan.
pub open spec fn spec_entry_layer(e: &WalEntry) -> Layer {
    Layer {
        taus: e.taus,
        min_start: (if e.taus.len() > 0 { e.taus[0].coords[0].lo } else { i64::MAX }),
        max_end: spec_max_hi(e.taus),
        written_at: e.written_at,
    }
}

// Every axis-0 hi is bounded by the running maximum.
proof fn spec_max_hi_upper_bound(taus: Seq<Tau>, from: int, j: int)
    requires
        0 <= from <= taus.len(),
        from <= j < taus.len(),
    ensures taus[j].coords[0].hi <= spec_max_hi_from(taus, from)
    decreases taus.len() - from,
{
    if from == j {
        assert(taus[j].coords[0].hi <= spec_max_hi_from(taus, from));
    } else {
        spec_max_hi_upper_bound(taus, from + 1, j);
        assert(spec_max_hi_from(taus, from + 1) <= spec_max_hi_from(taus, from));
    }
}

// The running maximum is attained: the witness index is returned directly,
// which is more robust for the solver than an existential goal.
proof fn spec_max_hi_attained_idx(taus: Seq<Tau>, from: int) -> (idx: int)
    requires 0 <= from < taus.len()
    ensures
        from <= idx < taus.len(),
        taus[idx].coords[0].hi == spec_max_hi_from(taus, from),
    decreases taus.len() - from,
{
    if taus[from].coords[0].hi >= spec_max_hi_from(taus, from + 1) {
        assert(taus[from].coords[0].hi == spec_max_hi_from(taus, from));
        from
    } else {
        // Every i64 is at least i64::MIN and the tail maximum strictly
        // exceeds taus[from].coords[0].hi, so the tail is non-empty.
        assert(taus[from].coords[0].hi >= i64::MIN);
        assert(spec_max_hi_from(taus, from + 1) > i64::MIN);
        assert(from + 1 < taus.len()) by {
            if from + 1 >= taus.len() {
                assert(spec_max_hi_from(taus, from + 1) == i64::MIN);
                assert(spec_max_hi_from(taus, from + 1) <= taus[from].coords[0].hi);
            }
        };
        let idx = spec_max_hi_attained_idx(taus, from + 1);
        assert(spec_max_hi_from(taus, from) == spec_max_hi_from(taus, from + 1));
        assert(taus[idx].coords[0].hi == spec_max_hi_from(taus, from));
        idx
    }
}

// An accepted entry rebuilds as a canonical layer.
proof fn spec_entry_layer_canonical(e: &WalEntry)
    requires spec_entry_accepted(e)
    ensures spec_layer_canonical(&spec_entry_layer(e))
{
    if e.taus.len() == 0 {
        assert(spec_max_hi(e.taus) == i64::MIN);
        assert(spec_entry_layer(e).min_start == i64::MAX);
        assert(spec_entry_layer(e).max_end == i64::MIN);
    } else {
        assert(spec_entry_layer(e).taus =~= e.taus);
        assert(spec_entry_layer(e).min_start == e.taus[0].coords[0].lo);
        assert(spec_entry_layer(e).max_end == spec_max_hi(e.taus));
        // Ground witness for the attainment conjunct of canonicity.
        let idx = spec_max_hi_attained_idx(e.taus, 0);
        assert(e.taus[idx].coords[0].hi == spec_max_hi(e.taus));
        assert forall |j: int|
            #![trigger e.taus[j]]
            0 <= j < e.taus.len() implies e.taus[j].coords[0].hi <= spec_max_hi(e.taus) by {
            spec_max_hi_upper_bound(e.taus, 0, j);
        };
    }
}

// The replay stack: entries consumed in write order; accepted entries are
// appended, rejected (corrupt or non-rebuildable) entries are skipped.
pub open spec fn spec_replay_stack(entries: Seq<WalEntry>) -> Seq<Layer>
    decreases entries.len(),
{
    if entries.len() == 0 {
        Seq::empty()
    } else {
        let prefix = entries.subrange(0, entries.len() - 1);
        if spec_entry_accepted(&entries[entries.len() - 1]) {
            spec_replay_stack(prefix).push(spec_entry_layer(&entries[entries.len() - 1]))
        } else {
            spec_replay_stack(prefix)
        }
    }
}

// Property 6: replaying a WAL sequence yields a stack of canonical layers.
pub open spec fn spec_wal_replay_canonical(entries: Seq<WalEntry>) -> bool {
    forall |k: int| 0 <= k < spec_replay_stack(entries).len()
        ==> spec_layer_canonical(&spec_replay_stack(entries)[k])
}

// The proof: induction over the entry sequence. The replayed stack extends
// the prefix stack by the last entry's layer when the entry is accepted
// (and that layer is canonical by spec_entry_layer_canonical), or equals
// the prefix stack when the entry is skipped.
proof fn spec_wal_replay_canonical_proof(entries: Seq<WalEntry>)
    ensures spec_wal_replay_canonical(entries)
    decreases entries.len(),
{
    if entries.len() == 0 {
        return;
    }
    let n = entries.len() - 1;
    let prefix = entries.subrange(0, n);
    spec_wal_replay_canonical_proof(prefix);
    if spec_entry_accepted(&entries[n]) {
        assert(spec_replay_stack(entries).len() == spec_replay_stack(prefix).len() + 1);
        spec_entry_layer_canonical(&entries[n]);
        assert forall |k: int|
            0 <= k < spec_replay_stack(entries).len()
            implies spec_layer_canonical(&spec_replay_stack(entries)[k]) by {
            if k < spec_replay_stack(prefix).len() {
                assert(spec_replay_stack(entries)[k] =~= spec_replay_stack(prefix)[k]);
            }
        };
    } else {
        assert(spec_replay_stack(entries).len() == spec_replay_stack(prefix).len());
        assert(spec_replay_stack(entries) =~= spec_replay_stack(prefix));
    }
}

// Property 7: as_of visibility. The layers whose transaction time is at or
// before as_of.
pub open spec fn spec_as_of_visible(layers: Seq<Layer>, as_of: i64) -> Seq<Layer> {
    layers.filter(|l: Layer| l.written_at <= as_of)
}

// Every visible layer satisfies written_at <= as_of.
proof fn spec_as_of_visible_member(layers: Seq<Layer>, as_of: i64, l: Layer)
    requires spec_as_of_visible(layers, as_of).contains(l)
    ensures l.written_at <= as_of
{
}

// Visibility is monotone: a larger as_of never hides a layer that a smaller
// as_of showed. Proved on the visibility predicate itself.
pub open spec fn spec_visible(l: &Layer, as_of: i64) -> bool {
    l.written_at <= as_of
}

proof fn spec_visible_monotone(l: &Layer, t1: i64, t2: i64)
    requires
        t1 <= t2,
        spec_visible(l, t1),
    ensures spec_visible(l, t2)
{
}

// Property 8: newest-layer-wins determinism over one lens's layer stack.
// A layer covers t only when one of its own taus covers t on axis 0. This
// is per-tau, matching Layer::at / at_layers: a layer whose taus are [0, 5)
// and [10, 15) does NOT decide t = 7 even though its bracket
// [min_start, max_end) = [0, 15) contains 7. The old spec checked only that
// bracket and misdescribed the runtime on exactly such gapped layers; the
// gap case motivated this correction.
pub open spec fn spec_covers(l: &Layer, t: i64) -> bool {
    exists |i: int|
        #![trigger l.taus[i]]
        0 <= i < l.taus.len()
        && l.taus[i].coords[0].lo <= t < l.taus[i].coords[0].hi
}

// An optional as_of bound admits a layer when the layer is not newer than it.
pub open spec fn spec_as_of_allows(as_of: Option<i64>, written_at: i64) -> bool {
    match as_of {
        None => true,
        Some(a) => written_at <= a,
    }
}

// spec_at(layers, t, as_of): the index of the newest visible covering layer.
pub open spec fn spec_at(layers: Seq<Layer>, t: i64, as_of: Option<i64>) -> Option<int>
    decreases layers.len(),
{
    if layers.len() == 0 {
        None
    } else if spec_covers(&layers[layers.len() - 1], t)
        && spec_as_of_allows(as_of, layers[layers.len() - 1].written_at)
    {
        Some((layers.len() - 1) as int)
    } else {
        spec_at(layers.subrange(0, layers.len() - 1), t, as_of)
    }
}

// A newer covering layer always decides the point.
proof fn spec_append_covering_decides(layers: Seq<Layer>, l: Layer, t: i64, as_of: Option<i64>)
    requires
        spec_covers(&l, t),
        spec_as_of_allows(as_of, l.written_at),
    ensures spec_at(layers.push(l), t, as_of) == Some(layers.len() as int)
{
}

// A newer non-covering layer changes nothing.
proof fn spec_append_non_covering_is_noop(layers: Seq<Layer>, l: Layer, t: i64, as_of: Option<i64>)
    requires !spec_covers(&l, t) || !spec_as_of_allows(as_of, l.written_at)
    ensures spec_at(layers.push(l), t, as_of) == spec_at(layers, t, as_of)
{
    assert(layers.push(l).subrange(0, layers.push(l).len() - 1) =~= layers);
}

} // verus!
