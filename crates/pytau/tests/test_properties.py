"""Property tests for the tau Python bindings.

Every test draws random inputs with Hypothesis and checks an invariant.
"""

import math
import tempfile
import threading
from pathlib import Path

import hypothesis.strategies as st
import pytest
from hypothesis import given, settings

import tau

I64 = st.integers(min_value=-(2**63), max_value=2**63 - 1)
I64_MIN = -(2**63)
I64_MAX = 2**63 - 1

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
    x = engine.create_lens("x", "int")
    data = non_overlapping(rows)
    for s, e, v in data:
        x.append(s, e, v)
    assert x.at(probe) == reference(data, probe)


@settings(deadline=None, max_examples=50)
@given(value=SCALARS)
def test_scalar_round_trips(value):
    engine = tau.Tau()
    if value is None:
        v = engine.create_lens("v", "int")
    elif isinstance(value, bool):
        v = engine.create_lens("v", "bool")
    elif isinstance(value, int):
        v = engine.create_lens("v", "int")
    elif isinstance(value, float):
        v = engine.create_lens("v", "float")
    else:
        v = engine.create_lens("v", "str")
    v.append(0, 10, value)
    got = v.at(5)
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
    flag = engine.create_lens("flag", "bool")
    flag.append(0, 10, b)
    assert flag.at(5) is b


@settings(deadline=None, max_examples=50)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_correction_and_as_of(rows, probe):
    engine = tau.Tau()
    px = engine.create_lens("px", "int")
    data = non_overlapping(rows)
    if not data:
        return
    engine.set_fixed_clock_ms(1_000)
    for s, e, v in data:
        px.append(s, e, v)
    engine.set_fixed_clock_ms(2_000)
    s, e, _ = data[0]
    px.append(s, e, 999)
    assert px.at(probe, as_of=1_500) == reference(data, probe)
    assert px.at(probe) == reference(data + [(s, e, 999)], probe)
    engine.set_fixed_clock_ms(None)


@settings(deadline=None, max_examples=30)
@given(rows=INTERVALS)
def test_range_matches_point_lookups(rows):
    engine = tau.Tau()
    x = engine.create_lens("x", "int")
    data = non_overlapping(rows)
    for s, e, v in data:
        x.append(s, e, v)
    segments = x.range(0, 100)
    for s, e, v in segments:
        assert 0 <= s < e <= 100
        assert x.at(s) == v


@settings(deadline=None, max_examples=30)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_lens_point_indexing_matches_at(rows, probe):
    engine = tau.Tau()
    lens = engine.create_lens("x", "int")
    data = non_overlapping(rows)
    for s, e, v in data:
        lens.append(s, e, v)
    assert lens[probe] == lens.at(probe)


@settings(deadline=None, max_examples=50)
@given(rows=INTERVALS, start=I64, stop=I64)
def test_slice_equals_range(rows, start, stop):
    """`lens[start:stop]` and `lens.range(start, stop)` never disagree.

    Covers start == stop, start > stop and full-width i64 bounds. Both forms
    raise TauError for an empty or inverted range.
    """
    engine = tau.Tau()
    lens = engine.create_lens("x", "int")
    data = non_overlapping(rows)
    for s, e, v in data:
        lens.append(s, e, v)
    try:
        expected = lens.range(start, stop)
    except tau.TauError:
        with pytest.raises(tau.TauError):
            lens[start:stop]
        return
    assert lens[start:stop] == expected


def test_slice_none_bounds():
    """None bounds mean the full time axis, matching explicit i64 bounds."""
    engine = tau.Tau()
    lens = engine.create_lens("x", "int")
    lens.append(-10, 10, 1)
    assert lens[:] == lens.range(I64_MIN, I64_MAX)
    assert lens[:100] == lens.range(I64_MIN, 100)
    assert lens[0:] == lens.range(0, I64_MAX)
    assert lens[:] == [(-10, 10, 1)]


@pytest.mark.parametrize("step", [2, -1, 0])
def test_slice_step_other_than_one_is_rejected(step):
    engine = tau.Tau()
    lens = engine.create_lens("x", "int")
    with pytest.raises(TypeError, match="step"):
        lens[0:100:step]


def test_slice_step_none_and_one_are_accepted():
    engine = tau.Tau()
    lens = engine.create_lens("x", "int")
    lens.append(0, 100, 1)
    assert lens[0:100:] == lens[0:100:1] == lens.range(0, 100)


def test_at_rejects_as_of_with_layer_id():
    engine = tau.Tau()
    lens = engine.create_lens("x", "int")
    lens.append(0, 10, 1)
    with pytest.raises(TypeError, match="mutually exclusive"):
        lens.at(5, as_of=1_000, layer_id=0)


