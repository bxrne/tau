---
name: tau
description: Set up and use Tau in a user's project. Tau is an embeddable bitemporal time-series engine for Python (distribution taudb, import name tau) and Rust (crate libtau). Use when asked to install taudb or libtau, embed a time-series store, keep corrections with as-of history, or build derived and materialised series. Covers the full Python and Rust API surface.
---

# Tau: setup and usage

Tau is a library, not a service. It runs inside the user's process; there is no server, port or query language to configure. A fact is asserted over a half-open valid-time interval `[start, end)` and stamped with a transaction time when appended. Corrections are new appends that win over older layers; stored data is never overwritten, so any past belief can be replayed with `as_of`.

## Install

1. Detect the stack. Python project (`pyproject.toml`, `requirements.txt` or an active venv) or Rust project (`Cargo.toml`). Follow the matching path.
2. Python, uv project: `uv add taudb`. Add extras only if the code will use them: `uv add "taudb[data]"` installs NumPy and pandas support; `"taudb[numpy]"` and `"taudb[pandas]"` install one each. Core `taudb` has no third-party dependencies. Python 3.10 or newer is required.
3. Python, existing environment: `uv pip install "taudb[data]"`, or `python -m pip install "taudb[data]"` without uv.
4. Rust: `cargo add libtau`.
5. For a throwaway trial with no project changes: `uv run --with taudb python your_script.py`.

## Core semantics

- Two clocks. Valid time says when a fact was true (the interval passed to `append`). Transaction time says when the engine learned it (stamped automatically per append, milliseconds). `as_of=<ms>` rewinds transaction time.
- Timestamps are opaque `i64` values. Pick seconds, milliseconds or nanoseconds and stay consistent. Intervals are half-open: `[0, 3600)` contains 0 and 3599, not 3600.
- A correction is another `append` over the same interval. The newest layer wins on live reads. Nothing is deleted, which is what makes `as_of` and `history()` work.
- A batch (`append_batch`, `append_array`, `append_frame`, `load`) is one atomic layer. Intervals in a batch must not overlap and each needs `start < end`; a violation raises `tau.TauError` and writes nothing.
- Only base lenses accept writes. Writing through a derived lens raises `TauError`.
- Compaction merges redundant layers only within one transaction-time generation, never across generations, so `as_of` stays exact after compaction.
- Default slices are wide open. `temp[:]` spans from `i64::MIN` to `i64::MAX`; bound ranges explicitly in production code.
- Pin the clock with `set_fixed_clock_ms(ms)`, and restore with `set_fixed_clock_ms(None)`, when an assertion depends on specific transaction stamps.

## Python API

### Engines and databases

```python
engine = tau.Tau()                       # in memory, "default" database active
engine = tau.Tau(compact_threshold=8)    # compaction after this many layers
engine = tau.Tau.open_wal("data.wal")    # in memory plus one WAL file
engine = tau.Tau.open_disk("data-dir")   # SSTable runs plus per-database WALs
```

`Tau` is a context manager; exiting the `with` block flushes the WAL. Dropping every `Tau` and `Lens` releases the engine; there is no close call. A `Lens` keeps the engine alive by itself, so lenses may outlive the `Tau` object.

Databases: `engine.databases` (list of names), `engine.active` (active name or `None`), `engine.create_database(name)`, `engine.use_database(name)`, `engine.drop_database(name)`, `engine.is_in_transaction`. A lens binds to the database active when it was created and keeps targeting it after `use_database` calls. Lens lookup: `engine["temp"]`, `engine.lens("temp")`, and `engine.lenses` for the active database's lens names.

### Lenses, types and expressions

```python
temp = engine.create_lens("temp", float)
grid = engine.create_lens_nd("grid", int, ["time", "device"])
fahrenheit = engine.derive("temp_f", temp * 1.8 + 32.0)                 # lazy
signal = engine.xderive("signal", temp.avg_over(-300, 0), (0, 7200))    # materialised
```

`derive` evaluates at read time and stores nothing. `xderive` materialises the expression and refreshes it when a source lens is written. Both accept an optional `range=(start, end)` bound. `lens.expr()` returns the lens as a reusable `Expr`.

Dtypes: `tau.DType.INT`, `FLOAT`, `STR`, `BOOL` (each has a `.name` tag), the builtins `int`, `float`, `str`, `bool`, their names, and NumPy forms such as `numpy.float64` or `"float64"` (NumPy imported lazily, only when another form does not match). Values are `int`, `float`, `str`, `bool` or `None`; `None` is accepted by every dtype. NumPy scalars are accepted anywhere a value is, and results come back as plain Python scalars.

