# libtau

## What it is

The tau engine library — everything else (`tau`) depends on this crate. It is an embeddable bitemporal time-series engine. It owns the db (mutations), query (reads), and store (storage) services, plus two per-kernel capabilities: a virtual `Clock` and a `FaultInjector`. Every operation flows through the engine, which routes it to the owning service.

Three primitives form the data model. A `Tau<V>` is an immutable value over one half-open `[lo, hi)` interval per axis (axis 0 is valid time). A `Layer<V>` is a batch of taus sharing a `written_at` transaction time, `Arc`-backed so clones are pointer bumps. A **lens** is a named temporal function: *base* lenses are storage-backed with a declared type, *derived* lenses are expressions evaluated lazily at query time, and *materialised* lenses store the result eagerly and auto-refresh when a source lens is corrected.

## Invariants (formally verified with Verus)

Core invariants across the temporal model, persistence, and provenance are
proven at compile time (`src/verus.rs`, checked with `verus`):

- Interval validity: every tau has `start < end`
- Layer structure: taus in a layer are sorted and non-overlapping
- Point lookup: non-overlapping intervals imply at most one tau covers a point
- Layer bounds: `min_start <= max_end` bracket the tau set
- Persistence (WAL): replaying WAL entries yields canonical layers
- Provenance (bitemporal/MVCC): `as_of` visibility returns layers with `written_at <= as_of`

## How it works

Layers are append-only and **newest-layer-wins** on overlap at query time; corrections never overwrite. Compaction normalises layers *within* each transaction-time generation (never across, so `AT ... AS OF` and `HISTORY` stay exact) once a per-lens threshold is crossed.

Storage is pluggable per database: the `InMemory` and `Sstable` (on-disk) drivers plus a `Wal`, composed by the db service — appends are always **WAL-first, then store**, so a failed WAL write leaves memory untouched.

Determinism is a first-class capability: `clock()` pins transaction stamps and TTL "now" for one engine only, and `faults()` arms a clean failure of a chosen upcoming WAL write.

## Using it

```rust
use libtau::{Tau, Type, Value};

let e = Tau::in_memory();
e.create_lens("temp", Type::Float).unwrap();
e.append("temp", 0, 3600, 18.5).unwrap();
let val = e.at("temp", 1800).unwrap();
```

Backends come from the constructors: `Tau::new` / `with_threshold` (memory), `Tau::open_wal[_threshold]` (memory + write-ahead log), `Tau::open_disk` (SSTable + per-database WAL). Performance levers: `set_wal_fsync_each(false)` + periodic `flush_wal()` for group commit, `set_wal_max_bytes(n)` to bound WAL growth.

Focused module docs: [services/store](src/services/store/README.md) (storage drivers).
