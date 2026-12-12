# tau (Python bindings)

Python bindings to embed the Tau bitemporal time-series engine in a Python
process. The distribution is `taudb` and the import name is `tau`. It is
a typed wrapper over `libtau`.

```python
import tau

engine = tau.Tau()                    # in-memory engine with a default database
temp = engine.create_lens("temp", float)
temp.append(0, 3600, 18.5)

print(temp[1800])                     # 18.5   (lens[t] is lens.at(t))
print(temp[0:3600])                   # [(0, 3600, 18.5)]

fahrenheit = engine.derive("fahrenheit", temp * 1.8 + 32.0)
print(fahrenheit.at(1800))            # 65.3

temp.range(0, 7200, where=temp > 18.0, limit=10)
```

Operations are direct API calls, not SQL strings. Statement errors raise
`tau.TauError`. Storage errors raise `OSError`. The full surface is in
`tau.pyi`.

## Dtypes

`create_lens(name, dtype)` requires a dtype. Pick the form that reads best;
they are equivalent:

```python
import numpy

engine.create_lens("a", tau.DType.FLOAT)
engine.create_lens("b", float)
engine.create_lens("c", "float")
engine.create_lens("d", numpy.float64)      # or numpy.dtype("float64")
```

The same forms work for `int`, `str` and `bool`, and for `create_lens_nd`.
`tau.DType` exposes `INT`, `FLOAT`, `STR` and `BOOL`, each with a `name`
property. Numpy is only imported when another form does not match.

## NumPy, pandas and matplotlib

The core module has no third-party imports. Exports import numpy or pandas
lazily on first call, so install what you use:

```sh
uv pip install "taudb[numpy]"      # numpy exports and dtype forms
uv pip install "taudb[pandas]"     # pandas frames
uv pip install "taudb[data]"       # both
uv pip install matplotlib          # only for to_step plots
```

```python
import numpy as np

# Bulk writes. Arrays, Series, DataFrames and plain sequences all work,
# because appends convert arguments through tolist().
temp.append_array(
    np.array([0, 3600]),
    np.array([3600, 7200]),
    np.array([18.5, 21.0]),
)
temp.append_frame(frame)                                # start, end, value
temp.append_frame(frame, start="lo", end="hi", value="reading")

# Exports. Bounds default to the full time axis.
arr = temp.to_numpy()             # structured array: start, end, value
arr = temp.to_numpy(0, 3600)      # bounded
frame = temp.to_frame()           # DataFrame: start, end, value
x, y = temp.to_step()             # step-plot points

import matplotlib.pyplot as plt
fig, ax = plt.subplots()
ax.step(x, y, where="post")
```

In `to_numpy`, `start` and `end` are `<i8`. The `value` dtype is inferred from
the non-null values (`<f8`, `<i8`, `?` or object); a `None` in a float column
becomes NaN. In `to_step`, a gap between segments inserts one NaN so the line
breaks. The data-science notebook in `tutorials/` runs the full round trip, including the plot.

The full API reference lives at
[tau.bxrne.com/docs/pytau](https://tau.bxrne.com/docs/pytau/).

Runnable feature tours live in `tutorials/` at the repository root as
Jupyter notebooks: `01-getting-started.ipynb`, `02-data-science.ipynb` and
`03-finance.ipynb`.

## Load any source

`lens.load(source)` is the one ingestion entry point. It returns the row
count loaded. Each source loads as one layer, except loader batches: each
yielded batch is one layer.

```python
lens.load("readings.csv")                       # CSV path, copy_csv format
lens.load(frame)                                # pandas or polars-style frame
lens.load(frame, start="lo", end="hi", value="v")
lens.load({"start": starts, "end": ends, "value": values})
lens.load(structured_array)                     # numpy structured array
lens.load((s, e, v) for s, e, v in rows)        # iterable of triples

class Loader:                                   # the loader protocol
    def __tau_batches__(self):
        yield [(0, 10, 1.5)]
        yield [(10, 20, 2.5)]

lens.load(Loader())
```

Frame-like sources are read through item access and `tolist()` or
`to_list()`. No array library is imported by `load` itself. The narrower
`append`, `append_batch`, `append_array`, `append_frame`, `append_nd` and
`copy_csv` methods stay for direct calls.

## Install

```sh
uv pip install taudb
uv pip install "taudb[data]"    # with numpy and pandas
```

Wheels are stable-ABI (`abi3`, CPython 3.10 and newer) for Linux x86_64 and
ARM, macOS x86_64 and ARM, and Windows x86_64. An sdist is published as the
fallback for other platforms. Building from sdist needs a Rust toolchain.

## Lens semantics

- A `Lens` binds to the database that was active when it was created. Its
  operations always target that database, even after `engine.use_database`.
  The caller's active database is preserved across lens calls.
- `lens[t]` is `lens.at(t)`.
- `lens[a:b]` is `lens.range(a, b)`. A missing bound means the full time axis
  (`start` defaults to `i64::MIN`, `stop` to `i64::MAX`). A slice step other
  than `None` or `1` raises `TypeError`.
- `lens.at(t, as_of=..., layer_id=...)` raises `TypeError`. The two arguments
  are mutually exclusive.

libtau resolves lens calls through the active-database cursor and has no
database-scoped entry point, so the bindings re-select the lens database
around each call. A `use_database` on another thread racing inside that short
window can still interleave. Engines with a single database are race-free.

## Build with uv

`taudb` uses the `maturin` backend.

```sh
uv sync
uv run maturin develop     # build and install the extension
uv run pytest              # property tests (Hypothesis)
uv run ruff check .        # lint
uv run ty check            # type check
uvx maturin build --release --out dist   # build an abi3 wheel
```

## Cargo features

- `abi3` (on for wheels): builds against the CPython 3.10 stable ABI, so one
  wheel covers every CPython 3.10 or newer.
- `extension-module`: links for a Python extension instead of a libpython
  host. Maturin enables it automatically.
