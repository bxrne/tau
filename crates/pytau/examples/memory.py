"""In-memory Tau kernel: explore a CSV capture, leave nothing behind.

The kernel lives in this process only. No files are written.

Run from crates/pytau after `uv sync`:

    uv run python examples/memory.py
"""

import csv
from pathlib import Path

import tau

CSV = Path(__file__).with_name("readings.csv")

kernel = tau.Tau()
kernel.create_database("capture")
kernel.use_database("capture")
kernel.create_lens("cpu", "int")
kernel.create_lens("temp", "float")

with CSV.open(newline="") as f:
    for row in csv.DictReader(f):
        start, end = int(row["start"]), int(row["end"])
        kernel.append("cpu", start, end, int(row["cpu"]))
        kernel.append("temp", start, end, float(row["temp"]))

# Point lookups: the segment covering each timestamp.
for t in (90, 390, 690):
    cpu = kernel.at("cpu", t)
    temp = kernel.at("temp", t)
    print(f"AT {t:>3}s cpu={cpu} temp={temp}")

# Range sweep: (start, end, value) tuples for the hot window.
print("RANGE temp 300-600:", kernel.range("temp", 300, 600))

# Unknown lens raises TauError.
try:
    kernel.at("missing", 0)
except tau.TauError as err:
    print("TauError:", err)

print("SHOW DATABASES:", kernel.databases())
print("SHOW LENSES:", kernel.lenses())