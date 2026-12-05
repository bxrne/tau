+++
title = "Python Bindings (pytau)"
date = 2026-12-05
template = "page.html"
+++

`pytau` embeds Tau in Python. You run Tau inside another project. No separate server.

## Status

`pytau` exposes a native `pytau.Kernel`. The packaging builds with `maturin`. Use `uv`.

## Use uv

Use [`uv`](https://docs.astral.sh/uv/). It creates and manages the Python environment. It builds in an isolated env. No global Python is needed.

### Install

```sh
uv venv
uv pip install pytau
```

To install from a built wheel:

```sh
uv pip install dist/pytau-*.whl
```

`pytau` is not yet published to PyPI. Build the wheel first. See Build.

### Build from source

`pytau` uses the [`maturin`](https://www.maturin.rs/) backend. Build with `uvx`. No global `maturin` is needed.

```sh
uvx maturin build --release --out dist
```

Run this in `crates/pytau`. It produces a wheel in `dist`. `pyproject.toml` sets `module-name = "pytau"`. The `extension-module` feature is on for wheels. It is off for `cargo test`.

### Run your project

```sh
uv run python -c "import pytau; k = pytau.Kernel(); k.exec('CREATE DATABASE sensors')"
```

### Develop

```sh
uv run pytest
```

## API

`pytau.Kernel`. Statements are SQL strings. Keywords are uppercase. See `tauql`.

Constructors:

- `Kernel()`. In-memory.
- `Kernel.with_wal(path, key=None)`. Write-ahead log. `key` is an optional 32-byte secret.
- `Kernel.with_disk_backend(dir, compact_threshold=..., compression_level=..., wal_fsync_each=True)`. Disk-backed.

Execution. Returns a Python object. Parse errors raise `ValueError`. Statement errors raise `pytau.PytauError`.

- `exec(sql)`. Parse and run one statement.
- `exec_read(sql)`. Read-only. Mutating statements raise `pytau.PytauError`.
- `exec_as(sql, caller)`. Permission checks for `caller`.
- `exec_read_as(sql, caller)`. Read-only with permission checks.

`Output` mapping:

- `Output::Empty`. `None`.
- `Output::Value(None)`. `None`. `Output::Value(Some(v))`. The value.
- `Output::Range`. `list[(start, end, value)]`.
- `Output::Names`. `list[str]`.
- `Output::Grants`. `list[(user, list[(db, perm)])]`. `perm` is a `CRUDA` string.
- `Output::LayerHistory`. `list[dict]`. Keys `id`, `written_at`, `min_start`, `max_end`, `tau_count`.
- `Output::Status`. `list[(key, value)]`.

Value mapping. `int`, `float`, `str`, `bool`, `None` for Tau `Int`, `Float`, `Str`, `Bool`, `Null`.

Example:

```python
import pytau

k = pytau.Kernel()
k.exec("CREATE DATABASE sensors")
k.exec("USE DATABASE sensors")
k.exec("CREATE LENS temperature float")
k.exec("APPEND LENS temperature 0 100 1.5")
k.exec("AT LENS temperature 50")          # 1.5
k.exec("RANGE LENS temperature 0 100")    # [(0, 100, 1.5)]
```

## Example

A runnable example is `crates/pytau/examples/memory.py`. Build and install `pytau`. Run it.

```sh
uv run python crates/pytau/examples/memory.py
```

`crates/pytau/examples/durable.py` shows disk-backed and WAL-backed kernels that keep data across restarts, and `crates/pytau/examples/readings.csv` is the capture both examples ingest.
