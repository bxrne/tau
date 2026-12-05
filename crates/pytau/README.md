# tau (Python bindings)

Python bindings to embed tau cleanly and run within another project.

```python
import tau

k = tau.Tau()
k.create_database("sensors")
k.create_lens("temp", "float")
k.append("temp", 0, 100, 1.5)
print(k.at("temp", 50))       # 1.5
print(k.range("temp", 0, 100))  # [(0, 100, 1.5)]
```

Operations are direct API calls, not SQL strings. Statement errors raise `tau.TauError`. Output and value mapping are in `tau.pyi`.

## Build with uv

`tau` uses the `maturin` backend.

```sh
uvx maturin build --release --out dist   # build wheel
uv venv && uv pip install dist/tau-*.whl
```
