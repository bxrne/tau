+++
title = "Tutorial: Record a Correction and Query the Past"
date = 2026-12-06
template = "page.html"
+++

This tutorial records a time series, applies a correction, and queries both the
old and the new belief. It shows that compaction preserves every result.

The scenario: a temperature sensor was miscalibrated for its first hour. The
vendor sends a correction one hour later. You need to keep both the original
readings and the corrected ones, and query either.

Every step is shown in Python and in Rust. The unit is seconds.

## Step 1: create an engine and a lens

Python:

```python
import tau

engine = tau.Tau()
temp = engine.create_lens("temperature", float)
```

Rust:

```rust
use libtau::{Tau, Type};

let engine = Tau::in_memory();
let temp = engine.create_lens("temperature", Type::Float)?;
```

`Tau()` creates an in-memory engine with a `default` database. The lens is a
base handle: it accepts writes. The second argument is the dtype, and the
forms are interchangeable: `float`, `tau.DType.FLOAT`, `"float"` or
`numpy.float64` declare the same lens.

## Step 2: record the original readings

The sensor reported from hour 0 to hour 2.

Python:

```python
temp.append_batch([(0, 3600, 18.5), (3600, 7200, 21.0)])
print(temp.at(1800))     # 18.5
print(temp.at(5400))     # 21.0
print(temp.range(0, 7200))
print(temp.avg(0, 7200)) # 19.75, weighted by duration
```

Rust:

```rust
use libtau::{Tau, Type, Value};

let engine = Tau::in_memory();
let temp = engine.create_lens("temperature", Type::Float)?;
temp.append_batch(vec![(0, 3600, Value::Float(18.5)), (3600, 7200, Value::Float(21.0))])?;
let at_1800 = temp.at(1800)?;
let average = temp.avg(0, 7200)?;
```

## Step 3: apply a correction

The vendor confirms that the first hour read 1.5 low.

Python:

```python
temp.append(0, 3600, 20.0)
print(temp.at(1800))     # 20.0
print(temp.at(5400))     # 21.0, unchanged
```

Rust:

```rust
use libtau::{Tau, Type};
let engine = Tau::in_memory();
let temp = engine.create_lens("temperature", Type::Float)?;
temp.append(0, 3600, 20.0)?;
```

The second append is a new layer. It covers `[0, 3600)` and it is newer, so it
wins there. The interval `[3600, 7200)` is untouched, because the new layer does
not cover it. Tau never modified the first layer.

## Step 4: query the past

The engine stamps each layer with `written_at` from its clock. Pin the clock to
make the two writes distinct.

Python:

```python
engine.set_fixed_clock_ms(1_000)
temp.append(0, 3600, 18.5)
engine.set_fixed_clock_ms(2_000)
temp.append(0, 3600, 20.0)

print(temp.at(1800))                   # 20.0
print(temp.at(1800, as_of=1_500))      # 18.5, what the engine believed before the fix
print(temp.history())                 # [LayerInfo(...), LayerInfo(...)]
```

Rust:

```rust
use libtau::{Tau, Type};
let engine = Tau::in_memory();
let temp = engine.create_lens("temperature", Type::Float)?;
engine.clock().set_fixed_now_ms(1_000);
temp.append(0, 3600, 18.5)?;
engine.clock().set_fixed_now_ms(2_000);
temp.append(0, 3600, 20.0)?;

let now = temp.at(1800)?;
let past = temp.at_as_of(1800, 1_500)?;
engine.clock().clear_fixed();
```

The original reading is intact. A backtest as of `1_500` sees `18.5`, exactly
what was known then.

## Step 5: add a derived lens and a materialised lens

Python:

```python
fahrenheit = engine.derive("fahrenheit", temp * 9.0 / 5.0 + 32.0)
print(fahrenheit.at(1800))    # 68.0

smooth = engine.xderive("temp_smooth", temp.avg_over(-600, 0), (0, 7200))
print(smooth.at(3000))
```

Rust:

```rust
use libtau::{Tau, Type};
let engine = Tau::in_memory();
let temp = engine.create_lens("temperature", Type::Float)?;
let fahrenheit = engine.derive("fahrenheit", temp.expr() * 9.0 / 5.0 + 32.0, None)?;
let smooth = engine.xderive("temp_smooth", temp.avg_over(-600, 0), Some((0, 7200)))?;
```

A derived lens is lazy. Every query re-evaluates it against the latest
corrections. A materialised lens is computed once and refreshed when a source
changes.

## Step 6: batch a correction in a transaction

Python:

```python
with engine.transaction():
    temp.append(0, 1800, 20.1)
    temp.append(1800, 3600, 19.9)
```

Rust:

```rust
use libtau::{Tau, Type};
let engine = Tau::in_memory();
let temp = engine.create_lens("temperature", Type::Float)?;
engine.transaction(|_| {
    temp.append(0, 1800, 20.1)?;
    temp.append(1800, 3600, 19.9)
})?;
```

Both appends apply together or not at all. No reader sees a half-applied
transaction.

## Step 7: compaction

After many corrections a lens accumulates layers. When the count passes the
threshold (default 8) the engine compacts the stack inline. It runs within each
transaction-time generation and never merges generations. So corrections made
at different times stay as separate generations, and `as_of` and `history`
remain exact. Every `at`, `range`, `reduce`, `as_of` and `history` result is
the same before and after compaction. This is a property test invariant, not a
convention.

## Step 8: persist and reopen

Python:

```python
import tempfile
from pathlib import Path

with tempfile.TemporaryDirectory() as tmp:
    path = str(Path(tmp) / "tau.wal")
    engine = tau.Tau.open_wal(path)
    x = engine.create_lens("x", int)
    x.append(0, 10, 42)
    del x, engine
    reopened = tau.Tau.open_wal(path)
    print(reopened.lens("x").at(5))    # 42
```

Rust:

```rust
use libtau::Tau;
let path = std::env::temp_dir().join("tau-tutorial.wal");
let engine = Tau::open_wal(&path)?;
engine.create_lens("x", libtau::Type::Int)?.append(0, 10, 42)?;
drop(engine);
let reopened = Tau::open_wal(&path)?;
let value = reopened.lens("x").at(5)?;
```

The WAL replays on open, so the data survives a restart.

## Step 9: export to numpy and pandas

The series moves straight into the scientific Python stack. Numpy and pandas
import lazily on first use.

```python
frame = temp.to_frame()          # DataFrame: start, end, value
arr = temp.to_numpy()            # structured array: start, end, value
x, y = temp.to_step()            # ax.step(x, y, where="post")

# Bulk writes accept arrays, Series, DataFrames and plain sequences.
temp.append_array([7200, 10800], [10800, 14400], [20.4, 20.6])
```

`to_frame` and `append_frame` are inverses, so `other.append_frame(frame)`
rebuilds the same segments in another engine. A gap between segments becomes
one NaN in `to_step`, which breaks the plotted line. The full round trip,
including the matplotlib plot, is in `examples/interop.py`.

## What to read next

- [Python reference](/docs/pytau/): every method.
- [Overview](/docs/overview/): the data model in depth.
- [How it works](/docs/how-it-works/): compaction, WAL and concurrency.
- [Verification](/docs/testing/): the proofs and the property tests.
