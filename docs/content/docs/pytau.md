+++
title = "Python Bindings (pytau)"
date = 2026-12-05
template = "page.html"
+++

`pytau` embeds Tau in Python. You run Tau inside another project. No separate server.

## Status

`pytau` is a packaging scaffold. The native module builds. No Python API is exposed yet.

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
uv run python -c "import pytau"
```

### Develop

```sh
uv run pytest
```

## API

No Python API yet.
