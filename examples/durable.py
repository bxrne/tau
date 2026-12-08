"""Durable Tau kernels: readings survive a restart.

Two durability modes:

- `open_wal`: one `default` database in memory, made durable by one WAL file.
- `open_disk`: a directory of per-database manifests, run files, and
  write-ahead logs.

Run from the repository root after `uv sync` in crates/pytau:

    uv run --project crates/pytau python examples/durable.py
"""

import csv
import shutil
from pathlib import Path

import tau

CSV = Path(__file__).with_name("readings.csv")
DATA = Path(__file__).with_name("durable-data")
WAL = Path(__file__).with_name("default.wal")


def readings():
    with CSV.open(newline="") as f:
        for row in csv.DictReader(f):
            yield int(row["start"]), int(row["end"]), float(row["temp"])


# Remove state from a previous run so the example is repeatable.
shutil.rmtree(DATA, ignore_errors=True)
WAL.unlink(missing_ok=True)

# Disk backend: each database gets <dir>/<name>.manifest, <name>.run.<id>,
# and <name>.wal. `CREATE DATABASE` on an existing manifest re-opens it, so a
# restart keeps both the schema and the appended layers.
kernel = tau.Tau.open_disk(str(DATA))
kernel.create_database("readings")
kernel.use_database("readings")
temp = kernel.create_lens("temp", "float")
for start, end, value in readings():
    temp.append(start, end, value)

del temp, kernel  # drop every handle, then the kernel closes its files

kernel = tau.Tau.open_disk(str(DATA))  # re-open the manifest
kernel.create_database("readings")  # re-open the manifest
kernel.use_database("readings")
temp = kernel.lens("temp")
print("disk  AT 90s after restart:", temp.at(90))
print("disk  RANGE 300-600:", temp.range(300, 600))
print("disk  files:", sorted(p.name for p in DATA.iterdir()))
del temp, kernel

# WAL kernel: a single `default` database, durable through one log file.
# Smaller footprint than the disk backend; good for one lens set.
kernel = tau.Tau.open_wal(str(WAL))
temp = kernel.create_lens("temp", "float")
for start, end, value in readings():
    temp.append(start, end, value)

del temp, kernel

kernel = tau.Tau.open_wal(str(WAL))  # replays the log on open
temp = kernel.lens("temp")
print("wal   AT 90s after replay:", temp.at(90))
print("wal   bytes:", WAL.stat().st_size)
