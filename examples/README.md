# Tau examples

Runnable Python programs against the embeddable Tau engine. Each is
self-contained and writes nothing outside this folder except where noted.

Run from the repository root after `uv sync` in `crates/pytau`:

```sh
uv run --project crates/pytau python examples/<name>.py
```

| Example | Shows |
|---|---|
| `memory.py` | In-memory engine, CSV capture, point lookups, range sweeps |
| `durable.py` | Disk and WAL backends, restart and replay |
| `weather.py` | Corrections, `as_of` replay, `history()`, `derive`, `xderive`, filtered ranges |
| `finance.py` | Transactions, materialised portfolio math, moving averages, TTL |

`weather.py` and `finance.py` are the feature tours: every fact keeps its
valid time and transaction time, corrections are appends, and derived or
materialised lenses chain onto base lenses without copying data.
