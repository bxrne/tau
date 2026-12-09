+++
title = "Examples"
date = 2026-12-06
template = "page.html"
+++

Short, copy-pasteable examples for common workloads. Each one is shown in
Python and in Rust, except the Python-only interoperability section at the
end. Timestamps are opaque `i64` values. These examples use seconds.

For the full API see the [Python reference](/docs/pytau/) and the
[overview](/docs/overview/).

## IoT: sensor telemetry with corrections

A fleet reports readings. A device is recalibrated and its history is
restated. Nothing is overwritten, and you can still ask what you believed
before the fix.

Python:

```python
import tau

engine = tau.Tau()
engine.create_database("fleet")
engine.use_database("fleet")
temp = engine.create_lens("temp_c", float)

temp.append_batch([(0, 60, 21.4), (60, 120, 21.9), (120, 180, 22.3)])
temp.append(0, 120, 22.9)          # the recalibration correction

print(temp[30])                   # 22.9, the newest layer wins
print(temp.history())             # two layers
```

Rust:

```rust
use libtau::{Tau, Type, Value};

let engine = Tau::in_memory();
engine.create_database("fleet")?;
engine.use_database("fleet")?;
let temp = engine.create_lens("temp_c", Type::Float)?;
temp.append_batch(vec![
    (0, 60, Value::Float(21.4)),
    (60, 120, Value::Float(21.9)),
    (120, 180, Value::Float(22.3)),
])?;
temp.append(0, 120, 22.9)?;
let at_30 = temp.at(30)?;
```

A rolling average and a TTL:

```python
temp_5m = engine.derive("temp_5m", temp.avg_over(-300, 0))
temp.set_ttl(86400)
```

```rust
let temp_5m = engine.derive("temp_5m", temp.avg_over(-300, 0), None)?;
temp.set_ttl(86400)?;
```

## Observability: metrics and rollups

Python:

```python
engine = tau.Tau()
p99 = engine.create_lens("http_p99_ms", int)
errors = engine.create_lens("error_rate", float)

p99.append_batch([(0, 60, 180), (60, 120, 240), (120, 180, 210)])
errors.append_batch([(0, 60, 0.002), (60, 120, 0.015), (120, 180, 0.004)])

print(p99.max(0, 180))               # 240
print(errors.avg(0, 180))            # time-weighted mean

burn = engine.xderive("burn", errors + p99, (0, 180))   # materialised
breaches = p99.range(0, 180, where=p99 > 200)
```

Rust:

```rust
use libtau::{Tau, Type, Value};

let engine = Tau::in_memory();
let p99 = engine.create_lens("http_p99_ms", Type::Int)?;
p99.append_batch(vec![
    (0, 60, Value::Int(180)),
    (60, 120, Value::Int(240)),
])?;
let max = p99.max(0, 120)?;
let breaches = p99.range(0, 120).filter(p99.expr() > 200).collect()?;
```

Late and out-of-order samples are first class. Just append them. The newest
write wins at any overlap, and `as_of` still reconstructs the earlier view.

## Backtesting: point-in-time correctness

`as_of` gives exactly what was known at a past instant. A strategy cannot see a
restated price.

Python:

```python
engine = tau.Tau()
px = engine.create_lens("px", float)

engine.set_fixed_clock_ms(1_000)
px.append(0, 3600, 100.0)
engine.set_fixed_clock_ms(2_000)
px.append(0, 3600, 100.4)          # an exchange restatement

print(px[1800])                   # 100.4, the current view
print(px.at(1800, as_of=1_500))    # 100.0, what the strategy saw
```

Rust:

```rust
use libtau::{Tau, Type};

let engine = Tau::in_memory();
let px = engine.create_lens("px", Type::Float)?;
engine.clock().set_fixed_now_ms(1_000);
px.append(0, 3600, 100.0)?;
engine.clock().set_fixed_now_ms(2_000);
px.append(0, 3600, 100.4)?;
let traded_on = px.at_as_of(1800, 1_500)?;
engine.clock().clear_fixed();
```

## Multi-dimensional lenses

Axis 0 is valid time. The other axes filter.

Python:

```python
engine = tau.Tau()
quote = engine.create_lens_nd("quote", float, ["time", "instrument", "venue"])
quote.append_nd([
    ([(0, 3600), (1, 2), (10, 20)], 100.0),
    ([(0, 3600), (2, 3), (10, 20)], 250.5),
])
print(quote.at_nd([1800, 1, 15]))          # 100.0
print(quote.range_nd(0, 3600, [2, 15]))    # the tape of instrument 2
```

Rust:

```rust
use libtau::{Tau, Type, Value};

let engine = Tau::in_memory();
let quote = engine.create_lens_nd("quote", Type::Float, &["time", "instrument", "venue"])?;
quote.append_nd(vec![
    (vec![(0, 3600), (1, 2), (10, 20)], Value::Float(100.0)),
])?;
let price = quote.at_nd(&[1800, 1, 15], None)?;
```

## Persistence across a restart

```python
engine = tau.Tau.open_wal("tau.wal")
x = engine.create_lens("x", int)
x.append(0, 10, 42)
del x, engine
reopened = tau.Tau.open_wal("tau.wal")
print(reopened.lens("x").at(5))          # 42
```

```rust
use libtau::Tau;

let engine = Tau::open_wal("tau.wal")?;
engine.create_lens("x", libtau::Type::Int)?.append(0, 10, 42)?;
drop(engine);
let reopened = Tau::open_wal("tau.wal")?;
let value = reopened.lens("x").at(5)?;
```

