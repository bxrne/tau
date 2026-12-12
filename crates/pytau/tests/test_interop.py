"""Tests for dtype coercion and the numpy, pandas and plotting exports."""

import math

import pytest

import tau

np = pytest.importorskip("numpy")


def test_dtype_constants():
    assert tau.DType.INT.name == "int"
    assert tau.DType.FLOAT.name == "float"
    assert tau.DType.STR.name == "str"
    assert tau.DType.BOOL.name == "bool"
    assert repr(tau.DType.FLOAT) == "DType.FLOAT"
    assert str(tau.DType.FLOAT) == "float"


@pytest.mark.parametrize(
    ("spec", "value"),
    [
        (tau.DType.INT, 1),
        (tau.DType.FLOAT, 1.5),
        (tau.DType.STR, "a"),
        (tau.DType.BOOL, True),
        (int, 1),
        (float, 1.5),
        (str, "a"),
        (bool, True),
        ("int", 1),
        ("float", 1.5),
        ("str", "a"),
        ("bool", True),
        (np.int64, 1),
        (np.float64, 1.5),
        (np.bool_, True),
        (np.dtype("int64"), 1),
        (np.dtype("float64"), 1.5),
        ("int64", 1),
        ("float64", 1.5),
    ],
)
def test_create_lens_accepts_each_dtype_form(spec, value):
    engine = tau.Tau()
    lens = engine.create_lens("x", spec)
    lens.append(0, 10, value)
    assert lens.at(5) == value


def test_create_lens_accepts_dtype_keyword():
    engine = tau.Tau()
    lens = engine.create_lens("x", dtype=tau.DType.FLOAT)
    lens.append(0, 10, 1.5)
    assert lens.at(5) == 1.5


def test_create_lens_nd_accepts_dtype_objects():
    engine = tau.Tau()
    lens = engine.create_lens_nd("grid", tau.DType.INT, ["time", "device"])
    lens.append_nd([([(0, 10), (0, 1)], 5)])
    assert lens.at_nd([5, 0]) == 5


def test_unknown_dtype_name_is_a_value_error():
    engine = tau.Tau()
    with pytest.raises(ValueError, match="unknown dtype"):
        engine.create_lens("x", "nope")


@pytest.mark.parametrize("spec", [object(), 42, np.dtype("datetime64[ns]")])
def test_unsupported_dtype_object_is_a_type_error(spec):
    engine = tau.Tau()
    with pytest.raises(TypeError, match="dtype"):
        engine.create_lens("x", spec)


def test_to_numpy_int_fields():
    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    lens.append_batch([(0, 10, 1), (10, 20, 2)])
    arr = lens.to_numpy()
    assert arr.dtype.names == ("start", "end", "value")
    assert arr["start"].dtype == np.dtype("<i8")
    assert arr["end"].dtype == np.dtype("<i8")
    assert arr["value"].dtype == np.dtype("<i8")
    assert arr["start"].tolist() == [0, 10]
    assert arr["end"].tolist() == [10, 20]
    assert arr["value"].tolist() == [1, 2]


def test_to_numpy_bounds_default_to_full_axis():
    engine = tau.Tau()
    lens = engine.create_lens("x", float)
    lens.append_batch([(0, 10, 1.5), (10, 20, 2.5)])
    assert lens.to_numpy()["value"].tolist() == [1.5, 2.5]
    assert lens.to_numpy(0, 10)["value"].tolist() == [1.5]
    assert lens.to_numpy(end=10)["value"].tolist() == [1.5]


def test_to_numpy_null_becomes_nan_when_floats_are_present():
    engine = tau.Tau()
    floats = engine.create_lens("f", float)
    floats.append_batch([(0, 10, 1.5), (10, 20, None)])
    arr = floats.to_numpy()
    assert arr["value"].dtype == np.dtype("<f8")
    assert math.isnan(arr["value"][1])


def test_to_numpy_all_null_export_uses_object():
    engine = tau.Tau()
    ints = engine.create_lens("i", int)
    ints.append(0, 10, None)
    arr = ints.to_numpy()
    assert arr["value"].dtype == object
    assert arr["value"][0] is None


def test_to_numpy_bool_and_str_dtypes():
    engine = tau.Tau()
    flags = engine.create_lens("b", bool)
    flags.append(0, 10, True)
    assert flags.to_numpy()["value"].dtype == np.dtype("?")
    words = engine.create_lens("s", str)
    words.append(0, 10, "hi")
    arr = words.to_numpy()
    assert arr["value"].dtype == object
    assert arr["value"].tolist() == ["hi"]


def test_to_numpy_empty_lens_has_no_rows():
    engine = tau.Tau()
    arr = engine.create_lens("x", int).to_numpy()
    assert len(arr) == 0
    assert arr.dtype.names == ("start", "end", "value")


