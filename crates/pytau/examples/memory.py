"""In-memory Tau kernel: explore a CSV capture, leave nothing behind.

The kernel lives in this process only. No files are written.

Run from crates/pytau after `uv sync`:

    uv run python examples/memory.py
"""

import csv
from pathlib import Path

import pytau

CSV = Path(__file__).with_name("readings.csv")

kernel = pytau.Kernel()
kernel.exec("CREATE DATABASE capture")
kernel.exec("USE DATABASE capture")
kernel.exec("CREATE LENS cpu int")
kernel.exec("CREATE LENS temp float")

with CSV.open(newline="") as f:
    for row in csv.DictReader(f):
        start, end = int(row["start"]), int(row["end"])
        kernel.exec(f"APPEND LENS cpu {start} {end} {int(row['cpu'])}")
        kernel.exec(f"APPEND LENS temp {start} {end} {float(row['temp'])}")

# Point lookups: the segment covering each timestamp.
for t in (90, 390, 690):
    cpu = kernel.exec(f"AT LENS cpu {t}")
    temp = kernel.exec(f"AT LENS temp {t}")
    print(f"AT {t:>3}s cpu={cpu} temp={temp}")

# Range sweep: (start, end, value) tuples for the hot window.
print("RANGE temp 300-600:", kernel.exec("RANGE LENS temp 300 600"))

# Read-only path refuses mutations.
try:
    kernel.exec_read("APPEND LENS temp 0 1 99.0")
except pytau.PytauError as err:
    print("exec_read refused:", err)

# Statement errors are PytauError; parse errors are ValueError.
try:
    kernel.exec("AT LENS missing 0")
except pytau.PytauError as err:
    print("PytauError:", err)
try:
    kernel.exec("not sql")
except ValueError as err:
    print("parse error:", err)

print("SHOW DATABASES:", kernel.exec("SHOW DATABASES"))
print("SHOW LENSES:", kernel.exec("SHOW LENSES"))