def test_at_still_accepts_each_argument_alone():
    engine = tau.Tau()
    lens = engine.create_lens("x", "int")
    engine.set_fixed_clock_ms(1_000)
    lens.append(0, 10, 1)
    assert lens.at(5, as_of=2_000) == 1
    layers = lens.history()
    assert lens.at(5, layer_id=layers[0].id) == 1
    assert lens.at(5) == 1
    engine.set_fixed_clock_ms(None)


def test_derived_and_materialised_at_as_of():
    engine = tau.Tau()
    src = engine.create_lens("src", float)
    engine.set_fixed_clock_ms(1_000)
    src.append(0, 100, 10.0)
    lazy = engine.derive("lazy", src.expr() * 2.0)
    eager = engine.xderive("eager", src.expr() * 2.0, range=(0, 100))
    engine.set_fixed_clock_ms(2_000)
    src.append(0, 100, 20.0)

    assert src.at(50) == 20.0
    assert lazy.at(50) == 40.0
    assert eager.at(50) == 40.0
    assert lazy.at(50, as_of=1_500) == 20.0
    assert eager.at(50, as_of=1_500) == 20.0
    assert lazy.at(50, as_of=500) is None
    assert eager.at(50, as_of=500) is None
    engine.set_fixed_clock_ms(None)


def test_derived_rolling_count_as_of():
    engine = tau.Tau()
    src = engine.create_lens("src", int)
    engine.set_fixed_clock_ms(1_000)
    src.append_batch([(0, 50, 1), (50, 100, 3)])
    cnt = engine.derive("cnt", src.count_over(-100, 0))
    engine.set_fixed_clock_ms(2_000)
    src.append(60, 70, 9)

    assert cnt.at(100) == 4
    assert cnt.at(100, as_of=1_500) == 2
    engine.set_fixed_clock_ms(None)


def test_range_and_reduce_as_of():
    engine = tau.Tau()
    src = engine.create_lens("src", int)
    engine.set_fixed_clock_ms(1_000)
    src.append_batch([(0, 50, 1), (50, 100, 3)])
    triple = engine.derive("triple", src.expr() * 3)
    engine.set_fixed_clock_ms(2_000)
    src.append(50, 100, 10)

    assert src.range(0, 100, as_of=1_500) == [(0, 50, 1), (50, 100, 3)]
    assert src.range(0, 100) == [(0, 50, 1), (50, 100, 10)]
    assert triple.range(0, 100, as_of=1_500) == [(0, 50, 3), (50, 100, 9)]
    assert triple.range(0, 100, where=src.expr() > 2, as_of=1_500) == [(50, 100, 9)]
    assert src.sum(0, 100, as_of=1_500) == 4
    assert src.max(0, 100, as_of=1_500) == 3
    assert src.reduce(0, 100, "sum", as_of=1_500) == 4
    xs, ys = src.to_step(0, 100, as_of=1_500)
    assert xs == [0, 50, 50, 100]
    assert ys == [1, 1, 3, 3]
    engine.set_fixed_clock_ms(None)


def test_at_nd_ttl_pin_consistency():
    engine = tau.Tau()
    engine.set_fixed_clock_ms(2_000_000)
    lens = engine.create_lens("x", int)
    lens.append(0, 100, 1)
    lens.set_ttl(10)

    assert lens.at(50) is None
    assert lens.at_nd([50]) is None
    assert lens.at(50, as_of=3_000_000) == 1
    assert lens.at_nd([50], as_of=3_000_000) == 1
    assert lens.range(0, 100) == []
    assert lens.range(0, 100, as_of=3_000_000) == [(0, 100, 1)]
    engine.set_fixed_clock_ms(None)


def test_nd_ttl_and_range_nd_as_of():
    engine = tau.Tau()
    engine.set_fixed_clock_ms(1_000)
    grid = engine.create_lens_nd("grid", int, ["time", "device"])
    grid.append_nd([([(0, 10), (0, 1)], 5)])
    engine.set_fixed_clock_ms(100_000)
    grid.set_ttl(10)

    assert grid.at_nd([5, 0]) is None
    assert grid.at_nd([5, 0], as_of=50_000) == 5
    assert grid.range_nd(0, 10, [0]) == []
    assert grid.range_nd(0, 10, [0], as_of=50_000) == [(0, 10, 5)]
    assert len(grid.history()) == 1
    engine.set_fixed_clock_ms(None)


def test_history_rejects_lazy_derived():
    engine = tau.Tau()
    src = engine.create_lens("src", int)
    src.append(0, 100, 1)
    lazy = engine.derive("lazy", src.expr() * 2)
    eager = engine.xderive("eager", src.expr() * 2, range=(0, 100))

    with pytest.raises(tau.TauError, match="history"):
        lazy.history()
    assert len(eager.history()) == 1
    assert len(src.history()) == 1


