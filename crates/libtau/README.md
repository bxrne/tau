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
let temp = engine.create_lens("temp", Type::Float)?;   // a base lens handle
temp.append(0, 3600, 18.5)?;
let value = temp.at(1800)?;

let fahrenheit = engine.derive("fahrenheit", temp.expr() * 1.8 + 32.0, None)?;
```

Backends come from the constructors: `Tau::new` and `Tau::with_threshold`
(memory), `Tau::open_wal` and `Tau::open_wal_threshold` (memory plus a
write-ahead log), `Tau::open_disk` and `Tau::open_disk_options` (SSTable plus a
per-database WAL). Performance levers: `set_wal_fsync_each(false)` with a
periodic `flush_wal()` for group commit, and `set_wal_max_bytes(n)` to bound WAL
growth.

## Lens handles

`create_lens`, `create_lens_nd`, `derive` and `xderive` all return the same
`Lens` handle. A base handle reads and writes. A derived handle reads, and a
write returns an error at runtime (`MaterialisedLens` for a materialised lens,
`UnknownLens` for a lazy derived lens).

## Migration from 0.9

The server-side parts of the crate are removed, and the crate root no
longer exports them:

- the `kernel` and `crypto` modules
- the query language: `parse`, `parse_literal`, `Stmt`,
  `format_parse_error` and `needs_registry_lock`
- the wire protocol: `Response` and `WireError`
- `AuthService`, `Perm`, `User` and `UserStore`
- `Metrics`, `MetricsService` and `Op`
- `DbService`, `QueryService` and `Output`

`Tau` is now the engine handle, for example `Tau::in_memory()`. In 0.9 the
name `Tau` was the model value type. Use the engine API and `Expr`
expressions in place of the query language.

## Cargo features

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
