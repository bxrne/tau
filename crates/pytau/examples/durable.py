"""Durable Tau kernels: readings survive a restart.

Two durability modes:

- `with_wal`: one `default` database in memory, made durable by one WAL file.
- `with_disk_backend`: a directory of per-database manifests, run files, and
  write-ahead logs.

Run from crates/pytau after `uv sync`:

    uv run python examples/durable.py
"""

import csv
import shutil
from pathlib import Path

import pytau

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
kernel = pytau.Kernel.with_disk_backend(str(DATA))
kernel.exec("CREATE DATABASE readings")
kernel.exec("USE DATABASE readings")
kernel.exec("CREATE LENS temp float")
for start, end, temp in readings():
    kernel.exec(f"APPEND LENS temp {start} {end} {temp}")

del kernel  # process exit: drop the kernel and close its files

kernel = pytau.Kernel.with_disk_backend(str(DATA))
kernel.exec("CREATE DATABASE readings")  # re-open the manifest
kernel.exec("USE DATABASE readings")
print("disk  AT 90s after restart:", kernel.exec("AT LENS temp 90"))
print("disk  RANGE 300-600:", kernel.exec("RANGE LENS temp 300 600"))
print("disk  files:", sorted(p.name for p in DATA.iterdir()))
del kernel

# WAL kernel: a single `default` database, durable through one log file.
# Smaller footprint than the disk backend; good for one lens set.
kernel = pytau.Kernel.with_wal(str(WAL))
kernel.exec("CREATE LENS temp float")
for start, end, temp in readings():
    kernel.exec(f"APPEND LENS temp {start} {end} {temp}")

del kernel

kernel = pytau.Kernel.with_wal(str(WAL))  # replays the log on open
print("wal   AT 90s after replay:", kernel.exec("AT LENS temp 90"))
print("wal   bytes:", WAL.stat().st_size)
