"""Portfolio analytics on an embeddable bitemporal engine.

The valid-time axis is seconds since epoch (TTL cutoffs are wall-clock
seconds, so the axis must share that unit). Shows batched appends in a
transaction, a materialised portfolio value combining two lenses, a
materialised moving average over fresh writes, a corrected close with
point-in-time replay of what the desk believed at trade time, and TTL
hiding a stale tick while history keeps it.

The clock is pinned so every transaction time below is deterministic.

Run from the repository root after `uv sync` in crates/pytau:

    uv run --project crates/pytau python examples/finance.py
"""

import tau

OPEN = 34_200  # 09:30:00 as seconds since epoch
MS = 1_000

engine = tau.Tau()
engine.create_database("market")
engine.use_database("market")
aapl = engine.create_lens("aapl", "float")
msft = engine.create_lens("msft", "float")
desk = engine.create_lens("desk", "int")

engine.set_fixed_clock_ms(OPEN * MS)

# One morning of prices, appended atomically: all eight minutes land or
# none do.
prices = {
    "aapl": [184.40, 184.62, 184.55, 184.90, 185.10, 185.24, 185.02, 185.35],
    "msft": [412.10, 412.44, 412.30, 412.85, 413.02, 413.20, 412.96, 413.44],
}
with engine.transaction():
    for minute, value in enumerate(prices["aapl"]):
        aapl.append(OPEN + minute * 60, OPEN + (minute + 1) * 60, value)
    for minute, value in enumerate(prices["msft"]):
        msft.append(OPEN + minute * 60, OPEN + (minute + 1) * 60, value)

# The desk bought in at minute 3. Snapshot the belief at trade time.
believed_at_trade = engine.now_ms()

# A corrected close lands at minute 4: the tape was restated, not
# edited.
aapl.append(OPEN + 240, OPEN + 300, 184.80)  # was 185.10

print("now          aapl at 04:30  =", aapl.at(OPEN + 270))
print("as_of trade  aapl at 04:30  =", aapl.at(OPEN + 270, as_of=believed_at_trade))

# Materialised portfolio: 100 shares of AAPL plus 50 of MSFT, refreshed
# on every write, so reads never recompute the weighted sum.
portfolio = engine.xderive("portfolio", aapl * 100 + msft * 50)
print("materialised portfolio 04:30 =", portfolio.at(OPEN + 270))

# Materialised moving average of AAPL over the trailing 3 minutes,
# evaluated over fresh writes.
ma3 = engine.xderive("aapl_ma3", aapl.avg_over(-180, 0))
print("materialised aapl 3m mean at 07:30 =", ma3.at(OPEN + 450))

# Rolling aggregates over an explicit window work on the raw lens too.
print("reduce       msft max of the morning =", msft.max(OPEN, OPEN + 480))

# TTL hides a stale desk tick from live reads; history keeps every
# layer. The clock is pinned at 09:38: now_secs == OPEN + 480.
engine.set_fixed_clock_ms((OPEN + 480) * MS)
desk.append(OPEN - 400, OPEN - 399, 1)  # about eight minutes stale
desk.append(OPEN + 479, OPEN + 480, 2)  # one tick fresh
desk.set_ttl(60)
print("ttl          desk at the stale tick =", desk.at(OPEN - 400))
print("ttl          desk at the fresh tick =", desk.at(OPEN + 479))
print("history      desk layers:")
for info in desk.history():
    print(
        f"  layer {info.id} written_at={info.written_at}"
        f" covers [{info.min_start}, {info.max_end})"
    )
