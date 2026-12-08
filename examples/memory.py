"""In-memory Tau kernel: explore a CSV capture, leave nothing behind.

The kernel lives in this process only. No files are written.

Run from the repository root after `uv sync` in crates/pytau:

    uv run --project crates/pytau python examples/memory.py
"""

import csv
from pathlib import Path

import tau

CSV = Path(__file__).with_name("readings.csv")

kernel = tau.Tau()
kernel.create_database("capture")
kernel.use_database("capture")
cpu = kernel.create_lens("cpu", "int")
temp = kernel.create_lens("temp", "float")

with CSV.open(newline="") as f:
    for row in csv.DictReader(f):
        start, end = int(row["start"]), int(row["end"])
        cpu.append(start, end, int(row["cpu"]))
        temp.append(start, end, float(row["temp"]))

# Point lookups: the segment covering each timestamp.
for t in (90, 390, 690):
    print(f"AT {t:>3}s cpu={cpu.at(t)} temp={temp.at(t)}")

# Range sweep: (start, end, value) tuples for the hot window.
print("RANGE temp 300-600:", temp.range(300, 600))

# Unknown lens raises TauError.
try:
    kernel.lens("missing").at(0)
except tau.TauError as err:
    print("TauError:", err)

print("databases:", kernel.databases)
print("lenses:", kernel.lenses)
