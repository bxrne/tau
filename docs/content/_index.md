+++
title = "Tau"
sort_by = "date"
paginate_by = 10
template = "index.html"
page_template = "page.html"
+++

<p class="hero__lede">Tau is an <b>embeddable bitemporal</b> time-series engine for Rust and Python. Every fact keeps <span class="t-valid">when it was true</span> and <span class="t-tx">when you learned it</span>. Corrections are appends, so nothing is ever overwritten. A query can replay exactly what the engine believed at any past moment, and a backtest cannot see a restated price. Compose <b>lenses</b> to transform, aggregate or materialise signals over the same data, lazily or eagerly.</p>

<p class="hero__links"><a href="#quickstart">Quickstart</a> · <a href="/docs/examples/">Examples</a> · <a href="/docs/pytau/">Python API</a> · <a href="https://github.com/bxrne/tau">GitHub</a></p>

<div class="stack" role="img" aria-label="Two appended layers for the lens px over the same valid-time interval. The newer layer answers at with 100.0; at as of day one answers from the older layer with 100.4.">
  <div class="stack__head"><span class="t-valid">valid time →</span><span class="t-tx">written_at ↓</span></div>
  <div class="stack__lanes">
    <div class="stack__lane">
      <span class="stack__gen t-tx">day 1</span>
      <span class="stack__bar stack__bar--old">px.append(0, 3600, 100.4)<em>the 09:00 bar prints</em></span>
    </div>
    <div class="stack__lane">
      <span class="stack__gen t-tx">day 2</span>
      <span class="stack__bar stack__bar--new">px.append(0, 3600, 100.0)<em>the exchange restates it</em></span>
    </div>
    <span class="stack__probe" aria-hidden="true"><i>t&nbsp;=&nbsp;1800</i></span>
  </div>
  <div class="stack__queries">
    <span class="q q--now"><span class="q__prompt">τ:</span> px[1800] <span class="q__arrow">→</span> <b>100.0</b><span class="q__note">today's truth · newest layer wins</span></span>
    <span class="q q--asof"><span class="q__prompt">τ:</span> px.at(1800, as_of=day_1) <span class="q__arrow">→</span> <b class="t-tx">100.4</b><span class="q__note">what you actually traded on</span></span>
  </div>
</div>

<p class="stack__cap">One question, two honest answers. The restated value never deletes the original. It stacks on top, the newest layer wins, and both clocks stay queryable forever. No look-ahead bias. No lost corrections. No mutable state.</p>

## Why two times

Most time-series stores have one axis of time and mutate in place. A restated price overwrites the original, and a backtest silently cheats. Tau keeps both axes and mutates nothing.

<div class="axes">
<div class="axes--valid">
<h4>Valid time</h4>
<p>When a fact was true in the world: the half-open interval <code>[start, end)</code> that <code>at</code>, <code>range</code> and <code>reduce</code> query.</p>
</div>
<div class="axes--tx">
<h4>Transaction time</h4>
<p>When Tau learned it: stamped on every append, rewound with <code>at_as_of</code>, and audited with <code>history</code>.</p>
</div>
</div>

## What that buys you

<ul class="pillars">
<li><b>Corrections are appends.</b> <span>Restatements, corporate actions, recalibrated feeds: the newest layer wins at any overlap, and the belief it replaced stays queryable forever.</span></li>
<li><b>Point-in-time backtesting.</b> <span><code>at_as_of(lens, t, trade_day)</code> gives exactly the price your strategy saw. No look-ahead bias.</span></li>
<li><b>Composable lenses.</b> <span><code>derive</code> for lazy re-evaluation against the latest corrections. <code>xderive</code> for materialised signals that refresh on write. Compose a spread, a rolling stat or a risk metric over the same base lens.</span></li>
<li><b>Multi-dimensional lenses.</b> <span>Declare extra axes such as instrument or venue. A tau is then a box with one coordinate per axis, and you query one coordinate per axis or sweep time with the rest fixed.</span></li>
<li><b>Embeddable.</b> <span>One library with zero runtime dependencies in the default Rust build. Use <code>libtau</code> from Rust or <code>tau</code> from Python. There is no server.</span></li>
<li><b>Plays well with Python.</b> <span>Declare a lens with <code>float</code>, <code>tau.DType.FLOAT</code> or a numpy dtype. Bulk-load numpy arrays and pandas DataFrames, and export structured arrays, DataFrames or matplotlib step points. Numpy and pandas import lazily, so nothing extra is required.</span></li>
<li><b>Proven correct.</b> <span>Compaction preserves every <code>at</code>, <code>range</code>, <code>reduce</code>, <code>as_of</code> and <code>history</code> result. Verus proofs and Hegel property tests enforce the core invariants on every build.</span></li>
</ul>

<div class="chips">
<a class="chip" href="/docs/examples/"><b>Examples</b> · Python and Rust</a>
<a class="chip" href="/docs/pytau/"><b>Python</b> · the full API</a>
<a class="chip" href="/docs/testing/"><b>Verification</b> · proofs and properties</a>
</div>

## Quickstart

Python, with <code>uv</code>:

```bash
uv pip install taudb
```

```python
import tau

engine = tau.Tau()
temp = engine.create_lens("temp", float)   # or tau.DType.FLOAT, "float", numpy.float64
temp.append(0, 3600, 18.5)

print(temp[1800])                # 18.5
print(temp[0:3600])              # [(0, 3600, 18.5)]

temp.append(0, 3600, 20.0)       # a correction
print(temp[1800])                # 20.0
```

Rust, with <code>cargo</code>:

```bash
cargo add libtau
```

```rust
use libtau::{Tau, Type};

let engine = Tau::in_memory();
let temp = engine.create_lens("temp", Type::Float)?;
temp.append(0, 3600, 18.5)?;
let value = temp.at(1800)?;
```

## Where next

- [Overview](/docs/overview/): the data model, layers, lenses and compaction.
- [How it works](/docs/how-it-works/): storage, the WAL and design decisions.
- [Python](/docs/pytau/): every method of the `tau` module.
- [Tutorial](/docs/tutorial/): a full correction-and-audit story.
- [Examples](/docs/examples/): copy-pasteable snippets.
- [Verification](/docs/testing/): Verus proofs and Hegel property tests.

<em class="colophon">Open source under the <a href="https://github.com/bxrne/tau/blob/master/LICENSE">Apache 2.0 license</a>. Correctness is enforced by Verus proofs and Hegel property tests. See <a href="/docs/testing/">Verification</a>.</em>
