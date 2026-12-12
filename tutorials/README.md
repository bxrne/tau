# Tau tutorials

Four Jupyter notebooks against the embeddable Tau engine, with outputs
committed so they render anywhere. Each notebook starts with the same setup
cell: flip `DURABLE = True`, restart the kernel and rerun from the top to put
that notebook's database on disk (`tau-demo-data/` next to the notebook)
instead of in memory.

## Setting up with uv

No preinstalled Jupyter or editor kernel is needed. uv builds an ephemeral
environment for each command below, so nothing notebook-related lives in the
project environment.

Build the extension once, from the repository root:

```sh
uv sync --project crates/pytau
uv run --project crates/pytau maturin develop
```

Open the notebooks:

```sh
uv run --project crates/pytau --with jupyterlab jupyter lab tutorials/
```

Re-execute in place (the same form CI uses):

```sh
uv run --project crates/pytau --no-sync --with nbconvert --with ipykernel jupyter nbconvert --to notebook --execute --inplace tutorials/01-getting-started.ipynb
uv run --project crates/pytau --no-sync --with nbconvert --with ipykernel jupyter nbconvert --to notebook --execute --inplace tutorials/02-data-science.ipynb
uv run --project crates/pytau --no-sync --with nbconvert --with ipykernel jupyter nbconvert --to notebook --execute --inplace tutorials/03-finance.ipynb
uv run --project crates/pytau --no-sync --with nbconvert --with ipykernel jupyter nbconvert --to notebook --execute --inplace tutorials/04-info-and-summaries.ipynb
```

| Notebook | Shows |
|---|---|
| `01-getting-started.ipynb` | In-memory engine, typed lenses, appends, point lookups, range sweeps, restated readings, restart on disk |
| `02-data-science.ipynb` | Bulk frame loads, corrections with as-of replay, `history()`, derived and materialised features, filtered sweeps, frame round trips |
| `03-finance.ipynb` | A year of AAPL/MSFT daily closes from yfinance, atomic loads, a restated close with desk-time replay, materialised portfolio value, rebased performance, 20-day trend lenses, TTL expiry |
| `04-info-and-summaries.ipynb` | `info()` and `describe()` per lens, dtype-dynamic stats, pinned and TTL summaries, engine-wide database summaries |

Every fact keeps its valid time and transaction time. Corrections are
appends, and derived or materialised lenses chain onto base lenses without
copying data.
