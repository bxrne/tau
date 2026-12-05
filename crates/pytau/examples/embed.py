"""Embed Tau in Python with pytau.Kernel.

Build and install pytau first:

    uvx maturin build --release --out dist
    uv venv && uv pip install dist/pytau-*.whl

Run:

    uv run python examples/embed.py
"""

import pytau

# In-memory kernel. Use pytau.Kernel.with_wal(...) or
# pytau.Kernel.with_disk_backend(...) for durable storage.
kernel = pytau.Kernel()

# DDL and writes return None. TauQL keywords are uppercase.
kernel.exec("CREATE DATABASE sensors")
kernel.exec("USE DATABASE sensors")
kernel.exec("CREATE LENS temperature float")
kernel.exec("APPEND LENS temperature 0 100 1.5")
kernel.exec("APPEND LENS temperature 100 200 2.0")

# Point lookup. Returns a Python value or None.
at_50 = kernel.exec("AT LENS temperature 50")
print("AT temperature 50:", at_50)  # 1.5

# Range. Returns a list of (start, end, value) tuples.
segments = kernel.exec("RANGE LENS temperature 0 200")
print("RANGE temperature 0 200:", segments)  # [(0, 100, 1.5), (100, 200, 2.0)]

# Listings. SHOW returns a list of names.
print("SHOW DATABASES:", kernel.exec("SHOW DATABASES"))  # ['sensors']
print("SHOW LENSES:", kernel.exec("SHOW LENSES"))  # ['temperature']

# Read-only path. Mutating statements raise pytau.PytauError.
print("exec_read:", kernel.exec_read("AT LENS temperature 50"))

# Errors. Syntax raises ValueError. Statement errors raise pytau.PytauError.
try:
    kernel.exec("AT LENS missing 0")
except pytau.PytauError as err:
    print("PytauError:", err)

try:
    kernel.exec("this is not sql")
except ValueError as err:
    print("ValueError:", err)

# Durable storage. `key` is an optional 32-byte secret.
# disk = pytau.Kernel.with_disk_backend("data")
# disk.exec("CREATE DATABASE sensors")
# wal = pytau.Kernel.with_wal("sensors.wal")
