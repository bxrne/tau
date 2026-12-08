"""Weather station analytics on an embeddable bitemporal engine.

Shows corrections (a re-stated reading is a new layer, never an
overwrite), point-in-time replay with as_of, history(), a derived unit
conversion, materialised rolling extremes over a fully covered window,
and a filtered range sweep.

The clock is pinned so every transaction time below is deterministic.

Run from the repository root after `uv sync` in crates/pytau:

    uv run --project crates/pytau python examples/weather.py
"""

import tau

engine = tau.Tau()
engine.create_database("weather")
engine.use_database("weather")
temp_c = engine.create_lens("temp_c", "float")

# Pin the clock: every write below gets a known transaction time.
engine.set_fixed_clock_ms(1_000)

# Two days of hourly station readings, a smooth day cycle plus noise.
day = [
    7.1, 8.2, 9.4, 10.1, 11.8, 13.2, 15.0, 16.4,
    17.9, 19.3, 20.6, 21.4, 22.0, 21.6, 20.5, 18.8,
    16.9, 14.7, 12.5, 10.8, 9.6, 8.7, 8.0, 7.5,
]
for hour, value in enumerate(day + day):
    temp_c.append(hour * 3600, (hour + 1) * 3600, value)

# A correction: the day-1 01:00 reading was re-stated by the station.
# It is a new layer; the original belief is never overwritten.
believed_before = engine.now_ms()
temp_c.append(3600, 7200, 9.1)  # was 8.2
believed_after = engine.now_ms()

print("now          temp_c at day1 01:30 =", temp_c.at(4500))
print("as_of before temp_c at day1 01:30 =", temp_c.at(4500, as_of=believed_before))
print("as_of after  temp_c at day1 01:30 =", temp_c.at(4500, as_of=believed_after))

# Every belief is still there, layer by layer.
print("history      layers covering 01:00-02:00 on day 1:")
for info in temp_c.history(range=(3600, 7200)):
    print(
        f"  layer {info.id} written_at={info.written_at}"
        f" covers [{info.min_start}, {info.max_end})"
    )

# Derived lens: lazy Fahrenheit conversion. No data is copied, and the
# correction flows through because the expression is evaluated at read
# time.
temp_f = engine.derive("temp_f", temp_c * 9 / 5 + 32)
print("derived      temp_f at day1 01:30 =", temp_f.at(4500))
print("derived      temp_f at day2 01:30 =", temp_f.at(90000))

# Materialised lens: the rolling 24h extremes refresh on every write.
# Queried at day-2 noon, where the trailing 24h window is fully covered.
day_min = engine.xderive("day_min", temp_c.min_over(-86400, 0))
day_max = engine.xderive("day_max", temp_c.max_over(-86400, 0))
print("materialised day_min at day2 noon =", day_min.at(129600))
print("materialised day_max at day2 noon =", day_max.at(129600))

# Aggregations: full-day mean, and a range sweep filtered by expression.
print("reduce       mean over day 1      =", temp_c.avg(0, 86400))
print("range        day-1 hours above 15C =")
for start, end, value in temp_c.range(0, 86400, where=temp_c > 15.0):
    print(f"  [{start:>6}, {end:>6}) {value}")