def test_append_array_from_numpy_arrays():
    engine = tau.Tau()
    lens = engine.create_lens("x", float)
    lens.append_array(
        np.array([0, 10, 20]),
        np.array([10, 20, 30]),
        np.array([1.5, 2.5, 3.5]),
    )
    assert lens.range(0, 30) == [(0, 10, 1.5), (10, 20, 2.5), (20, 30, 3.5)]


def test_append_array_from_plain_sequences():
    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    lens.append_array([0, 10], [10, 20], [1, 2])
    assert lens.at(5) == 1
    assert lens.at(15) == 2


def test_append_array_rejects_unequal_lengths():
    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    with pytest.raises(ValueError, match="equal lengths"):
        lens.append_array([0], [10, 20], [1])
    assert lens.range(0, 100) == []


def test_append_array_is_one_atomic_layer():
    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    with pytest.raises(tau.TauError):
        lens.append_array([0, 5], [10, 15], [1, 2])
    assert lens.range(0, 100) == []


def test_to_step_contiguous_segments():
    engine = tau.Tau()
    lens = engine.create_lens("x", float)
    lens.append_batch([(0, 10, 1.5), (10, 20, 2.5)])
    x, y = lens.to_step()
    assert x == [0, 10, 10, 20]
    assert y == [1.5, 1.5, 2.5, 2.5]


def test_to_step_gap_inserts_nan():
    engine = tau.Tau()
    lens = engine.create_lens("x", float)
    lens.append_batch([(0, 10, 1.5), (20, 30, 2.5)])
    x, y = lens.to_step()
    assert x == [0, 10, 10, 20, 30]
    assert y[:2] == [1.5, 1.5]
    assert math.isnan(y[2])
    assert y[3:] == [2.5, 2.5]


def test_to_step_empty_lens():
    engine = tau.Tau()
    assert engine.create_lens("x", int).to_step() == ([], [])


def test_frame_round_trip():
    pd = pytest.importorskip("pandas")
    engine = tau.Tau()
    lens = engine.create_lens("x", float)
    lens.append_batch([(0, 10, 1.5), (10, 20, 2.5)])
    frame = lens.to_frame()
    assert list(frame.columns) == ["start", "end", "value"]
    assert frame["start"].tolist() == [0, 10]
    assert frame["end"].tolist() == [10, 20]
    assert frame["value"].tolist() == [1.5, 2.5]

    restored = tau.Tau()
    target = restored.create_lens("y", float)
    target.append_frame(frame)
    assert target.range(0, 20) == lens.range(0, 20)
    pd.testing.assert_frame_equal(target.to_frame(), frame)


def test_append_frame_custom_column_names():
    pd = pytest.importorskip("pandas")
    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    frame = pd.DataFrame({"lo": [0], "hi": [10], "v": [7]})
    lens.append_frame(frame, start="lo", end="hi", value="v")
    assert lens.range(0, 10) == [(0, 10, 7)]


def test_append_frame_missing_column_is_an_error():
    pd = pytest.importorskip("pandas")
    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    with pytest.raises(KeyError):
        lens.append_frame(pd.DataFrame({"start": [0], "end": [10]}))


def test_load_triples_and_generator():
    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    assert lens.load([(0, 10, 1), (10, 20, 2)]) == 2
    assert lens.load(iter([(20, 30, 3)])) == 1
    assert lens.range(0, 30) == [(0, 10, 1), (10, 20, 2), (20, 30, 3)]


def test_load_rejects_bad_rows_without_writing():
    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    with pytest.raises(TypeError, match="triples"):
        lens.load([(0, 10)])
    assert lens.range(0, 100) == []


def test_load_dict_of_columns_and_structured_array():
    engine = tau.Tau()
    lens = engine.create_lens("x", float)
    assert lens.load({"start": [0, 10], "end": [10, 20], "value": [1.5, 2.5]}) == 2
    arr = np.array([(20, 30, 3.5)], dtype=[("start", "<i8"), ("end", "<i8"), ("value", "<f8")])
    assert lens.load(arr) == 1
    assert lens.at(25) == 3.5


def test_load_frame_and_custom_columns():
    pd = pytest.importorskip("pandas")
    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    frame = pd.DataFrame({"lo": [0], "hi": [10], "v": [7]})
    assert lens.load(frame, start="lo", end="hi", value="v") == 1
    assert lens.at(5) == 7
    with pytest.raises(KeyError):
        lens.load(pd.DataFrame({"start": [0], "end": [10]}))


def test_load_csv_path(tmp_path):
    engine = tau.Tau()
    lens = engine.create_lens("x", float)
    path = tmp_path / "data.csv"
    path.write_text("0,10,1.5\n10,20,2.5\n")
    assert lens.load(path) == 2
    assert lens.load(str(path)) == 2
    assert lens.at(15) == 2.5


def test_load_loader_protocol_batches_are_layers():
    class Loader:
        def __tau_batches__(self):
            yield [(0, 10, 1)]
            yield [(10, 20, 2), (20, 30, 3)]

    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    assert lens.load(Loader()) == 3
    assert len(lens.history()) == 2
    assert lens.range(0, 30) == [(0, 10, 1), (10, 20, 2), (20, 30, 3)]


