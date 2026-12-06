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
  files, and a small atomically rewritten manifest lists them. Every rewrite
  (manifest or run) goes through one `atomic_write`: write a tmp file, fsync
  it, rename over the target, then fsync the parent directory so the rename
  itself is durable. Run files are format version 2: a trailer CRC covers the
  whole file (header, body, footer), so a truncated or corrupted run fails
  decode with `InvalidData` instead of yielding wrong values, and version 1
  files are rejected. Reads merge the memtable and the runs and resolve
  newest-wins and `AS OF` at query time. A run is skipped when its footer
  proves it irrelevant, and a decoded body is cached. A run that fails to
  decode is skipped for the read itself and recorded in a corruption log,
  drained via `Store::take_corruption_log`, so partial data has a loud
  signal. Compaction has exactly one trigger (see the module doc in
  `sstable.rs`); when it absorbs runs it first writes the merged layers as a
  new durable run, and only then records the epoch bump in the manifest, so
  a crash can never lose the lens's consolidated history.
- **`Wal`**: the write-ahead log. It holds CRC-checked data entries and `S:`
  schema entries, which replay separately at startup. `set_fsync_each(false)`
  with a periodic `sync()` gives group commit. One record is one `write_all`
  (checksum, payload, newline), so a torn write can never be spliced onto by
  a later record; any write, flush or sync failure inside an append poisons
  the WAL and every later append fails until it is reopened. Rotation writes
  and fsyncs a tmp file, renames the live file to a unique archive name
  (`<path>.<unix_nanos>.<rotate counter>`), renames the tmp file into place,
  then fsyncs the parent directory, so a crash leaves either the old or the
  new live file, never a half-written one. If a crash nevertheless leaves no
  live file, `Wal::open` self-heals by restoring the newest archive.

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
