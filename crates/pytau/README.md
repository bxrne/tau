# tau (Python bindings)

Python bindings to embed the Tau bitemporal time-series engine in a Python
process. The distribution is `tau-engine` and the import name is `tau`. It is
a typed wrapper over `libtau`.

```python
import tau

engine = tau.Tau()                    # in-memory engine with a default database
temp = engine.create_lens("temp", "float")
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

Runnable feature tours live in `examples/` at the repository root:
`memory.py`, `durable.py`, `weather.py` and `finance.py`.

## Install

```sh
uv pip install tau-engine
```

Wheels are stable-ABI (`abi3`, CPython 3.9 and newer): one wheel per operating
system and architecture. An sdist is published for other platforms.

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

`tau-engine` uses the `maturin` backend.

```sh
uv sync
uv run maturin develop     # build and install the extension
uv run pytest              # property tests (Hypothesis)
uv run ruff check .        # lint
uv run ty check            # type check
uvx maturin build --release --out dist   # build an abi3 wheel
```

## Cargo features

- `abi3` (on for wheels): builds against the CPython 3.9 stable ABI, so one
  wheel covers every CPython 3.9 or newer.
- `extension-module`: links for a Python extension instead of a libpython
  host. Maturin enables it automatically.
- `jemalloc` (opt-in, off by default): registers `tikv-jemallocator` as the
  global allocator. Do not enable it for the wheel. jemalloc uses
  initial-exec TLS, which a `dlopen`ed extension cannot allocate on Linux;
  `import tau` then fails with
  `ImportError: cannot allocate memory in static TLS block`. Enable it only
  when linking this crate as an rlib into a host binary.