def test_load_polars_style_frame_with_to_list():
    class Series:
        def __init__(self, values):
            self._values = values

        def to_list(self):
            return list(self._values)

    class Frame:
        def __init__(self):
            self.columns = ["start", "end", "value"]

        def __getitem__(self, key):
            return Series({"start": [0], "end": [10], "value": [9]}[key])

    engine = tau.Tau()
    lens = engine.create_lens("x", int)
    assert lens.load(Frame()) == 1
    assert lens.at(5) == 9


def test_lens_info_numeric_stats_match_frame_describe():
    engine = tau.Tau()
    temp = engine.create_lens("temp", float)
    temp.append_batch([(0, 10, 10.0), (10, 20, 20.0), (20, 30, 30.0), (30, 40, 40.0)])

    info = temp.info()
    assert info.name == "temp"
    assert info.kind == "base"
    assert info.dtype == "float"
    assert info.axes == []
    assert info.layers == 1
    assert info.stored_taus == 4
    assert info.valid_from == 0
    assert info.valid_to == 40
    assert info.segments == 4
    assert info.covered == 40
    assert info.null_segments == 0
    assert info.stats == {
        "kind": "numeric",
        "count": 4,
        "missing": 0,
        "non_finite": 0,
        "min": 10.0,
        "max": 40.0,
        "mean": 25.0,
        "stddev": pytest.approx(math.sqrt(500 / 3)),
        "p25": 17.5,
        "p50": 25.0,
        "p75": 32.5,
    }
    # describe() is the same summary under the pandas name.
    assert temp.describe().stats == info.stats
    # The text rendering is pandas-shaped.
    text = str(info)
    assert "Lens 'temp' (base, dtype=float)" in text
    assert "mean" in text


def test_lens_info_stats_follow_dtype():
    engine = tau.Tau()
    label = engine.create_lens("label", str)
    label.append_batch([(0, 10, "aa"), (10, 20, "bb"), (20, 30, "aa")])
    assert label.info().stats == {
        "kind": "str",
        "count": 3,
        "missing": 0,
        "distinct": 2,
        "most_frequent": ["aa", 2],
        "min_len": 2,
        "max_len": 2,
        "mean_len": 2.0,
    }

    flag = engine.create_lens("flag", bool)
    flag.append_batch([(0, 10, True), (10, 20, False), (20, 30, True)])
    assert flag.info().stats == {
        "kind": "bool",
        "count": 3,
        "missing": 0,
        "true_count": 2,
        "false_count": 1,
        "true_fraction": pytest.approx(2 / 3),
    }


def test_lens_info_as_of_pins_and_derived_reports_no_dtype():
    engine = tau.Tau()
    temp = engine.create_lens("temp", float)
    engine.set_fixed_clock_ms(1_000)
    temp.append(0, 10, 10.0)
    engine.set_fixed_clock_ms(2_000)
    temp.append(0, 10, 20.0)
    engine.set_fixed_clock_ms(None)

    live_stats = temp.info().stats
    assert live_stats is not None
    assert live_stats["mean"] == 20.0
    pinned = temp.info(as_of=1_500)
    assert pinned.as_of == 1_500
    pinned_stats = pinned.stats
    assert pinned_stats is not None
    assert pinned_stats["mean"] == 10.0

    double = engine.derive("double", temp * 2.0)
    derived = double.info()
    assert derived.kind == "derived"
    assert derived.dtype is None
    assert derived.layers == 0
    derived_stats = derived.stats
    assert derived_stats is not None
    assert derived_stats["mean"] == 40.0


def test_lens_info_nd_reports_storage_only():
    engine = tau.Tau()
    grid = engine.create_lens_nd("grid", int, ["time", "device"])
    grid.append_nd([([(0, 10), (0, 1)], 5)])
    info = grid.info()
    assert info.axes == ["time", "device"]
    assert info.stats is None
    assert info.stored_taus == 1
    assert info.valid_from == 0
    assert info.valid_to == 10


def test_engine_info_spans_all_databases():
    engine = tau.Tau()
    x = engine.create_lens("x", int)
    x.append(0, 10, 7)
    engine.create_database("other")

    infos = engine.info()
    assert [db.name for db in infos] == ["default", "other"]
    assert infos[0].active is True
    assert infos[0].lenses[0].name == "x"
    x_stats = infos[0].lenses[0].stats
    assert x_stats is not None
    assert x_stats["count"] == 1
    assert infos[1].lenses == []

    one = engine.database_info("other")
    assert one.name == "other"
    assert one.active is False
    with pytest.raises(tau.TauError, match="unknown database"):
        engine.database_info("missing")
    with pytest.raises(tau.TauError, match="unknown lens"):
        engine.lens("missing").info()
