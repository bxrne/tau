"""NumPy, pandas and matplotlib interoperability with the tau bindings.

Declares lenses with dtype objects and numpy dtypes, bulk-loads numpy
arrays and a pandas DataFrame, exports a structured array and a DataFrame,
round-trips a frame into a second engine, and builds step-plot points.
matplotlib is optional: when installed, the example writes a PNG to the
system temporary directory.

The clock is pinned so every transaction time below is deterministic.

Run from the repository root after `uv sync` in crates/pytau:

    uv run --project crates/pytau python examples/interop.py
"""

import tempfile
from pathlib import Path

import numpy as np
import pandas as pd

import tau

engine = tau.Tau()
engine.set_fixed_clock_ms(1_000)

# A dtype is required, but it has many equivalent forms: tau.DType.FLOAT,
# float, "float" or numpy.float64 all declare the same lens.
temp = engine.create_lens("temp", tau.DType.FLOAT)
print("dtype        tau.DType.FLOAT.name =", tau.DType.FLOAT.name)

# Bulk append from numpy arrays: parallel starts, ends and values land as
# one atomic layer. No Python loop per point.
temp.append_array(
    np.array([0, 3600, 7200]),
    np.array([3600, 7200, 10800]),
    np.array([18.5, 21.0, 19.25]),
)

# A correction loaded from a pandas DataFrame with custom column names.
corrections = pd.DataFrame({"lo": [3600], "hi": [7200], "reading": [21.5]})
temp.append_frame(corrections, start="lo", end="hi", value="reading")
print("corrected    temp at 5400          =", temp.at(5400))

# Numpy dtypes declare lenses too, including integer lenses.
count = engine.create_lens("count", np.int64)
count.append(0, 3600, 3)
print("numpy dtype  count at 1800         =", count.at(1800))

# Export to a numpy structured array. start and end are <i8; the value
# dtype follows the data. Bounds default to the full time axis.
arr = temp.to_numpy()
print("structured   dtype                 =", arr.dtype)
print("structured   values                =", arr["value"].tolist())

# Export to a pandas DataFrame with start, end and value columns.
frame = temp.to_frame(0, 10800)
print(frame)

# Round trip: the frame goes straight back into another engine.
replica = tau.Tau()
copy = replica.create_lens("temp_copy", float)
copy.append_frame(frame)
print("round trip   identical             =", copy[:] == temp[:])

# Step-plot points. A gap between segments would insert one NaN so the
# line breaks instead of interpolating.
x, y = temp.to_step()
print("step         points                =", list(zip(x, y)))

try:
    import matplotlib

    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
except ImportError:
    print("plot         matplotlib not installed; skipped")
else:
    out = Path(tempfile.gettempdir()) / "tau-interop.png"
    fig, ax = plt.subplots()
    ax.step(x, y, where="post")
    ax.set_xlabel("valid time (s)")
    ax.set_ylabel("temperature (C)")
    fig.savefig(out)
    print("plot         written to", out)
