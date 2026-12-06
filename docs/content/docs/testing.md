+++
title = "Verification and Testing"
date = 2026-12-06
template = "page.html"
+++

Tau has no example-based unit tests and no integration tests. It has two
layers: formal proofs for the core invariants, and property-based tests for the
implementation.

## Layer 1: formal proofs with Verus

[Verus](https://github.com/verus-lang/verus) verifies Rust code against
specifications. The module `crates/libtau/src/verus.rs` is part of `libtau`
behind the `verus` feature. It states the data model as specifications and
proves the properties the implementation relies on. The file is the
verification root, and you run it directly:

```sh
verus --crate-type=lib crates/libtau/src/verus.rs
```

The proved properties:

| # | Property |
|---|----------|
| 1 | Interval validity: every tau has `start < end` on every axis |
| 2 | Concatenation: adjacent half-open intervals `[a, b)` and `[b, c)` cover `[a, c)` with no gap and no double coverage |
| 3 | Layer structure: taus in a layer are sorted and non-overlapping |
| 4 | Point lookup: non-overlapping intervals imply at most one tau covers a point |
| 5 | Layer bounds: `min_start` and `max_end` bracket the tau set, so the skip check is sound |
| 6 | WAL replay: every replayed entry forms a canonical layer |
| 7 | `as_of` visibility: the visible layers are exactly those with `written_at <= as_of`, and a larger `as_of` hides nothing |
| 8 | Newest-layer-wins: a newer covering layer decides a point, and a newer non-covering layer changes nothing |
| 9 | N-dimensional boxes that are disjoint on one axis cannot share a point |

A proof is checked at compile time. It never costs anything at run time.

## Layer 2: property-based tests with Hegel

A property test states an invariant that must hold for *any* input. [Hegel](https://crates.io/crates/hegeltest)
draws random inputs from typed generators, runs the property many times, and
shrinks a failure to the smallest counterexample.

Every test is a function with a `#[hegel::test]` attribute and a name that starts
with `pbt_`:

```rust
#[hegel::test]
fn pbt_layer_at_matches_linear_scan(tc: TestCase) {
    let taus = tc.draw(non_overlapping_taus());
    let probe = tc.draw(gs::integers::<i64>());
    let layer = Layer::new(1, taus.clone());
    let expected = taus.iter().find(|t| t.contains(probe)).map(|t| t.value);
    assert_eq!(layer.at(probe).copied(), expected);
}
```

Generators are built by composition (`gs::integers`, `gs::vecs`, `flat_map`,
`filter`, `map`). Hegel installs a Python shim on first use. Each property runs
100 cases by default. Set `HEGEL_MAX_EXAMPLES=500` for more.

The property families, by module:

| Module | Properties |
|--------|-----------|
| `model` | tau validity, containment, box overlap, layer sorting, bounds and lookup |
| `value` | codec round trips, separator freedom, arbitrary-input safety |
| `schema` | schema op round trips, CSV parsing, decode safety |
| `services/query/eval` | operator semantics, aggregates, cycle detection, evaluation |
| `services/store/memory` | compaction preserves lookups and `as_of`, generations survive, merges adjacent equal values |
| `services/store/layers` | orthotope subtraction is a disjoint partition, N-D compaction is lossless |
| `services/store/wal` | entry round trips, checksum rejection, replay equals a reference, rotation |
| `services/store/sstable` | SSTable equals InMemory under random flush and compaction schedules |
| `services/db/database` | newest layer wins, checkpoint and WAL recovery under concurrency |
| `engine` | end-to-end appends, `as_of`, derived equals materialised, transactions, backup and restore, fault injection |

Run them with:

```sh
cargo nextest run --workspace
# or
cargo test --workspace
```

For the Python bindings, [Hypothesis](https://hypothesis.readthedocs.io/) runs
the same kind of properties against the `tau` module. The tests live in
`crates/pytau/tests/`:

```sh
cd crates/pytau
uv run --no-sync pytest
```

They cover scalar round trips (including the `bool` versus `int` distinction
and numpy scalars), corrections and `as_of`, range versus point lookups, slice
indexing versus `range` (including `None` bounds and step rejection), the
`as_of`/`layer_id` mutual exclusion, lens database binding under
`use_database` (including a threaded single-database race test), derived
versus materialised lenses, transactions, WAL reopen, backup and restore,
fault injection and multi-dimensional lenses.

## What each layer catches

| Layer | Catches | When it runs |
|-------|---------|--------------|
| Verus | A violated invariant in the specification model | On every change to `verus.rs` |
| Hegel | A violated invariant over random inputs in Rust | On every change |
| Hypothesis | A violated invariant in the Python surface | On every change to `crates/pytau` |
