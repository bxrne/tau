+++
title = "Overview"
date = 2026-12-06
template = "page.html"
+++

Tau is a bitemporal time-series engine for workloads where data changes over
time, not just grows. Prices get restated. Sensors get recalibrated. A backtest
must not see a correction that happened after the trade. Tau keeps both clocks:
the valid time of a fact, and the transaction time when Tau learned it.

Tau is a library. Embed it in Rust with `libtau`, or in Python with `tau`. There
is no server and no query language. Every operation is a typed function call.

## The data model

### Half-open intervals

Every value in Tau is true over a **half-open orthotope**: one `[lo, hi)`
interval per axis.

```
Tau { coords: Arc<[Bound]>, value: V }   // Bound { lo: i64, hi: i64 }
```

The common lens has a single axis, **valid time** (`coords[0]`). A tau is then
`value V holds over [start, end)`. A multi-dimensional lens adds filter axes, and
a tau holds over the box formed by all of them. Each interval is half-open: it
includes `lo` and excludes `hi`. Half-open intervals concatenate cleanly:

```
[a, b)  +  [b, c)  =  [a, c)
```

Adjacent intervals share exactly one boundary point. Concatenation is
associative. There is no gap and no overlap at a boundary. `lo < hi` holds on
every axis. Zero-width intervals do not exist.

Timestamps are opaque `i64` integers. Tau makes no assumption about epoch or
unit. Use seconds, milliseconds, nanoseconds or any ordered integer that your
application agrees on.

Orthogonal to the queryable axes is **transaction time**. Every layer records
the wall-clock `written_at` when it was appended. Transaction time powers time
travel (`at_as_of`) and provenance (`history`).

### Layers

A `Layer` is an immutable batch of taus, sorted by valid-time start:

```
Layer { id: u64, min_start: i64, max_end: i64, taus: Arc<[Tau<V>]>, written_at: i64 }
```

Layers are the unit of append. Every append creates one new layer stamped with
the current `written_at`. The `Arc`-backed slice makes a layer clone an atomic
reference-count bump with no data copy. Single-axis layers are non-overlapping
on valid time. Multi-axis layers may overlap on valid time when their boxes are
disjoint somewhere.

`min_start` and `max_end` are valid-axis skip-check bounds. A point query for
timestamp `t` skips an entire layer with two comparisons.

### Lenses

A lens is a named temporal function. It is one of three kinds:

- **Base**: backed by a stack of layers in the store.
- **Derived**: a lazy expression, evaluated at query time.
- **Materialised**: the result is computed and stored eagerly, and it refreshes
  when a source lens is corrected.

Derived lenses compose. The engine checks for cycles when you create one, not
at query time. A raw price lens can feed a returns lens, which feeds a
rolling-mean lens, which feeds a signal lens. Every lens re-evaluates against
the latest corrections and every lens is time-travel-aware.

A base lens can be **multi-dimensional**:

```python
engine.create_lens_nd("quote", "float", ["time", "instrument", "venue"])
```

Axis 0 is always valid time. Query one coordinate per axis, or sweep valid time
with the other axes fixed.

## Newest layer wins

Every layer has a monotonically increasing id assigned at append time. When
several layers cover the same point, the **newest** one wins. This rule has no
configuration. A correction is just a newer layer.

Because each layer carries `written_at`, you can wind the transaction clock
back. `lens.at_as_of(t, as_of)` resolves newest-wins over the layers written at
or before `as_of`. `lens.history()` lists the layers that survive.

## Expressions and aggregates

An `Expr` is a tree. It holds literals, lens references, unary operators
(`-`, `!`), binary operators (`+ - * / % == != < <= > >= && ||`) and aggregates.
A rolling aggregate `cpu.avg_over(-600, 0)` covers `[t - 600, t)` at evaluation
time `t`. `avg_over` is weighted by duration, `sum_over` adds values, and
`count_over` counts segments.

In Python, operators build expressions directly:

```python
fahrenheit = temp * 1.8 + 32.0
hot = temp > 25.0
```

## Compaction

Layers accumulate, and a point query walks them newest-first. Compaction
normalises the stack and preserves every query result.

Compaction works **within each transaction-time generation**, a run of layers
that share `written_at`, and never across generations. Distinct write times
survive, so `at_as_of` and `history` stay exact. Inside a generation:

- single-axis lenses use a **sweep-line**;
- multi-axis lenses use **orthotope subtraction**, then merge adjacent equal-value cells.

Compaction runs inline when a lens holds more layers than its threshold
(default 8).

## Storage

- **In-memory:** a hash map of `Arc<[Layer]>` stacks. Reads snapshot with a pointer bump, and appends rebuild copy-on-write (RCU).
- **Disk (`Sstable`):** a memtable absorbs appends. A checkpoint flushes it to an immutable run file. A manifest tracks the live runs. Reads resolve newest-wins and `AS OF` at read time (MVCC).
- **Write-ahead log (`Wal`):** every mutation writes to the WAL and fsyncs before the store changes. A crash between the two replays on the next startup.

## Determinism

Each engine owns a `Clock` and a `FaultInjector`. Pin the clock to make
transaction stamps and TTL cutoffs deterministic. Arm a WAL fault to make a
chosen upcoming write fail cleanly. Both are per engine, so tests run in
parallel without interference.
