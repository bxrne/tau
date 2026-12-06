+++
title = "How it works"
date = 2026-12-06
template = "page.html"
+++

Tau records how values change over time. It is not a general-purpose
relational store. It has no rows, no tables and no indexes. It has temporal
intervals, a composable expression model and a storage design that makes a
correction cheap.

This page explains *why* Tau is built this way. The reasons let you change the
code without fighting its design.

## The problem

Most databases assume a row is current truth. To record history you add a
timestamp, but the model stays mutation-oriented: an update replaces the old
value.

Tau starts from the opposite assumption. Every fact has a time range over
which it was true. A measurement that says "the temperature was 22 C from noon
to 1 pm" is a first-class value. To update it, you append a correction: a new
layer over some or all of the same range with a newer value. The old layer is
never touched.

This is correct by default for append-only workloads: sensor streams with
out-of-order values, financial series with restatements, and audit trails where
the history of corrections is itself interesting.

The cost is that every query must decide which layer wins at each point. That
decision is the compaction algorithm and the layered query model.

## Architecture

The engine `Tau` is the entry point. It routes mutations to the **db service**
and reads to the **query service**. Both share one registry of named databases
and an active-database cursor.

```
operation -> Tau -+-> db service (mutations)    -+
                  +-> query service (reads)      +-> Registry -> Database<Value> -> Store<V> + optional Wal
```

Each database in the registry holds:

- a `Database<Value>` (a store plus an optional WAL);
- the base-lens type declarations;
- the derived-lens expression trees;
- the materialised-lens definitions;
- a monotonic `next_layer_id`;
- the engine's `Clock`.

Every method takes `&self`. The engine locks internally: the registry is an
`RwLock`, each database is an `RwLock`, and each WAL is a `Mutex`. Readers do
not block each other, and a write to one database does not block a read of
another.

## Primitives

### `Tau<V>`

An atomic temporal fact: value `V` is true over one half-open `[lo, hi)`
interval per axis. `Tau::new` asserts `start < end`. `Tau::try_new` and
`Tau::try_new_nd` return `None` instead.

### `Layer<V>`

A batch of taus that arrived together, sorted by valid-time start, with
`min_start` and `max_end` skip bounds and a `written_at` transaction stamp.
`Layer::try_new_at` rejects overlapping taus. `Layer::try_new_nd_at` rejects
mixed arity and boxes that intersect on every axis.

### Lens handles

The engine returns one handle type, `Lens`:

| Method | Handle | Can write |
|--------|--------|-----------|
| `create_lens`, `create_lens_nd` | `Lens` | yes |
| `derive` | `Lens` | no |
| `xderive` | `Lens` | no |

Only a base lens accepts a write. A write through a derived or materialised
handle returns an error at runtime (`UnknownLens`, or `MaterialisedLens` for a
materialised lens).

## Storage

The `Store<V>` trait hides three drivers.

**`InMemory`** keeps `Arc<[Layer<V>]>` stacks in a hash map. A read takes a
snapshot with one pointer bump. An append rebuilds the stack copy-on-write
(RCU) so in-flight readers keep a consistent view.

**`Sstable`** is the on-disk backend. A memtable (the same RCU stack shape)
absorbs appends. On checkpoint it flushes into a new immutable **run file**, and
a small atomically rewritten **manifest** records the live run ids.

```
run file (<name>.run.<id>)
  header   magic "TAUR", version, flags, crc32
  body     entry_count, then entries sorted by (lens, valid start, other axes, written_at desc)
  footer   per lens: name, min_start, max_end, count, bloom filter
  trailer  footer length (last 4 bytes)
```

A run is skipped without decoding its body when the footer proves the lens
absent, the range disjoint or the bloom filter negative. A decoded run body is
cached, because a run is immutable.

**`Wal`** sits between the database and the store. Every mutation writes to the
WAL and fsyncs, then changes the store. On startup the WAL is replayed.

```
<crc32> <layer_id> <written_at_ms> <lens> <start:end:value> ...
S:<crc32> <schema op>
```

A line with a bad checksum is skipped.

### Checkpoints

Compaction shrinks the layers of a lens. It does not force a disk rewrite every
time. A checkpoint runs every 8 compactions, or sooner when the WAL size cap is
reached. For the memory backend it rewrites the WAL to a snapshot of live state.
For the disk backend it flushes the memtable to a run and cuts the WAL back to
its schema lines.

## Compaction

A point query walks layers newest-first. With many layers that walk is linear.
Compaction normalises the stack, within each transaction-time generation:

1. Build a start and an end event for each tau.
2. Sort by `(time, is_end)`, so a start fires before an end at the same time.
3. Walk the events. A max-heap of `(layer_idx, tau_idx)` tracks the active taus. The highest layer index is the newest and wins.
4. Emit a merged segment when the winning value changes. Merge adjacent equal values.

This is O(E log E) for E taus.

For multi-axis lenses the sweep does not apply, because it ignores the filter
axes. The engine instead subtracts every strictly-newer box from each older box
(the slab decomposition), which gives point-disjoint fragments. Then it merges
coplanar adjacent fragments of equal value. The result covers the same region
with the same value at every point.

Generations are never merged. That is what keeps `at_as_of` and `history`
exact. If every append shares one generation, compaction still collapses the
stack to one layer.

## Transactions

`begin` buffers mutations in the db service. `commit` replays each buffered
operation against the database that was active when it was buffered.
`rollback` discards the buffer. Nesting is not supported. Readers see only the
pre-transaction state until the commit.

## Design decisions

### Immutable layers over in-place mutation

A correction is an append. The WAL gets one entry, the store gets one layer,
and old data is untouched. The tradeoff is query cost, which compaction
restores.

### Arc-backed snapshots

Layer data never changes. A stack snapshot is a pointer bump. A layer clone is a
pointer bump into the tau slice.

### WAL first

A crash between the WAL write and the store write leaves an entry that replays.
A duplicate replay is harmless: newest-layer-wins returns the same value.

### Synchronous code, no async runtime

The engine does no network I/O. Each operation is CPU-bound or file-bound. Plain
threads and locks are simpler to reason about than an async runtime, and they
need no runtime dependency.

### Optional jemalloc

The `jemalloc` feature registers `tikv-jemallocator` as the global allocator.
The engine allocates often: RCU stack copies, sweep-line vectors and run
decoding. jemalloc handles that pattern well. It is a feature, not a
dependency, because a library must not choose the allocator of its host. The
Python extension enables it by default on Unix.

### Optional Verus module

The `verus` feature compiles `src/verus.rs` with `vstd`. The module states the
core invariants as specifications and proves them. It is verified directly
with `verus --crate-type=lib crates/libtau/src/verus.rs`.
