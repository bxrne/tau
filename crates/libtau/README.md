# libtau

## What it is

The Tau engine library. It is an embeddable bitemporal time-series engine. It
owns the db (mutations), query (reads) and store (storage) services, plus two
per-engine capabilities: a virtual `Clock` and a `FaultInjector`. Every
operation goes through the engine, which routes it to the owning service.

Three primitives form the data model. A `Tau<V>` is an immutable value over one
half-open `[lo, hi)` interval per axis (axis 0 is valid time). A `Layer<V>` is a
batch of taus that share a `written_at` transaction time. It is `Arc`-backed,
so a clone is a pointer copy. A **lens** is a named temporal function: base
lenses are storage-backed with a declared type, derived lenses are expressions
evaluated lazily at query time, and materialised lenses store the result eagerly
and refresh when a source lens is corrected.

## Using it

```rust
use libtau::{Tau, Type};

let engine = Tau::in_memory();
let temp = engine.create_lens("temp", Type::Float)?;   // a writable Base handle
temp.append(0, 3600, 18.5)?;
let value = temp.at(1800)?;

let fahrenheit = engine.derive("fahrenheit", libtau::lens("temp") * 1.8 + 32.0, None)?;
```

Backends come from the constructors: `Tau::new` and `Tau::with_threshold`
(memory), `Tau::open_wal` and `Tau::open_wal_threshold` (memory plus a
write-ahead log), `Tau::open_disk` and `Tau::open_disk_options` (SSTable plus a
per-database WAL). Performance levers: `set_wal_fsync_each(false)` with a
periodic `flush_wal()` for group commit, and `set_wal_max_bytes(n)` to bound WAL
growth.

## Typed lens handles

`create_lens` returns a `BaseLens`, and only a base handle has `append`,
`append_batch`, `append_nd` and `copy_csv`. `derive` returns a `DerivedLens`,
and `xderive` returns a `MaterialisedLens`. The compiler rejects a write
through a derived or materialised handle.

## Cargo features

- `jemalloc`: registers `tikv-jemallocator` as the global allocator (not on MSVC).
- `verus`: compiles `src/verus.rs` with `vstd` for formal verification.

## Verification

The core invariants are proved with Verus:

```sh
verus --crate-type=lib crates/libtau/src/verus.rs
```

The tests are Hegel property tests:

```sh
cargo nextest run -p libtau
```

Focused module docs: [services/store](src/services/store/README.md).