def test_at_nd_layer_id():
    engine = tau.Tau()
    engine.set_fixed_clock_ms(1_000)
    grid = engine.create_lens_nd("grid", int, ["time", "device"])
    grid.append_nd([([(0, 10), (0, 1)], 1)])
    engine.set_fixed_clock_ms(2_000)
    grid.append_nd([([(0, 10), (0, 1)], 2)])
    ids = [info.id for info in grid.history()]

    assert grid.at_nd([5, 0], layer_id=ids[0]) == 1
    assert grid.at_nd([5, 0], layer_id=ids[1]) == 2
    with pytest.raises(TypeError, match="mutually exclusive"):
        grid.at_nd([5, 0], as_of=1_500, layer_id=ids[0])

    lens = engine.create_lens("x", int)
    lens.append(0, 100, 7)
    assert lens.at_nd([50], layer_id=lens.history()[0].id) == 7
    engine.set_fixed_clock_ms(None)


def test_lens_binds_to_its_creation_database():
    """A lens keeps operating on its creation database after use_database."""
    engine = tau.Tau()
    engine.create_database("a")
    engine.create_database("b")
    engine.use_database("a")
    a = engine.create_lens("x", "int")
    a.append(0, 10, 1)
    engine.use_database("b")
    b = engine.create_lens("x", "int")
    b.append(0, 10, 2)

    for active in ("b", "a", "b"):
        engine.use_database(active)
        assert a.at(5) == 1
        assert b.at(5) == 2
        assert a.range(0, 10) == [(0, 10, 1)]
        assert b.range(0, 10) == [(0, 10, 2)]
        # The caller's active cursor survives lens calls.
        assert engine.active == active


@settings(deadline=None, max_examples=10)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_single_database_threaded_lens_calls_are_race_free(rows, probe):
    """Lens calls stay correct while another thread reselects the only db."""
    engine = tau.Tau()
    lens = engine.create_lens("x", "int")
    data = non_overlapping(rows)
    if not data:
        return
    for s, e, v in data:
        lens.append(s, e, v)
    s0, _, v0 = data[0]
    errors = []

    def flipper():
        for _ in range(100):
            engine.use_database("default")

    def reader():
        try:
            for _ in range(100):
                assert lens.at(probe) == reference(data, probe)
                assert lens.at(s0) == v0
                assert lens[0:100] == lens.range(0, 100)
        except AssertionError as err:
            errors.append(err)
        except tau.TauError as err:
            errors.append(err)

    threads = [threading.Thread(target=flipper)] + [
        threading.Thread(target=reader) for _ in range(3)
    ]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert not errors, errors


@settings(deadline=None, max_examples=30)
@given(a=I64, b=st.integers(min_value=1, max_value=100))
def test_derived_equals_materialised(a, b):
    engine = tau.Tau()
    src = engine.create_lens("src", "int")
    src.append(0, 10, a)
    lazy = engine.derive("lazy", src * 2)
    eager = engine.xderive("eager", src * 2, (0, 10))
    for t in range(10):
        assert lazy.at(t) == eager.at(t)


@settings(deadline=None, max_examples=30)
@given(rows=INTERVALS, commit=st.booleans())
def test_transaction_commits_all_or_nothing(rows, commit):
    engine = tau.Tau()
    x = engine.create_lens("x", "int")
    data = non_overlapping(rows)
    if not data:
        return
    try:
        with engine.transaction():
            for s, e, v in data:
                x.append(s, e, v)
            if not commit:
                raise RuntimeError("rollback")
    except RuntimeError:
        pass
    s, _, v = data[0]
    expected = v if commit else None
    assert x.at(s) == expected


@settings(deadline=None, max_examples=20)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_wal_survives_reopen(rows, probe):
    data = non_overlapping(rows)
    with tempfile.TemporaryDirectory() as tmp:
        path = str(Path(tmp) / "tau.wal")
        engine = tau.Tau.open_wal(path)
        x = engine.create_lens("x", "int")
        for s, e, v in data:
            x.append(s, e, v)
        del x, engine
        reopened = tau.Tau.open_wal(path)
        assert reopened.lens("x").at(probe) == reference(data, probe)


@settings(deadline=None, max_examples=20)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_backup_and_restore(rows, probe):
    data = non_overlapping(rows)
    with tempfile.TemporaryDirectory() as tmp:
        path = str(Path(tmp) / "backup.wal")
        engine = tau.Tau()
        x = engine.create_lens("x", "int")
        for s, e, v in data:
            x.append(s, e, v)
        engine.backup("default", path)
        restored = tau.Tau()
        restored.restore("copy", path)
        restored.use_database("copy")
        assert restored.lens("x").at(probe) == reference(data, probe)


