+++
title = "Examples"
date = 2026-12-06
template = "page.html"
+++

Short, copy-pasteable examples for common workloads. Each one is shown in
Python and in Rust. Timestamps are opaque `i64` values. These examples use
seconds.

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
temp = engine.create_lens("temp_c", "float")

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
engine.create_lens("temp_c", Type::Float)?;
engine.append_batch("temp_c", vec![
    (0, 60, Value::Float(21.4)),
    (60, 120, Value::Float(21.9)),
    (120, 180, Value::Float(22.3)),
])?;
engine.append("temp_c", 0, 120, 22.9)?;
let at_30 = engine.at("temp_c", 30)?;
```

A rolling average and a TTL:

```python
temp_5m = engine.derive("temp_5m", tau.avg("temp_c", -300, 0))
temp.set_ttl(86400)
```

## Observability: metrics and rollups

Python:

```python
engine = tau.Tau()
p99 = engine.create_lens("http_p99_ms", "int")
errors = engine.create_lens("error_rate", "float")

p99.append_batch([(0, 60, 180), (60, 120, 240), (120, 180, 210)])
errors.append_batch([(0, 60, 0.002), (60, 120, 0.015), (120, 180, 0.004)])

print(p99.max(0, 180))               # 240
print(errors.avg(0, 180))            # time-weighted mean

burn = engine.xderive("burn", errors + p99, (0, 180))   # materialised
breaches = p99.range(0, 180, where=p99 > 200)
```

Rust:

```rust
use libtau::{Tau, Type, Value, lens};

let engine = Tau::in_memory();
engine.create_lens("http_p99_ms", Type::Int)?;
engine.append_batch("http_p99_ms", vec![
    (0, 60, Value::Int(180)),
    (60, 120, Value::Int(240)),
])?;
let max = engine.reduce("http_p99_ms", 0, 120, libtau::AggFunc::Max)?;
let breaches = engine.range("http_p99_ms", 0, 120).filter(lens("http_p99_ms") > 200).collect()?;
```

Late and out-of-order samples are first class. Just append them. The newest
write wins at any overlap, and `as_of` still reconstructs the earlier view.

## Backtesting: point-in-time correctness

`as_of` gives exactly what was known at a past instant. A strategy cannot see a
restated price.

Python:

```python
engine = tau.Tau()
px = engine.create_lens("px", "float")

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
engine.create_lens("px", Type::Float)?;
engine.clock().set_fixed_now_ms(1_000);
engine.append("px", 0, 3600, 100.0)?;
engine.clock().set_fixed_now_ms(2_000);
engine.append("px", 0, 3600, 100.4)?;
let traded_on = engine.at_as_of("px", 1800, 1_500)?;
engine.clock().clear_fixed();
```

## Multi-dimensional lenses

Axis 0 is valid time. The other axes filter.

Python:

```python
engine = tau.Tau()
quote = engine.create_lens_nd("quote", "float", ["time", "instrument", "venue"])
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
engine.create_lens_nd("quote", Type::Float, &["time", "instrument", "venue"])?;
engine.append_nd("quote", vec![
    (vec![(0, 3600), (1, 2), (10, 20)], Value::Float(100.0)),
])?;
let price = engine.at_nd("quote", &[1800, 1, 15], None)?;
```

## Persistence across a restart

```python
engine = tau.Tau.open_wal("tau.wal")
engine.create_lens("x", "int")
engine.append("x", 0, 10, 42)
del engine
reopened = tau.Tau.open_wal("tau.wal")
print(reopened.at("x", 5))          # 42
```

```rust
use libtau::Tau;

let engine = Tau::open_wal("tau.wal")?;
engine.create_lens("x", libtau::Type::Int)?;
engine.append("x", 0, 10, 42)?;
drop(engine);
let reopened = Tau::open_wal("tau.wal")?;
let value = reopened.at("x", 5)?;
```

## A deterministic test with an injected fault

Pin the clock and arm a WAL write failure. The failed write must leave the store
untouched.

```python
engine = tau.Tau.open_wal("tau.wal")
engine.set_fixed_clock_ms(1_000)
engine.create_lens("x", "int")
engine.arm_wal_write_failure(1)
try:
    engine.append("x", 0, 10, 1)
except tau.TauError as err:
    print("clean error:", err)
assert engine.at("x", 5) is None
```

```rust
use libtau::Tau;

let engine = Tau::open_wal("tau.wal")?;
engine.clock().set_fixed_now_ms(1_000);
engine.create_lens("x", libtau::Type::Int)?;
engine.faults().arm_wal_write_failure(1);
let failed = engine.append("x", 0, 10, 1).is_err();
let untouched = engine.at("x", 5)?.is_none();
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

## Cheatsheet

| Goal | Python | Rust |
|------|--------|------|
| Record a fact over `[s, e)` | `lens.append(s, e, v)` | `handle.append(s, e, v)?` |
| Atomic multi-fact batch | `lens.append_batch([(s, e, v)])` | `engine.append_batch(l, taus)?` |
| Correct history | append again | append again |
| Value now | `lens[t]` or `lens.at(t)` | `handle.at(t)?` |
| Value as of a past write | `lens.at(t, as_of=ts)` | `handle.at_as_of(t, ts)?` |
| Segments over a window | `lens[s:e]` or `lens.range(s, e)` | `handle.range(s, e).collect()?` |
| Filtered window | `lens.range(s, e, where=...)` | `engine.range(l, s, e).filter(e).collect()?` |
| Window aggregate | `lens.reduce(s, e, "avg")` | `handle.reduce(s, e, AggFunc::Avg)?` |
| Lazy transform | `engine.derive(n, expr)` | `engine.derive(n, expr, None)?` |
| Materialised transform | `engine.xderive(n, expr)` | `engine.xderive(n, expr, None)?` |
| Rolling window | `tau.avg(l, -300, 0)` | `libtau::avg(l, -300, 0)` |
| Audit provenance | `lens.history()` | `handle.history(None)?` |
| Retention | `lens.set_ttl(secs)` | `engine.set_ttl(l, secs)?` |
| Multi-dimensional lens | `create_lens_nd(...)` | `create_lens_nd(..., &axes)?` |
| Transactions | `with engine.transaction():` | `engine.transaction(|e| ...)?` |
