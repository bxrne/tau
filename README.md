# Tau

[![CI](https://github.com/bxrne/tau/actions/workflows/ci.yml/badge.svg)](https://github.com/bxrne/tau/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/taudb)](https://pypi.org/project/taudb/)
[![crates.io](https://img.shields.io/crates/v/libtau)](https://crates.io/crates/libtau)

Tau is an embeddable bitemporal time-series engine for Rust and Python.
A fact is a value over a valid-time interval `[start, end)`. Tau also
records the transaction time when it learned the fact. Nothing is
overwritten. A correction is a new append. Any read can ask what the
engine believed at a past transaction time.

## Quick start

```sh
uv pip install taudb
```

```python
import tau

engine = tau.Tau()
temp = engine.create_lens("temp", float)

engine.set_fixed_clock_ms(1_000)
temp.append(0, 3600, 18.5)
engine.set_fixed_clock_ms(2_000)
temp.append(0, 3600, 20.0)              # correction: new layer, newest wins

print(temp.at(1800))                    # 20.0
print(temp.at(1800, as_of=1_500))       # 18.5, the earlier belief
print(temp.history())                   # both layers, transaction stamps included

fahrenheit = engine.derive("fahrenheit", temp * 1.8 + 32.0)
print(fahrenheit.at(1800, as_of=1_500)) # 65.3...: pinned leaves, same expression
engine.set_fixed_clock_ms(None)
```

In Rust the same loop is `Tau::in_memory()`, `create_lens`, `append` and
`at_as_of`:

```rust
use libtau::{Tau, Type, Value};

let engine = Tau::in_memory();
let temp = engine.create_lens("temp", Type::Float).unwrap();
temp.append(0, 3600, Value::Float(18.5)).unwrap();
assert_eq!(temp.at(1800).unwrap(), Some(Value::Float(18.5)));
```

The [quickstart](https://tau.bxrne.com/quickstart/) runs both languages
side by side.

## The model

- **Bitemporal.** Valid time says when a fact held. Transaction time says
  when Tau learned it. Point reads, ranges and aggregates accept `as_of`
  pins on base, derived and materialised lenses.
- **Layers.** Each append writes one immutable layer. When layers cover
  the same point the newest wins. Older layers stay queryable. Compaction
  works within one transaction-time generation and never merges
  generations. Pinned reads stay exact after compaction.
- **Expressions are values.** Operators on lenses and expressions build
  an `Expr` tree. Pass it to `derive` for a lazy lens, to `xderive` for a
  stored lens, or to `range(where=...)` as a filter. Rolling aggregates
  such as `avg_over` are expressions too. There is no query language.
- **Typed lenses.** A lens is a named series over valid time. Extra axes
  make it multi-dimensional. Base lenses store facts. Derived lenses
  evaluate at read time. Materialised lenses store their result and
  refresh when a source lens is written.
- **TTL.** Live reads hide valid times before the TTL cutoff. Axis 0
  carries the cutoff for multi-dimensional lenses too. Pinned reads and
  `history()` ignore TTL.

## Storage

Tau is embedded. There is no server.

- **In memory** by default. Good for tests and short-lived work.
- **WAL file** for single-file durability. Schema and data appends fsync
  before the store changes. Pick one core WAL file and point every
  engine at it. The rest are replicas. A sidecar flock serialises
  writers. Each engine replays the tail written by the others before
  it serves reads or writes. See
  [Distribution](https://tau.bxrne.com/concepts/distribution/). The
  optional `signing` feature adds hybrid Ed25519 and ML-DSA-65
  signatures with a hash chain, so a copied WAL verifies anywhere
  without trusting the transport.
- **Disk** backend with SSTable runs and per-database WAL files under
  one directory.

The Rust core is one crate with no runtime dependencies by default.
`libtau` uses only the standard library unless the `signing` feature
is on. Python `tau` ships as the `taudb` wheel.

## Python

Wheels cover CPython 3.10 and newer on Linux x86_64 and ARM, macOS x86_64
and ARM, and Windows x86_64. They are stable-ABI wheels. An sdist is the
fallback for other platforms. Building from sdist needs a Rust toolchain.

```sh
uv pip install taudb            # core only; no third-party imports
uv pip install "taudb[numpy]"   # numpy exports and dtype forms
uv pip install "taudb[pandas]"  # pandas frames
uv pip install "taudb[data]"    # both extras
```

Exports import numpy or pandas lazily on first use. Bulk writes through
`append_array` and `append_frame` need no imports.

`lens.load(source)` is the one ingestion entry point. It returns the row
count loaded.

```python
lens.load("readings.csv")        # CSV path, copy_csv format
lens.load(frame)                 # pandas or polars-style frame
lens.load({"start": s, "end": e, "value": v})
lens.load(structured_array)      # numpy structured array
lens.load((a, b, v) for a, b, v in rows)
```

Data loaders can implement the loader protocol instead. A loader yields
batches from `__tau_batches__()`. Each batch loads as one layer.

```python
class Loader:
    def __tau_batches__(self):
        yield [(0, 10, 1.5)]
        yield [(10, 20, 2.5)]

lens.load(Loader())
```

## Tutorials

Four notebooks with committed outputs cover the whole surface. Open
them on GitHub or read them in order.

| Notebook | Shows |
|---|---|
| [`01-getting-started.ipynb`](tutorials/01-getting-started.ipynb) | Engines, typed lenses, appends, point and range reads, restated readings, restart on disk |
| [`02-data-science.ipynb`](tutorials/02-data-science.ipynb) | Frame loads, as-of replay, derived and materialised features, filtered sweeps, numpy and pandas round trips |
| [`03-finance.ipynb`](tutorials/03-finance.ipynb) | Restated closes with desk-time replay, materialised portfolio value, rolling trend lenses, TTL expiry |
| [`04-info-and-summaries.ipynb`](tutorials/04-info-and-summaries.ipynb) | Lens `info()` and `describe()`, dtype-dynamic stats, pinned summaries, engine-wide summaries |

Setup commands live in [`tutorials/README.md`](tutorials/README.md). The
notebooks also render at [tau.bxrne.com/tutorials](https://tau.bxrne.com/tutorials/).

## Docs

- [Quickstart](https://tau.bxrne.com/quickstart/)
- [Overview](https://tau.bxrne.com/concepts/overview/): intervals, layers, lenses and the `as_of` support matrix
- [How it works](https://tau.bxrne.com/concepts/how-it-works/): storage, WAL, compaction, transactions, design decisions
- [Python reference](https://tau.bxrne.com/python/) and [Rust reference](https://tau.bxrne.com/rust/)

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo nextest run --workspace          # or: cargo test --workspace
verus --crate-type=lib crates/libtau/src/verus.rs

cd crates/pytau
uv sync && uv run maturin develop
uv run --no-sync pytest
uv run ruff check . && uv run ty check
```

`libtau` has one optional feature. `verus` compiles the formal
verification module `src/verus.rs` with its `vstd` dependency. Core
invariants are covered by Verus proofs and Hegel property tests.

## License

Apache-2.0.
