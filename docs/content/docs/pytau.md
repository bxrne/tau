+++
title = "Python Bindings (tau)"
date = 2026-12-06
template = "page.html"
+++

`tau` embeds Tau in Python. You run Tau inside another project, with no
separate server. The module is a typed wrapper over `libtau`, written with
PyO3 and built with maturin.

## Install

The distribution is `taudb`. The import name is `tau`. Use
[`uv`](https://docs.astral.sh/uv/).

```sh
uv venv
uv pip install taudb
```

To install from a built wheel:

```sh
uv pip install dist/taudb-*.whl
```

Wheels are stable-ABI (`abi3`, CPython 3.10 and newer): one wheel per OS and
architecture. An sdist is published for other platforms.

## Build from source

`tau` uses the [`maturin`](https://www.maturin.rs/) backend. Run this in
`crates/pytau`:

```sh
uv sync
uv run maturin develop
```

`pyproject.toml` sets `module-name = "tau"`, so the wheel installs the
`tau` module while the distribution stays `taudb`. The
`extension-module` and `abi3` features are on for wheels and off for `cargo`
checks. After `maturin develop`, add `--no-sync` to `uv run` so that uv does
not replace the built extension.

## Quick start

```python
import tau

engine = tau.Tau()                 # in-memory engine with a default database
temp = engine.create_lens("temp", float)   # or tau.DType.FLOAT, "float", numpy.float64
temp.append(0, 3600, 18.5)

print(temp.at(1800))                # 18.5
print(temp[1800])                  # 18.5
print(temp[0:3600])                # [(0, 3600, 18.5)]

fahrenheit = engine.derive("fahrenheit", temp * 1.8 + 32.0)
print(fahrenheit.at(1800))         # 65.3
```

## Engines

| Constructor | Backing |
|-------------|---------|
| `Tau(compact_threshold=8)` | In memory, with a `default` database |
| `Tau.open_wal(path, compact_threshold=8)` | In memory plus one WAL file |
| `Tau.open_disk(dir, compact_threshold=8, wal_fsync_each=True, wal_max_bytes=None)` | SSTable runs plus a per-database WAL |

`Tau` is a context manager. `with tau.Tau() as engine:` flushes the WAL on exit.
A `Lens` holds its own reference to the engine, so it stays valid after the
Python `Tau` object is gone. There is no separate close call: dropping every
`Tau` and `Lens` releases the engine.

Properties: `active`, `databases`, `lenses`, `is_in_transaction`.

A `Lens` binds to the database that was active when it was created. Lens
operations always target that database, even after `use_database`, and the
caller's active cursor survives lens calls. libtau has no database-scoped
entry point, so the bindings re-select the lens database around each call. A
`use_database` racing inside that short window on another thread can still
interleave; single-database engines are race-free.

## Lenses

A `Lens` is a handle to one named lens.

```python
temp = engine.create_lens("temp", float)           # base
grid = engine.create_lens_nd("grid", int, ["time", "device"])
f = engine.derive("f", temp * 1.8 + 32.0)           # lazy
m = engine.xderive("m", temp * 2, (0, 100))         # materialised
same = engine["temp"]                               # by name
```

Lens methods: `name`, `expr`, `append`, `append_batch`, `append_array`,
`append_frame`, `append_nd`, `copy_csv`, `at`, `at_nd`, `range`, `range_nd`,
`to_numpy`, `to_frame`, `to_step`, `reduce`, `min`, `max`, `avg`, `sum`,
`count`, `min_over`, `max_over`, `avg_over`, `sum_over`, `count_over`,
`history`, `set_ttl`, `unset_ttl`, `set_compact`, `unset_compact`, `drop`.

Only a base lens accepts a write. A write through a derived lens raises
`tau.TauError`.

- `lens[t]` is `lens.at(t)`.
- `lens[a:b]` is `lens.range(a, b)`. A missing bound means the full time axis
  (`start` defaults to `i64::MIN`, `stop` to `i64::MAX`). A slice step other
  than `None` or `1` raises `TypeError`.

## Values and types

A value is `int`, `float`, `str`, `bool` or `None`. A base lens declares one
dtype through the required `dtype` argument. Accepted forms:

- `tau.DType.INT`, `tau.DType.FLOAT`, `tau.DType.STR`, `tau.DType.BOOL`.
- The builtin types `int`, `float`, `str`, `bool`.
- The names `"int"`, `"float"`, `"str"`, `"bool"`.
- Numpy dtypes, scalar types and dtype names, such as `numpy.float64`,
  `numpy.dtype("int64")` and `"float64"`. Numpy is imported lazily, only when
  another form does not match.

`DType` has a `name` property with the short lowercase tag. `None` is accepted
by every dtype. `bool` is checked before `int`, because Python `bool` is a
subclass of `int`. Numpy scalars (`numpy.int64`, `numpy.float64`,
`numpy.bool_`, `numpy.str_`) are accepted anywhere a value is accepted, and
results come back as ordinary Python scalars.

## Reads

```python
temp.at(1800)                         # value, or None
temp.at(1800, as_of=1_700_000_000_000)
temp.at(1800, layer_id=1)
```

`as_of` and `layer_id` are mutually exclusive. Passing both raises
`TypeError`.

```python
temp.at_nd([1800, 2], as_of=None)
temp.range(0, 3600)                    # [(start, end, value), ...]
temp.range(0, 3600, where=temp > 18, limit=10, offset=0)
temp.reduce(0, 3600, "avg")            # "min" "max" "avg" "sum" "count"
temp.history()                        # [LayerInfo, ...]
```

`LayerInfo` has `id`, `written_at`, `min_start`, `max_end` and `tau_count`.

## Writes

```python
temp.append(0, 3600, 18.5)
temp.append_batch([(0, 3600, 18.5), (3600, 7200, 21.0)])
temp.append_array([0, 3600], [3600, 7200], [18.5, 21.0])
temp.append_frame(frame)                            # start, end, value columns
grid.append_nd([([(0, 100), (0, 10)], 1.0)])
temp.copy_csv("readings.csv")
```

A batch is one atomic layer. The intervals must not overlap, and each must
have `start < end`. A violation writes nothing. `append_array` takes parallel
arrays of starts, ends and values of equal length. `append_frame` reads the
`start`, `end` and `value` columns of a dataframe; pass `start=`, `end=` or
`value=` to use other column names.

## NumPy, pandas and matplotlib

The core module has no third-party imports. Each export imports its library
lazily on first call, so install the library you use:

```sh
uv pip install numpy pandas matplotlib
```

```python
arr = temp.to_numpy()             # structured array: start, end, value
arr = temp.to_numpy(0, 3600)      # bounded
frame = temp.to_frame()           # DataFrame: start, end, value
x, y = temp.to_step()             # points for a step plot

import matplotlib.pyplot as plt
fig, ax = plt.subplots()
ax.step(x, y, where="post")
```

Bounds default to the full time axis. In `to_numpy`, `start` and `end` are
`<i8`; the `value` dtype is inferred from the non-null values (`<f8`, `<i8`,
`?` or object). A `None` in a float column becomes NaN; other columns with a
null, and empty or all-null exports, use object. In `to_step`, a gap between
segments inserts one NaN so the line breaks instead of interpolating across
the gap.

`append_array` and `append_frame` need no imports: they convert arguments
through `tolist()` when available, so numpy arrays, pandas Series, DataFrames
and plain sequences all work.

For a runnable version of every snippet here, including the plot, see
`examples/interop.py` in the repository.

## Expressions

`Expr` is a tree. `Lens` and `Expr` accept the operators `+ - * / %`, the
comparisons `== != < <= > >=`, the logical `&` and `|`, and unary `-` and `~`.
A number or string on either side becomes a literal.

```python
fahrenheit = temp * 1.8 + 32.0
hot = temp > 25.0
window = temp.avg_over(-600, 0)
both = (temp > 20.0) & (temp < 30.0)
```

A lens builds a rolling window with `min_over`, `max_over`, `avg_over`,
`sum_over` or `count_over`. Each takes `(rel_start, rel_end)` and covers
`[t + rel_start, t + rel_end)`.

## Transactions

```python
with engine.transaction():
    temp.append(0, 10, 1.0)
    temp.append(10, 20, 2.0)
# committed; an exception inside the block rolls back
```

You can also call `begin`, `commit` and `rollback` directly.

## Persistence

`Tau.open_wal` keeps one `default` database in memory and makes it durable
through one WAL file. `Tau.open_disk` gives each database a manifest, run files
and a WAL under one directory. `backup(db_name, path)` writes a database to a
WAL file, and `restore(db_name, path)` reads it back.

## Deterministic clock and fault injection

```python
engine.set_fixed_clock_ms(1_000)       # pin time
engine.now_ms()
engine.set_fixed_clock_ms(None)        # back to the system clock

engine.arm_wal_write_failure(1)        # the next WAL write fails
engine.disarm_faults()
```

## Errors

- `tau.TauError`: a statement error (unknown lens, type mismatch, invalid range, ...). Its message names the cause.
- `OSError`: a storage or file error.
- `ValueError` or `TypeError`: a bad argument from Python.

## Type stubs and checkers

The wheel ships `tau.pyi`. Check the package with:

```sh
uv run ruff check .
uv run ty check
```
