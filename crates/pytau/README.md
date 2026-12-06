# tau (Python bindings)

Python bindings to embed the Tau bitemporal time-series engine in a Python
process. The module is named `tau`. It is a typed wrapper over `libtau`.

```python
import tau

engine = tau.Tau()                    # in-memory engine with a default database
temp = engine.create_lens("temp", "float")
temp.append(0, 3600, 18.5)

print(temp[1800])                     # 18.5   (lens[t] is lens.at(t))
print(temp[0:3600])                   # [(0, 3600, 18.5)]

fahrenheit = engine.derive("fahrenheit", temp * 1.8 + 32.0)
print(fahrenheit.at(1800))            # 65.3

engine.range("temp", 0, 7200, where=temp > 18.0, limit=10)
```

Operations are direct API calls, not SQL strings. Statement errors raise
`tau.TauError`. Storage errors raise `OSError`. The full surface is in
`tau.pyi`.

## Build with uv

`tau` uses the `maturin` backend.

```sh
uv sync
uv run maturin develop     # build and install the extension
uv run pytest             # property tests (Hypothesis)
uv run ruff check .       # lint
uv run ty check           # type check
uvx maturin build --release --out dist   # build a wheel
```
