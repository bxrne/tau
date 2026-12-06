"""Property tests for the tau Python bindings.

Every test draws random inputs with Hypothesis and checks an invariant.
"""

import math
import tempfile
from pathlib import Path

import hypothesis.strategies as st
from hypothesis import given, settings

import tau

I64 = st.integers(min_value=-(2**63), max_value=2**63 - 1)

SCALARS = st.one_of(
    I64,
    st.floats(allow_nan=False, allow_infinity=False),
    st.text(max_size=16),
    st.booleans(),
    st.none(),
)

INTERVALS = st.lists(
    st.tuples(
        st.integers(min_value=-1000, max_value=1000),
        st.integers(min_value=1, max_value=100),
        st.integers(min_value=-100, max_value=100),
    ),
    max_size=8,
)


def non_overlapping(rows):
    """Keep a prefix of rows whose intervals do not overlap."""
    out = []
    cursor = None
    for start, width, value in rows:
        s = start if cursor is None else max(start, cursor)
        e = s + width
        out.append((s, e, value))
        cursor = e
    return out


def reference(rows, probe):
    for s, e, v in reversed(rows):
        if s <= probe < e:
            return v
    return None


@settings(deadline=None, max_examples=50)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_append_then_at_matches_reference(rows, probe):
    engine = tau.Tau()
    engine.create_lens("x", "int")
    data = non_overlapping(rows)
    for s, e, v in data:
        engine.append("x", s, e, v)
    assert engine.at("x", probe) == reference(data, probe)


@settings(deadline=None, max_examples=50)
@given(value=SCALARS)
def test_scalar_round_trips(value):
    engine = tau.Tau()
    if value is None:
        engine.create_lens("v", "int")
    elif isinstance(value, bool):
        engine.create_lens("v", "bool")
    elif isinstance(value, int):
        engine.create_lens("v", "int")
    elif isinstance(value, float):
        engine.create_lens("v", "float")
    else:
        engine.create_lens("v", "str")
    engine.append("v", 0, 10, value)
    got = engine.at("v", 5)
    if value is None:
        assert got is None
    elif isinstance(value, float):
        assert isinstance(got, (int, float))
        assert math.isclose(got, value)
    else:
        assert got == value


@settings(deadline=None, max_examples=30)
@given(b=st.booleans())
def test_bool_is_not_int(b):
    engine = tau.Tau()
    engine.create_lens("flag", "bool")
    engine.append("flag", 0, 10, b)
    assert engine.at("flag", 5) is b


@settings(deadline=None, max_examples=50)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_correction_and_as_of(rows, probe):
    engine = tau.Tau()
    engine.create_lens("px", "int")
    data = non_overlapping(rows)
    if not data:
        return
    engine.set_fixed_clock_ms(1_000)
    for s, e, v in data:
        engine.append("px", s, e, v)
    engine.set_fixed_clock_ms(2_000)
    s, e, _ = data[0]
    engine.append("px", s, e, 999)
    assert engine.at_as_of("px", probe, 1_500) == reference(data, probe)
    assert engine.at("px", probe) == reference(data + [(s, e, 999)], probe)
    engine.set_fixed_clock_ms(None)


@settings(deadline=None, max_examples=30)
@given(rows=INTERVALS)
def test_range_matches_point_lookups(rows):
    engine = tau.Tau()
    engine.create_lens("x", "int")
    data = non_overlapping(rows)
    for s, e, v in data:
        engine.append("x", s, e, v)
    segments = engine.range("x", 0, 100)
    for s, e, v in segments:
        assert 0 <= s < e <= 100
        assert engine.at("x", s) == v


@settings(deadline=None, max_examples=30)
@given(rows=INTERVALS)
def test_lens_indexing_matches_methods(rows):
    engine = tau.Tau()
    lens = engine.create_lens("x", "int")
    data = non_overlapping(rows)
    for s, e, v in data:
        lens.append(s, e, v)
    for probe in (0, 10, 50):
        assert lens[probe] == lens.at(probe)
    assert lens[0:100] == lens.range(0, 100)


@settings(deadline=None, max_examples=30)
@given(a=I64, b=st.integers(min_value=1, max_value=100))
def test_derived_equals_materialised(a, b):
    engine = tau.Tau()
    engine.create_lens("src", "int")
    engine.append("src", 0, 10, a)
    engine.derive("lazy", engine["src"] * 2)
    engine.xderive("eager", engine["src"] * 2, (0, 10))
    for t in range(10):
        assert engine.at("lazy", t) == engine.at("eager", t)


@settings(deadline=None, max_examples=30)
@given(rows=INTERVALS, commit=st.booleans())
def test_transaction_commits_all_or_nothing(rows, commit):
    engine = tau.Tau()
    engine.create_lens("x", "int")
    data = non_overlapping(rows)
    if not data:
        return
    try:
        with engine.transaction():
            for s, e, v in data:
                engine.append("x", s, e, v)
            if not commit:
                raise RuntimeError("rollback")
    except RuntimeError:
        pass
    s, _, v = data[0]
    expected = v if commit else None
    assert engine.at("x", s) == expected


@settings(deadline=None, max_examples=20)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_wal_survives_reopen(rows, probe):
    data = non_overlapping(rows)
    with tempfile.TemporaryDirectory() as tmp:
        path = str(Path(tmp) / "tau.wal")
        engine = tau.Tau.open_wal(path)
        engine.create_lens("x", "int")
        for s, e, v in data:
            engine.append("x", s, e, v)
        del engine
        reopened = tau.Tau.open_wal(path)
        assert reopened.at("x", probe) == reference(data, probe)


@settings(deadline=None, max_examples=20)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_backup_and_restore(rows, probe):
    data = non_overlapping(rows)
    with tempfile.TemporaryDirectory() as tmp:
        path = str(Path(tmp) / "backup.wal")
        engine = tau.Tau()
        engine.create_lens("x", "int")
        for s, e, v in data:
            engine.append("x", s, e, v)
        engine.backup("default", path)
        restored = tau.Tau()
        restored.restore("copy", path)
        restored.use_database("copy")
        assert restored.at("x", probe) == reference(data, probe)


@settings(deadline=None, max_examples=20)
@given(rows=INTERVALS)
def test_wal_fault_leaves_memory_untouched(rows):
    data = non_overlapping(rows)
    if not data:
        return
    with tempfile.TemporaryDirectory() as tmp:
        engine = tau.Tau.open_wal(str(Path(tmp) / "tau.wal"))
        engine.create_lens("x", "int")
        s, e, v = data[0]
        engine.arm_wal_write_failure(1)
        try:
            engine.append("x", s, e, v)
        except tau.TauError:
            pass
        assert engine.at("x", s) is None
        engine.append("x", s, e, v)
        assert engine.at("x", s) == v


@settings(deadline=None, max_examples=20)
@given(rows=INTERVALS)
def test_multidimensional_lens(rows):
    engine = tau.Tau()
    lens = engine.create_lens_nd("grid", "int", ["time", "device"])
    data = non_overlapping(rows)
    cells = []
    for i, (s, e, v) in enumerate(data):
        cells.append((s, e, i, i + 1, v))
        lens.append_nd([([(s, e), (i, i + 1)], v)])
    for s, e, d0, d1, v in cells:
        assert lens.at_nd([s, d0]) == v
        assert lens.at_nd([s, d1 - 1]) == v
