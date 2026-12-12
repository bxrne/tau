# Tau tutorials

Three Jupyter notebooks against the embeddable Tau engine, with outputs
committed so they render anywhere. Each notebook starts with the same setup
cell: flip `DURABLE = True`, restart the kernel and rerun from the top to put
that notebook's database on disk (`tau-demo-data/` next to the notebook)
instead of in memory.

## Setting up with uv

The tutorials are their own uv project. `[tool.uv.sources]` in
`pyproject.toml` resolves `taudb` to `crates/pytau` in this checkout, so
`uv sync` builds the Rust extension into `tutorials/.venv` with maturin.
No released wheel and no preinstalled Jupyter are involved. `.python-version`
pins CPython 3.14; uv downloads it on first sync if needed.

From the repository root:

```sh
uv sync --project tutorials
```

After editing Rust in `crates/pytau`, rebuild the extension into this
environment. A plain `uv sync` leaves an editable install unchecked, so
the notebooks keep the old binary:

```sh
uv sync --project tutorials --reinstall-package taudb
```

### VS Code

Open the repository root. `.vscode/settings.json` there sets the Python
interpreter to `tutorials/.venv/bin/python`, and `.vscode/extensions.json`
recommends the Python and Jupyter extensions. Open a notebook in
`tutorials/` and select the `.venv` kernel from the kernel picker (top
right of the notebook editor); VS Code offers it because it is the
workspace interpreter, and `ipykernel` is a dependency of this project.
Running cells then uses `tutorials/.venv` with no further setup.

Opening `tutorials/` as the workspace folder works too; the same settings
live in `tutorials/.vscode/`.

### Command line

Open the notebooks with JupyterLab:

```sh
uv run --project tutorials --with jupyterlab jupyter lab tutorials/
```

Re-execute in place:

```sh
uv run --project tutorials --with nbconvert jupyter nbconvert --to notebook --execute --inplace tutorials/01-getting-started.ipynb
uv run --project tutorials --with nbconvert jupyter nbconvert --to notebook --execute --inplace tutorials/02-data-science.ipynb
uv run --project tutorials --with nbconvert jupyter nbconvert --to notebook --execute --inplace tutorials/03-finance.ipynb
```

| Notebook | Shows |
|---|---|
| `01-getting-started.ipynb` | In-memory engine, typed lenses, appends, point lookups, range sweeps, restated readings, restart on disk |
| `02-data-science.ipynb` | Bulk frame loads, corrections with as-of replay, `history()`, derived and materialised features, filtered sweeps, frame round trips |
| `03-finance.ipynb` | A year of AAPL/MSFT daily closes from yfinance, atomic loads, a restated close with desk-time replay, materialised portfolio value, rebased performance, 20-day trend lenses, TTL expiry |

Every fact keeps its valid time and transaction time. Corrections are
appends, and derived or materialised lenses chain onto base lenses without
copying data.