@settings(deadline=None, max_examples=20)
@given(rows=INTERVALS)
def test_wal_fault_leaves_memory_untouched(rows):
    data = non_overlapping(rows)
    if not data:
        return
    with tempfile.TemporaryDirectory() as tmp:
        engine = tau.Tau.open_wal(str(Path(tmp) / "tau.wal"))
        x = engine.create_lens("x", "int")
        s, e, v = data[0]
        engine.arm_wal_write_failure(1)
        try:
            x.append(s, e, v)
        except tau.TauError:
            pass
        assert x.at(s) is None
        x.append(s, e, v)
        assert x.at(s) == v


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


@settings(deadline=None, max_examples=30)
@given(value=st.integers(min_value=-(2**63), max_value=2**63 - 1))
def test_numpy_int_scalar(value):
    np = pytest.importorskip("numpy")
    engine = tau.Tau()
    x = engine.create_lens("x", "int")
    x.append(0, 10, np.int64(value))
    assert x.at(5) == value


@settings(deadline=None, max_examples=30)
@given(value=st.floats(allow_nan=False, allow_infinity=False))
def test_numpy_float_scalar(value):
    np = pytest.importorskip("numpy")
    engine = tau.Tau()
    x = engine.create_lens("x", "float")
    x.append(0, 10, np.float64(value))
    got = x.at(5)
    assert isinstance(got, float)
    assert math.isclose(got, value)


@settings(deadline=None, max_examples=20)
@given(b=st.booleans())
def test_numpy_bool_scalar(b):
    np = pytest.importorskip("numpy")
    engine = tau.Tau()
    x = engine.create_lens("x", "bool")
    x.append(0, 10, np.bool_(b))
    assert x.at(5) is b


ROW = st.tuples(
    st.integers(min_value=-1000, max_value=1000),
    st.integers(min_value=1, max_value=100),
    st.integers(min_value=-100, max_value=100),
)


@settings(deadline=None, max_examples=30)
@given(rows=INTERVALS)
def test_load_triples_matches_append_batch(rows):
    data = non_overlapping(rows)
    loaded = tau.Tau().create_lens("x", "int")
    assert loaded.load(iter(data)) == len(data)
    direct = tau.Tau().create_lens("x", "int")
    direct.append_batch(data)
    assert loaded.range(-2000, 2000) == direct.range(-2000, 2000)


@settings(deadline=None, max_examples=30)
@given(rows=INTERVALS)
def test_load_dict_columns_matches_append_array(rows):
    data = non_overlapping(rows)
    loaded = tau.Tau().create_lens("x", "int")
    columns = {
        "start": [s for s, _, _ in data],
        "end": [e for _, e, _ in data],
        "value": [v for _, _, v in data],
    }
    assert loaded.load(columns) == len(data)
    direct = tau.Tau().create_lens("x", "int")
    direct.append_array(columns["start"], columns["end"], columns["value"])
    assert loaded.range(-2000, 2000) == direct.range(-2000, 2000)


@settings(deadline=None, max_examples=30)
@given(batches=st.lists(st.lists(ROW, max_size=8), max_size=3))
def test_load_loader_batches_match_append_batch_layers(batches):
    prepared = [non_overlapping(batch) for batch in batches]

    class Loader:
        def __tau_batches__(self):
            yield from prepared

    loaded = tau.Tau().create_lens("x", "int")
    assert loaded.load(Loader()) == sum(len(batch) for batch in prepared)
    direct = tau.Tau().create_lens("x", "int")
    for batch in prepared:
        direct.append_batch(batch)
    assert loaded.range(-2000, 2000) == direct.range(-2000, 2000)
    assert len(loaded.history()) == len(direct.history())


@settings(deadline=None, max_examples=20)
@given(rows=INTERVALS, probe=st.integers(min_value=-2000, max_value=2000))
def test_two_engines_shared_wal_converge(rows, probe):
    data = non_overlapping(rows)
    with tempfile.TemporaryDirectory() as tmp:
        path = str(Path(tmp) / "shared.wal")
        a = tau.Tau.open_wal(path)
        b = tau.Tau.open_wal(path)
        xa = a.create_lens("x", "int")
        xb = b.lens("x")
        for index, (s, e, v) in enumerate(data):
            (xa if index % 2 == 0 else xb).append(s, e, v)
        expected = reference(data, probe)
        assert xa.at(probe) == expected
        assert xb.at(probe) == expected
        ids_a = [info.id for info in xa.history()]
        ids_b = [info.id for info in xb.history()]
        assert len(ids_a) == len(data)
        assert set(ids_a) == set(ids_b)