`Lens` and `Expr` support `+ - * / %` (either side may be a literal), comparisons `== != < <= > >=`, `&`, `|` (plus `and_()`/`or_()` methods), and unary `-` and `~`. Comparisons build expressions; never use one where a boolean is expected. Rolling windows on a lens: `min_over`, `max_over`, `avg_over`, `sum_over`, `count_over`, each taking `(rel_start, rel_end)` and covering `[t + rel_start, t + rel_end)`.

### Reads and aggregates

```python
temp.at(1800)                                  # value at a point, or None
temp[1800]                                     # same thing
temp[0:3600]                                   # [(start, end, value), ...]
temp.range(0, 3600, where=temp > 18, limit=10, offset=0)
temp.range(0, 3600, as_of=1_500)
temp.at(1800, as_of=1_500)                     # belief at a transaction time
temp.at(1800, layer_id=1)                      # pin one stored layer
temp.min(0, 3600); temp.max(0, 3600); temp.avg(0, 3600); temp.sum(0, 3600); temp.count(0, 3600)
temp.reduce(0, 3600, "avg")                    # same aggregates by name
```

Every read accepts `as_of=`. `temp[a:b]` is `temp.range(a, b)`; a missing bound means the full time axis, and a slice step other than `None` or `1` raises `TypeError`. `as_of` and `layer_id` are mutually exclusive; passing both raises `TypeError`. A derived lens resolves an `as_of` pin against leaf data as it stood at the pin. `layer_id` exists only on base and materialised lenses.

### Writes and loading

```python
temp.append(0, 3600, 18.5)
temp.append_batch([(0, 3600, 18.5), (3600, 7200, 21.0)])
temp.append_array(starts, ends, values)        # parallel sequences, equal length
temp.append_frame(frame)                       # start, end, value columns; rename via start=/end=/value=
temp.copy_csv("readings.csv")                  # export in loadable CSV format
rows = temp.load(source)                       # returns the row count; one layer per source or batch
```

`load` accepts: a CSV path in `copy_csv` format; a pandas or polars-style frame (read through item access and `tolist()`/`to_list()`); a dict of `start`/`end`/`value` columns (names configurable); a NumPy structured array; an iterable of `(start, end, value)` triples; or a loader object with `__tau_batches__()` yielding batches (each batch may be any of the above, including a nested loader). `append_array` and `append_frame` convert through `tolist()` when available, so NumPy arrays, pandas objects and plain sequences all work without importing those libraries.

Per-lens settings: `temp.set_ttl(secs)` / `temp.unset_ttl()`, `temp.set_compact(threshold)` / `temp.unset_compact()`, `temp.drop()`.

### Transactions

```python
with engine.transaction():
    temp.append(0, 10, 1.0)
    temp.append(10, 20, 2.0)
# committed on success; an exception inside the block rolls back
```

`engine.begin()`, `engine.commit()` and `engine.rollback()` are the explicit form. Reads inside a transaction see only committed state; buffered writes become visible, transaction time included, at commit.

### ND lenses

Axis 0 is always valid time; the remaining axes filter the query (`create_lens_nd(name, dtype, ["time", "device", ...])`).

```python
grid.append_nd([([(0, 100), (0, 10)], 1.0)])
grid.at_nd([50, 5])
grid.range_nd(0, 100, [5])     # valid-time range with axes 1.. pinned at [5]
```

ND reads accept `as_of=`; `at_nd` also accepts `layer_id=` (same mutual-exclusion rule). ND lenses accept `set_ttl` keyed to axis 0.

### Exports

```python
arr = temp.to_numpy(0, 3600)     # structured array: start, end, value
frame = temp.to_frame(0, 3600)   # pandas DataFrame: start, end, value
x, y = temp.to_step(0, 3600)     # points for ax.step(x, y, where="post")
```

Bounds default to the full time axis; all three accept `as_of=`. NumPy dtype of `value` is inferred from non-null values; a `None` in a float column becomes NaN. Gaps in `to_step` insert one NaN so plotted lines break instead of interpolating. Exports import their library lazily on first call and raise `ImportError` if the matching extra is not installed.

### Persistence and WAL tuning

- `Tau.open_wal(path, compact_threshold=8)`: one `default` database in memory, durable through one WAL file. Several engines can open the same file at once: pick one core WAL path and treat every other engine as a replica that tails it. No server is involved.
- `Tau.open_disk(dir, compact_threshold=8, wal_fsync_each=True, wal_max_bytes=None)`: named databases under one directory, each with a manifest, SSTable run files and a WAL.
- `engine.backup(db_name, path)` writes a database to a WAL file; `engine.restore(db_name, path)` reads it back into a database called `db_name`, which must not already exist (a fresh `Tau()` already has `default`, so restore under a new name and then `use_database` it).
- WAL tuning at runtime: `engine.flush_wal()`, `engine.set_wal_fsync_each(on)`, `engine.set_wal_max_bytes(n)`.

