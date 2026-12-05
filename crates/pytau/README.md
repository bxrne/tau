# pytau

Python bindings to embed tau cleanly and run within another project.

```python
import pytau

k = pytau.Kernel()
k.exec("CREATE DATABASE sensors")
k.exec("USE DATABASE sensors")
k.exec("CREATE LENS temperature float")
k.exec("APPEND LENS temperature 0 100 1.5")
k.exec("AT LENS temperature 50")        # 1.5
k.exec("RANGE LENS temperature 0 100")  # [(0, 100, 1.5)]
```

`Kernel` wraps `libtau::Kernel`. Statements are SQL strings. `exec`, `exec_read`, `exec_as`, `exec_read_as`. `with_wal`, `with_disk_backend`. Parse errors raise `ValueError`. Statement errors raise `pytau.PytauError`. Output and value mapping in `docs/content/docs/pytau.md`.

## Build with uv

`pytau` uses the `maturin` backend.

```sh
uvx maturin build --release --out dist   # build wheel
uv venv && uv pip install dist/pytau-*.whl
```
