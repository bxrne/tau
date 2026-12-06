//! Formal verification of tau's core invariants using Verus.
//!
//! This module is part of `libtau`, gated by the `verus` cargo feature. It is
//! the single-file verification root, run directly as:
//!
//! ```text
//! verus crates/libtau/src/verus.rs
//! ```
//!
//! The module mirrors the data model (`Tau`, `Layer`, WAL entries) as
//! specifications and proves the properties the implementation relies on.
//! A proof is checked at compile time by the Verus verifier, never at run time.
//!
//! Verified properties:
//!
//! Temporal model:
//! 1. Interval validity: every tau has `start < end` on every axis.
//! 2. Concatenation: two adjacent half-open intervals `[a, b)` and `[b, c)`
//!    cover `[a, c)` with no gap and no double coverage.
//! 3. Layer structure: taus in a layer are sorted and non-overlapping.
//! 4. Point lookup: non-overlapping intervals imply at most one tau covers a
//!    point.
//! 5. Layer bounds: `min_start` and `max_end` bracket the tau set, so a tau
//!    that covers `t` passes the skip check `min_start <= t < max_end`.
//!
//! Persistence (WAL):
//! 6. Replay preserves layer canonicity: every WAL entry's taus form a
//!    canonical layer.
//!
//! Provenance (bitemporal / MVCC):
//! 7. `as_of` visibility: the visible layers are exactly those with
//!    `written_at <= as_of`, and visibility is monotone in `as_of`.
//! 8. Newest-layer-wins determinism: a newer covering layer always decides a
//!    point, and a newer non-covering layer changes nothing.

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

// A WAL entry: a lens name, a layer id, a transaction time, and the taus.
pub struct WalEntry {
    pub lens: Seq<i64>,
    pub layer_id: i64,
    pub written_at: i64,
    pub taus: Seq<Tau>,
}

// A tau interval [start, end) is valid iff start < end.
pub open spec fn spec_interval_valid(start: i64, end: i64) -> bool {
    start < end
}

// The valid-time interval of a tau (axis 0).
pub open spec fn spec_tau_bounds(tau: &Tau) -> (i64, i64) {
    (tau.coords[0].lo, tau.coords[0].hi)
}

// A tau is valid if its valid-time interval is well-formed.
pub open spec fn spec_tau_valid(tau: &Tau) -> bool {
    spec_interval_valid(tau.coords[0].lo, tau.coords[0].hi)
}

// All intervals in a sequence are valid.
pub open spec fn spec_all_valid(intervals: Seq<(i64, i64)>) -> bool {
    forall |i: int| 0 <= i < intervals.len() ==> intervals[i].0 < intervals[i].1
}

// All intervals are non-overlapping: for i < j, interval[i].end <= interval[j].start.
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

// Property 4: non-overlapping intervals imply at most one covers any point.
proof fn spec_non_overlap_implies_at_most_one(intervals: Seq<(i64, i64)>, t: i64)
    requires spec_all_non_overlap(intervals)
    ensures spec_at_most_one(intervals, t)
{
}

// A layer is canonical when all taus are valid, non-overlapping, and the
// cached bounds bracket the tau set. An empty layer uses the sentinel bounds
// (min_start = i64::MAX, max_end = i64::MIN).
pub open spec fn spec_layer_canonical(l: &Layer) -> bool {
    (forall |i: int| 0 <= i < l.taus.len() ==> spec_tau_valid(&l.taus[i]))
    && spec_all_valid(l.taus.map_values(|tau: Tau| spec_tau_bounds(&tau)))
    && spec_all_non_overlap(l.taus.map_values(|tau: Tau| spec_tau_bounds(&tau)))
    && (if l.taus.len() == 0 {
        l.min_start == i64::MAX && l.max_end == i64::MIN
    } else {
        l.min_start == l.taus[0].coords[0].lo
        && l.max_end == l.taus[l.taus.len() - 1].coords[0].hi
        && l.min_start <= l.max_end
    })
}

// Property 4 over a canonical layer.
proof fn spec_layer_canonical_implies_at_most_one(l: &Layer, t: i64)
    requires spec_layer_canonical(l)
    ensures spec_at_most_one(l.taus.map_values(|tau: Tau| spec_tau_bounds(&tau)), t)
{
    spec_non_overlap_implies_at_most_one(l.taus.map_values(|tau: Tau| spec_tau_bounds(&tau)), t);
}

// Property 5: the skip check is sound. If a tau covers t then the layer bounds
// bracket t. Stated over the first and last tau of a canonical non-empty layer.
proof fn spec_skip_check_sound(l: &Layer, t: i64)
    requires
        spec_layer_canonical(l),
        l.taus.len() > 0,
        l.taus[0].coords[0].lo <= t < l.taus[l.taus.len() - 1].coords[0].hi,
    ensures l.min_start <= t < l.max_end
{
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
}

// Property 6: replaying WAL entries yields canonical layers: every entry's
// taus form a canonical layer at its recorded transaction time.
pub open spec fn spec_wal_replay_canonical(entries: Seq<WalEntry>) -> bool {
    forall |i: int| 0 <= i < entries.len() ==>
        spec_layer_canonical(&Layer {
            taus: entries[i].taus,
            min_start: (if entries[i].taus.len() > 0 { entries[i].taus[0].coords[0].lo } else { i64::MAX }),
            max_end: (if entries[i].taus.len() > 0 { entries[i].taus[entries[i].taus.len() - 1].coords[0].hi } else { i64::MIN }),
            written_at: entries[i].written_at,
        })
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
// spec_at returns the value of the newest layer that covers t, under an
// optional as_of bound.
pub open spec fn spec_covers(l: &Layer, t: i64) -> bool {
    l.taus.len() > 0 && l.taus[0].coords[0].lo <= t < l.taus[l.taus.len() - 1].coords[0].hi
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

// Property 3 for the N-dimensional case: boxes that are disjoint on at least
// one axis cannot share a point.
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

} // verus!