### Introspection

- `temp.history(range=(0, 100))` returns `LayerInfo` records (`id`, `written_at`, `min_start`, `max_end`, `tau_count`) for base and materialised lenses; on a lazy derived lens it raises `TauError`. The optional range limits layers overlapping it.
- `temp.info()` (alias `temp.describe()`) returns `LensInfo`: `name`, `kind` (`"base"`, `"derived"` or `"materialised"`), `dtype`, `axes`, `ttl_secs`, `as_of`, `layers`, `stored_taus`, `first_written_at`, `last_written_at`, `valid_from`, `valid_to`, `segments`, `covered`, `null_segments`, and `stats`. Stats are per resolved segment, not duration-weighted: numeric carries count, missing, non-finite, min, max, mean, stddev and percentiles; str carries distinct count, most frequent value and length stats; bool carries true/false counts and fraction. ND lenses report `stats` as `None`. Live `info()` applies TTL; `info(as_of=...)` pins the view and bypasses TTL.
- `engine.info()` returns one `DatabaseInfo` (`name`, `active`, `lenses`) per database, sorted by name; `engine.database_info(name)` returns one by name.
- `lens.name` is the lens name.

### Clock, faults and errors

- `engine.set_fixed_clock_ms(ms)` pins transaction time; `engine.now_ms()` reads it; `engine.set_fixed_clock_ms(None)` restores the system clock.
- Fault injection for tests: `engine.arm_wal_write_failure(n)` makes the nth next WAL write fail; `engine.disarm_faults()` clears it.
- TTL is a live-read rule: live reads hide valid times before the cutoff, including through derived chains, while pinned reads (`as_of`, `layer_id`) and `history()` ignore TTL.
- Errors: `tau.TauError` for statement errors (unknown lens, type mismatch, invalid range, writes through derived lenses); `OSError` for storage failures; `TypeError`/`ValueError` for bad Python arguments.

## Rust API

```rust
use libtau::{Tau, Type};

let engine = Tau::in_memory();
let temp = engine.create_lens("temp", Type::Float)?;
temp.append(0, 3600, 18.5)?;
let fahrenheit = engine.derive("temp_f", temp.expr() * 1.8 + 32.0, None)?;
let value = fahrenheit.at(1800)?;
```

Constructors: `Tau::new()` (empty engine, no active database until one is created), `Tau::with_threshold(n)`, `Tau::in_memory()` (a `default` database created and active), `Tau::with_backend(backend, n)`, `Tau::open_wal(path)` and `Tau::open_wal_threshold(path, n)`, `Tau::open_disk(dir)` and `Tau::open_disk_options(dir, n, wal_fsync_each, wal_max_bytes)`. WAL constructors return `io::Result`. Handles borrow the engine: `create_lens` returns a `Lens<'a>`, so a handle cannot outlive its engine.

Reads use `at` and `at_as_of(t, as_of_ms)`; the clock pins with `engine.clock().set_fixed_now_ms(ms)` and clears with `clear_fixed()`. `flush_wal()`, `set_wal_fsync_each(bool)` and `set_wal_max_bytes(u64)` mirror the Python WAL controls. Lens creation, writes and reads return `Result`, so propagate with `?`. The rest of the surface (sweeps, transactions, ND axes, TTL, info) mirrors the Python API above.

## Pitfalls

- The distribution is `taudb`, the import name is `tau`. `import taudb` fails by design.
- Expressions are not booleans. `if temp > 25:` is a bug; filter with `range(..., where=temp > 25)` or evaluate a point value first.
- A failed batch writes nothing. Validate overlap and `start < end` before trusting partial data, or catch `TauError` knowing the layer was not stored.
- `history()` on a lazy derived lens raises `TauError` rather than returning an empty list. Use the leaf base lenses, or `xderive` when layer history is required.
- Slice steps other than `None` or `1` raise `TypeError`. Resample with expressions or `avg_over` windows instead.
- NumPy and pandas exports raise `ImportError` at call time if the extras are missing. Install `taudb[data]` up front if the project uses either library.

## References

- Quickstart and reference: https://tau.bxrne.com/quickstart/ and https://tau.bxrne.com/python/
- Runnable notebooks: https://github.com/bxrne/tau/tree/master/tutorials
- Source and issues: https://github.com/bxrne/tau
