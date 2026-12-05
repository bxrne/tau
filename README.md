# Tau

## What it is

A bitemporal time-series database written in Rust with Python as the primary interface. Zero runtime dependencies. Embeddable via `libtau` or Python via `tau`.

The engine is a syscall-routing microkernel (`libtau`): embed it in a Rust process or use the Python `tau` module for direct access. Same engine either way.

## Quick Start

### Python

```bash
uv pip install tau
```

```python
import tau

# In-memory kernel
kernel = tau.Tau()
kernel.create_database("sensors")
kernel.create_lens("temp", "float")
kernel.append("temp", 0, 3600, 18.5)

# Point lookup
print(kernel.at("temp", 1800))

# Range scan
print(kernel.range("temp", 0, 3600))

# Unknown lens raises TauError
try:
    kernel.at("missing", 0)
except tau.TauError as e:
    print(f"Error: {e}")
```

### Rust

```rust
use libtau::{Tau, Type, Value, lens};

let e = Tau::in_memory();
e.create_lens("temp", Type::Float).unwrap();
e.append("temp", 0, 3600, 18.5).unwrap();
let val = e.at("temp", 1800).unwrap();
```

## Development

```bash
cargo fmt --check
cargo test -p libtau    # 138 tests pass
cargo test -p pytau     # Python bindings tests
```

## Docs

- [libtau API](https://tau.bxrne.com/docs/libtau/)
- [Python tau module](https://tau.bxrne.com/docs/tau/)
- Architecture: [how it works](https://tau.bxrne.com/docs/how-it-works/)

## License

Apache-2.0