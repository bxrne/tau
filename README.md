# Tau

[![CI](https://github.com/bxrne/tau/actions/workflows/ci.yml/badge.svg)](https://github.com/bxrne/tau/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/taudb)](https://pypi.org/project/taudb/)
[![crates.io](https://img.shields.io/crates/v/libtau)](https://crates.io/crates/libtau)

Tau is an embeddable bitemporal time-series engine for Rust and Python. Every
fact keeps two times: the valid time when it was true, and the transaction time
when Tau learned it. A correction is a new append. Tau never overwrites data.
A query can replay exactly what the engine believed at any past moment.

The engine is one crate, `libtau`. The Python module `tau` (distributed as
`taudb`, in `crates/pytau`) wraps it. There is no server and no query language.
You call typed functions.

## Key features

- **Bitemporal:** valid time plus transaction time. Query data as of any point in time.
- **Corrections are appends:** the newest layer wins, and the old belief stays queryable.
- **Composable lenses:** base lenses store data, derived lenses evaluate lazily, materialised lenses refresh on write.
- **Embeddable:** zero runtime dependencies in the default Rust build.
- **Multi-dimensional:** a lens can have several axes, with valid time as axis 0.
- **Python interop:** dtype objects or numpy dtypes in, numpy arrays, pandas DataFrames and matplotlib step points out. No hard dependencies.
- **Verified:** Verus proofs and Hegel property tests enforce the core invariants.

## Python quick start

```sh
uv pip install taudb
```

```python
import tau

engine = tau.Tau()                 # in-memory engine with a default database
temp = engine.create_lens("temp", float)   # or tau.DType.FLOAT, "float", numpy.float64
temp.append(0, 3600, 18.5)

print(temp.at(1800))                # 18.5
print(temp.range(0, 3600))          # [(0, 3600, 18.5)]

temp.append(0, 3600, 20.0)          # a correction
print(temp.at(1800))                # 20.0
print(temp.at(1800, as_of=1))       # None: as_of predates both writes
```

### NumPy, pandas and matplotlib

Every lens moves data in and out of the scientific Python stack. The exports
import numpy or pandas lazily, so install only what you use.

```python
temp.append_array([0, 3600], [3600, 7200], [18.5, 21.0])   # arrays or Series
temp.append_frame(frame)                # DataFrame with start, end, value

arr = temp.to_numpy()                   # structured array: start, end, value
frame = temp.to_frame()                 # DataFrame: start, end, value
x, y = temp.to_step()                   # matplotlib: ax.step(x, y, where="post")
```

`examples/interop.py` runs the whole round trip, including an optional plot.

## Rust quick start

```rust
use libtau::{Tau, Type};

let engine = Tau::in_memory();
let temp = engine.create_lens("temp", Type::Float)?;
temp.append(0, 3600, 18.5)?;
let value = temp.at(1800)?;
```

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
uvx maturin build --release --out dist   # abi3 wheel, distribution taudb
```

## Cargo features

`libtau` has one optional feature:

- `verus`: compiles the formal verification module `src/verus.rs` with its `vstd` dependency.

## Docs

- [Quickstart](https://tau.bxrne.com/quickstart/)
- [Tutorial](https://tau.bxrne.com/tutorial/)
- [Overview](https://tau.bxrne.com/concepts/overview/)
- [How it works](https://tau.bxrne.com/concepts/how-it-works/)
- [Python Reference](https://tau.bxrne.com/python/)
- [Rust Reference](https://tau.bxrne.com/rust/)
- [Examples](https://tau.bxrne.com/examples/)

## License

Apache-2.0.
