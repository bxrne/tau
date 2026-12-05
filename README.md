# Tau

## A bitemporal time-series database, embeddable in Python and Rust.

Tau is a fast, embeddable bitemporal time-series database written in Rust with Python bindings. It supports perfect time travel, composable calculations, and zero runtime dependencies.

### Key Features
- **Bitemporal**: Valid time + transaction time - query data as-of any point in time
- **Composable**: API-based operations (no SQL parser) - `tau.Tau` in Python, `libtau` in Rust
- **Embeddable**: Zero runtime deps - embed in any process
- **Time Travel**: Query data as-of any transaction time
- **Performance**: In-memory and disk-backed backends
- **Type Safety**: Strong typing with `int`, `float`, `str`, `bool` lens types

### Quick Start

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

# Point lookup - data at a specific time
print(kernel.at("temp", 1800))

# Range scan - all data in a time window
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

## Verification

Formal verification with Verus proves core temporal invariants:
- Every interval has start < end
- Non-overlapping intervals imply at most one covers any point
- Canonical layer structure with consistent min/max bounds

## Docs

- [libtau API](https://tau.bxrne.com/docs/libtau/)
- [Python tau module](https://tau.bxrne.com/docs/tau/)
- Architecture: [how it works](https://tau.bxrne.com/docs/how-it-works/)

## License

Apache-2.0
