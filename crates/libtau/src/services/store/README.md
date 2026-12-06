# services/store

The pluggable persistence drivers for the layer stack. The db service composes
them per database according to the engine's `StorageBackend`. The `Store<V>`
trait is the only interface the rest of the library uses: `append` (returns
whether compaction fired), layers, pushdown reads (`at`, `get`, `scan`: point,
N-D and MVCC `as_of`), plus schema-DDL persistence hooks for self-persisting
backends.

- **`InMemory<V>`**: a hash map of `Arc<[Layer]>` stacks. It does no I/O. Unit
  tests and embedded in-memory use take it. It compacts automatically above a
  threshold.
- **`Sstable<V>`**: the on-disk backend. A memtable flushes to immutable run
  files, and a small atomically rewritten manifest lists them. Reads merge the
  memtable and the runs, and resolve newest-wins and `AS OF` at query time. A
  run is skipped when its footer proves it irrelevant, and a decoded body is
  cached. Compaction has exactly one trigger (see the module doc in
  `sstable.rs`).
- **`Wal`**: the write-ahead log. It holds CRC-checked data entries and `S:`
  schema entries, which replay separately at startup. `set_fsync_each(false)`
  with a periodic `sync()` gives group commit.

Compaction (`layers.rs`) works **within** each transaction-time generation and
never across, so `AS OF` and `HISTORY` stay exact. It uses a sweep-line for
single-axis lenses and orthotope subtraction for multi-axis lenses. Per-layer
indexing stays linear with a min/max fast-skip. An interval tree pays off only
past about 1000 disjoint fragments per layer, and it loses on heavily
overlapping cases.

The engine selects a backend at construction (`Tau::with_threshold`,
`Tau::open_wal`, `Tau::open_disk`). The backend is never swapped live. For
deterministic tests, `faults.rs` provides the per-engine `FaultInjector`
(`engine.faults()`). The `Wal` consults it before every write, so a chosen
upcoming write fails with a clean injected `io::Error`. This proves the
WAL-first invariant (store untouched, clean `ExecError::Io`, no panic) without
touching any file.