## A deterministic test with an injected fault

Pin the clock and arm a WAL write failure. The failed write must leave the store
untouched.

```python
engine = tau.Tau.open_wal("tau.wal")
engine.set_fixed_clock_ms(1_000)
x = engine.create_lens("x", int)
engine.arm_wal_write_failure(1)
try:
    x.append(0, 10, 1)
except tau.TauError as err:
    print("clean error:", err)
assert x.at(5) is None
```

```rust
use libtau::Tau;

let engine = Tau::open_wal("tau.wal")?;
engine.clock().set_fixed_now_ms(1_000);
let x = engine.create_lens("x", libtau::Type::Int)?;
engine.faults().arm_wal_write_failure(1);
let failed = x.append(0, 10, 1).is_err();
let untouched = x.at(5)?.is_none();
```

## Backup and restore

```python
engine.backup("default", "backup.wal")
other = tau.Tau()
other.restore("copy", "backup.wal")
other.use_database("copy")
```

```rust
let engine = Tau::in_memory();
engine.backup("default", "backup.wal")?;
let other = Tau::new();
other.restore("copy", "backup.wal")?;
other.use_database("copy")?;
```

## NumPy, pandas and matplotlib

Python only. The core module has no third-party imports; numpy and pandas
import lazily on first use. Install what you need:

```sh
uv pip install numpy pandas matplotlib
```

A dtype is required at creation, and the forms are interchangeable:

```python
import numpy as np
import pandas as pd
import tau

engine = tau.Tau()
a = engine.create_lens("a", tau.DType.FLOAT)
b = engine.create_lens("b", float)
c = engine.create_lens("c", "float")
d = engine.create_lens("d", np.float64)      # or np.dtype("float64")
count = engine.create_lens("count", np.int64)
```

Bulk-load numpy arrays as one atomic layer, then correct from a DataFrame
with custom column names:

```python
temp = engine.create_lens("temp", tau.DType.FLOAT)
temp.append_array(
    np.array([0, 3600, 7200]),
    np.array([3600, 7200, 10800]),
    np.array([18.5, 21.0, 19.25]),
)

corrections = pd.DataFrame({"lo": [3600], "hi": [7200], "reading": [21.5]})
temp.append_frame(corrections, start="lo", end="hi", value="reading")
print(temp.at(5400))          # 21.5
```

Export a structured array or a DataFrame. Bounds default to the full time
axis:

```python
arr = temp.to_numpy()
print(arr.dtype)              # [('start', '<i8'), ('end', '<i8'), ('value', '<f8')]
print(arr["value"].tolist())  # [18.5, 21.5, 19.25]

frame = temp.to_frame(0, 10800)
#    start    end  value
# 0      0   3600  18.50
# 1   3600   7200  21.50
# 2   7200  10800  19.25
```

`to_frame` and `append_frame` are inverses, so a frame rebuilds the same
segments in another engine:

```python
replica = tau.Tau()
copy = replica.create_lens("temp_copy", float)
copy.append_frame(frame)
assert copy[:] == temp[:]
```

For matplotlib, take step points and plot them. A gap between segments
inserts one NaN, so the line breaks instead of interpolating:

```python
import matplotlib.pyplot as plt

x, y = temp.to_step()
fig, ax = plt.subplots()
ax.step(x, y, where="post")
```

The whole round trip, including the plot, runs as `examples/interop.py` in
the repository.

## Cheatsheet

| Goal | Python | Rust |
|------|--------|------|
| Declare a lens | `engine.create_lens("x", float)` | `engine.create_lens("x", Type::Float)?` |
| Record a fact over `[s, e)` | `lens.append(s, e, v)` | `handle.append(s, e, v)?` |
| Atomic multi-fact batch | `lens.append_batch([(s, e, v)])` | `handle.append_batch(taus)?` |
| Append arrays | `lens.append_array(starts, ends, values)` | `handle.append_batch(taus)?` |
| Append a DataFrame | `lens.append_frame(df)` | n/a |
| Export to numpy | `lens.to_numpy()` | n/a |
| Export to pandas | `lens.to_frame()` | n/a |
| Step-plot points | `lens.to_step()` | n/a |
| Correct history | append again | append again |
| Value now | `lens[t]` or `lens.at(t)` | `handle.at(t)?` |
| Value as of a past write | `lens.at(t, as_of=ts)` | `handle.at_as_of(t, ts)?` |
| Segments over a window | `lens[s:e]` or `lens.range(s, e)` | `handle.range(s, e).collect()?` |
| Filtered window | `lens.range(s, e, where=...)` | `handle.range(s, e).filter(e).collect()?` |
| Window aggregate | `lens.reduce(s, e, "avg")` | `handle.reduce(s, e, AggFunc::Avg)?` |
| Lazy transform | `engine.derive(n, expr)` | `engine.derive(n, expr, None)?` |
| Materialised transform | `engine.xderive(n, expr)` | `engine.xderive(n, expr, None)?` |
| Rolling window | `lens.avg_over(-300, 0)` | `handle.avg_over(-300, 0)` |
| Audit provenance | `lens.history()` | `handle.history(None)?` |
| Retention | `lens.set_ttl(secs)` | `handle.set_ttl(secs)?` |
| Multi-dimensional lens | `create_lens_nd(...)` | `create_lens_nd(..., &axes)?` |
| Transactions | `with engine.transaction():` | `engine.transaction(|e| ...)?` |
