//! tau: Python bindings to embed the Tau bitemporal time-series engine.
//!
//! The module is a typed, Pythonic wrapper over `libtau`. Operations are
//! direct method calls, not SQL strings. Results are Python-native types.
//! Errors are [`TauError`].

use std::path::PathBuf;
use std::sync::Arc;

use libtau::{AggFunc, BinOp, ExecError, Expr, Tau, Type, UnOp, Value};
use pyo3::exceptions::{PyOSError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyFloat, PyInt, PyList, PySlice, PyString};

pyo3::create_exception!(tau, TauError, pyo3::exceptions::PyException);

/// Convert an `ExecError` into a `TauError`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "used directly as the function of map_err"
)]
fn exec_err(e: ExecError) -> PyErr {
    TauError::new_err(e.to_string())
}

/// Convert an `io::Error` into an `OSError`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "used directly as the function of map_err"
)]
fn io_err(e: std::io::Error) -> PyErr {
    PyOSError::new_err(e.to_string())
}

/// Parse a type name: `int`, `float`, `str` or `bool`.
fn parse_type(name: &str) -> PyResult<Type> {
    Type::parse(name).ok_or_else(|| {
        PyValueError::new_err(format!(
            "unknown type: {name}. Must be one of: int, float, str, bool"
        ))
    })
}

/// Parse an aggregate name: `min`, `max`, `avg`, `sum` or `count`.
fn parse_agg(name: &str) -> PyResult<AggFunc> {
    AggFunc::parse(name).ok_or_else(|| {
        PyValueError::new_err(format!(
            "unknown agg function: {name}. Must be one of: min, max, avg, sum, count"
        ))
    })
}

/// Convert a Python scalar to a Tau `Value`.
///
/// `bool` is checked before `int` because Python `bool` is a subclass of
/// `int`. Without that order, `True` would become `Value::Int(1)`.
fn py_to_value(obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    if obj.is_none() {
        return Ok(Value::Null);
    }
    if obj.is_instance_of::<PyBool>() {
        return Ok(Value::Bool(obj.extract::<bool>()?));
    }
    if obj.is_instance_of::<PyInt>() {
        return Ok(Value::Int(obj.extract::<i64>()?));
    }
    if obj.is_instance_of::<PyFloat>() {
        return Ok(Value::Float(obj.extract::<f64>()?));
    }
    if obj.is_instance_of::<PyString>() {
        let s = obj.extract::<String>()?;
        return Ok(Value::Str(Arc::from(s.as_str())));
    }
    Err(PyTypeError::new_err(format!(
        "cannot convert Python value to a tau value: {}",
        obj.get_type().name()?
    )))
}

/// Convert an optional Tau `Value` to a Python object.
fn value_to_py(py: Python<'_>, v: Option<&Value>) -> Py<PyAny> {
    match v {
        None | Some(Value::Null) => py.None(),
        Some(Value::Int(i)) => PyInt::new(py, *i).unbind().into_any(),
        Some(Value::Float(f)) => PyFloat::new(py, *f).unbind().into_any(),
        Some(Value::Bool(b)) => PyBool::new(py, *b).to_owned().unbind().into_any(),
        Some(Value::Str(s)) => PyString::new(py, s).unbind().into_any(),
    }
}

/// Convert range segments to a list of `(start, end, value)` tuples.
fn segments_to_py(py: Python<'_>, segments: Vec<(i64, i64, Value)>) -> PyResult<Py<PyAny>> {
    let list = PyList::empty(py);
    for (s, e, v) in segments {
        let tuple = (s, e, value_to_py(py, Some(&v)));
        list.append(tuple)?;
    }
    Ok(list.unbind().into_any())
}

/// Convert layer metadata to a list of `LayerInfo`.
fn layers_to_py(py: Python<'_>, layers: Vec<libtau::LayerInfo>) -> PyResult<Py<PyAny>> {
    let list = PyList::empty(py);
    for l in layers {
        let info = Py::new(
            py,
            PyLayerInfo {
                id: l.id,
                written_at: l.written_at,
                min_start: l.min_start,
                max_end: l.max_end,
                tau_count: l.tau_count,
            },
        )?;
        list.append(info)?;
    }
    Ok(list.unbind().into_any())
}

// ---------------------------------------------------------------------------
// Expr
// ---------------------------------------------------------------------------

/// A composable temporal expression.
#[pyclass(name = "Expr", frozen)]
#[derive(Clone)]
struct PyExpr {
    inner: Expr,
}

/// Types that convert to an expression in a Python operator.
trait AsExpr {
    fn as_expr(&self) -> Expr;
}

impl AsExpr for PyExpr {
    fn as_expr(&self) -> Expr {
        self.inner.clone()
    }
}

impl AsExpr for PyLens {
    fn as_expr(&self) -> Expr {
        libtau::lens(&self.name)
    }
}

/// One row of a 1-D batch append: `(start, end, value)`.
type TauRow<'py> = (i64, i64, Bound<'py, PyAny>);

/// One row of an N-D batch append: `(coords, value)`.
type NdRow<'py> = (Vec<(i64, i64)>, Bound<'py, PyAny>);

/// Convert any supported operand to an expression.
fn to_expr(obj: &Bound<'_, PyAny>) -> PyResult<Expr> {
    if let Ok(e) = obj.extract::<PyRef<'_, PyExpr>>() {
        return Ok(e.inner.clone());
    }
    if let Ok(l) = obj.extract::<PyRef<'_, PyLens>>() {
        return Ok(libtau::lens(&l.name));
    }
    if obj.is_instance_of::<PyBool>() {
        return Ok(libtau::lit(obj.extract::<bool>()?));
    }
    if obj.is_instance_of::<PyInt>() {
        return Ok(libtau::lit(obj.extract::<i64>()?));
    }
    if obj.is_instance_of::<PyFloat>() {
        return Ok(libtau::lit(obj.extract::<f64>()?));
    }
    if obj.is_instance_of::<PyString>() {
        return Ok(libtau::lit(obj.extract::<String>()?));
    }
    Err(PyTypeError::new_err(format!(
        "cannot use {} in a tau expression",
        obj.get_type().name()?
    )))
}

fn binary(lhs: Expr, rhs: &Bound<'_, PyAny>, op: BinOp) -> PyResult<PyExpr> {
    Ok(PyExpr {
        inner: Expr::binary(op, lhs, to_expr(rhs)?),
    })
}

fn rbinary(lhs: &Bound<'_, PyAny>, rhs: Expr, op: BinOp) -> PyResult<PyExpr> {
    Ok(PyExpr {
        inner: Expr::binary(op, to_expr(lhs)?, rhs),
    })
}

/// Generate the operator dunders for a class that implements [`AsExpr`].
macro_rules! impl_expr_ops {
    ($cls:ty) => {
        #[pymethods]
        impl $cls {
            fn __add__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::Add)
            }
            fn __radd__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                rbinary(other, self.as_expr(), BinOp::Add)
            }
            fn __sub__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::Sub)
            }
            fn __rsub__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                rbinary(other, self.as_expr(), BinOp::Sub)
            }
            fn __mul__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::Mul)
            }
            fn __rmul__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                rbinary(other, self.as_expr(), BinOp::Mul)
            }
            fn __truediv__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::Div)
            }
            fn __rtruediv__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                rbinary(other, self.as_expr(), BinOp::Div)
            }
            fn __mod__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::Mod)
            }
            fn __rmod__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                rbinary(other, self.as_expr(), BinOp::Mod)
            }
            fn __and__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::And)
            }
            fn __or__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::Or)
            }
            fn __eq__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::Eq)
            }
            fn __ne__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::NotEq)
            }
            fn __lt__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::Lt)
            }
            fn __le__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::LtEq)
            }
            fn __gt__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::Gt)
            }
            fn __ge__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
                binary(self.as_expr(), other, BinOp::GtEq)
            }
            fn __neg__(&self) -> PyResult<PyExpr> {
                Ok(PyExpr {
                    inner: Expr::unary(UnOp::Neg, self.as_expr()),
                })
            }
            fn __invert__(&self) -> PyResult<PyExpr> {
                Ok(PyExpr {
                    inner: Expr::unary(UnOp::Not, self.as_expr()),
                })
            }
        }
    };
}

#[pymethods]
impl PyExpr {
    fn __repr__(&self) -> String {
        format!("Expr({:?})", self.inner)
    }

    /// Explicit logical and, for expressions that cannot use `&`.
    fn and_(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        binary(self.as_expr(), other, BinOp::And)
    }

    /// Explicit logical or, for expressions that cannot use `|`.
    fn or_(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        binary(self.as_expr(), other, BinOp::Or)
    }
}

impl_expr_ops!(PyExpr);

// ---------------------------------------------------------------------------
// Lens
// ---------------------------------------------------------------------------

/// A named handle to one lens of an engine.
#[pyclass(name = "Lens", frozen)]
struct PyLens {
    engine: Arc<Tau>,
    name: String,
}

#[pymethods]
impl PyLens {
    /// The lens name.
    #[getter]
    fn name(&self) -> &str {
        &self.name
    }

    /// This lens as an expression.
    fn expr(&self) -> PyExpr {
        PyExpr {
            inner: libtau::lens(&self.name),
        }
    }

    fn __repr__(&self) -> String {
        format!("Lens({:?})", self.name)
    }

    /// `lens[t]` is `lens.at(t)`. `lens[a:b]` is `lens.range(a, b)`.
    fn __getitem__(&self, key: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let py = key.py();
        if let Ok(t) = key.extract::<i64>() {
            let v = self.engine.at(&self.name, t).map_err(exec_err)?;
            return Ok(value_to_py(py, v.as_ref()));
        }
        if let Ok(slice) = key.cast::<PySlice>() {
            let start: i64 = slice.getattr("start")?.extract()?;
            let stop: i64 = slice.getattr("stop")?.extract()?;
            let segs = self
                .engine
                .range(&self.name, start, stop)
                .collect()
                .map_err(exec_err)?;
            return segments_to_py(py, segs);
        }
        Err(PyTypeError::new_err("Lens index must be an int or a slice"))
    }

    /// Append one interval as a new layer.
    fn append(&self, start: i64, end: i64, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let v = py_to_value(value)?;
        self.engine
            .append(&self.name, start, end, v)
            .map_err(exec_err)
    }

    /// Append several non-overlapping intervals as one layer.
    fn append_batch(&self, taus: Vec<TauRow<'_>>) -> PyResult<()> {
        let mut converted = Vec::with_capacity(taus.len());
        for (s, e, v) in taus {
            converted.push((s, e, py_to_value(&v)?));
        }
        self.engine
            .append_batch(&self.name, converted)
            .map_err(exec_err)
    }

    /// Append N-dimensional orthotopes as one layer.
    fn append_nd(&self, taus: Vec<NdRow<'_>>) -> PyResult<()> {
        let mut converted = Vec::with_capacity(taus.len());
        for (coords, v) in taus {
            converted.push((coords, py_to_value(&v)?));
        }
        self.engine
            .append_nd(&self.name, converted)
            .map_err(exec_err)
    }

    /// Bulk-load a CSV file into this lens.
    fn copy_csv(&self, path: PathBuf) -> PyResult<()> {
        self.engine.copy_csv(&self.name, path).map_err(exec_err)
    }

    /// Point lookup at valid time `t`.
    #[pyo3(signature = (t, *, as_of = None, layer_id = None))]
    fn at(
        &self,
        py: Python<'_>,
        t: i64,
        as_of: Option<i64>,
        layer_id: Option<u64>,
    ) -> PyResult<Py<PyAny>> {
        let v = match (as_of, layer_id) {
            (Some(a), _) => self.engine.at_as_of(&self.name, t, a),
            (_, Some(id)) => self.engine.at_layer(&self.name, t, id),
            _ => self.engine.at(&self.name, t),
        }
        .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// N-dimensional point lookup.
    #[pyo3(signature = (coords, *, as_of = None))]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 extracts these owned containers from Python objects"
    )]
    fn at_nd(&self, py: Python<'_>, coords: Vec<i64>, as_of: Option<i64>) -> PyResult<Py<PyAny>> {
        let v = self
            .engine
            .at_nd(&self.name, &coords, as_of)
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Range scan over `[start, end)`.
    #[pyo3(signature = (start, end, *, r#where = None, limit = None, offset = None))]
    fn range(
        &self,
        py: Python<'_>,
        start: i64,
        end: i64,
        r#where: Option<&Bound<'_, PyAny>>,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> PyResult<Py<PyAny>> {
        let filter = r#where.map(to_expr).transpose()?;
        let mut query = self.engine.range(&self.name, start, end);
        if let Some(f) = filter {
            query = query.filter(f);
        }
        if let Some(n) = limit {
            query = query.limit(n);
        }
        if let Some(n) = offset {
            query = query.offset(n);
        }
        segments_to_py(py, query.collect().map_err(exec_err)?)
    }

    /// N-dimensional range scan with the remaining axes fixed.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 extracts these owned containers from Python objects"
    )]
    fn range_nd(
        &self,
        py: Python<'_>,
        start: i64,
        end: i64,
        fixed: Vec<i64>,
    ) -> PyResult<Py<PyAny>> {
        let segs = self
            .engine
            .range_nd(&self.name, start, end, &fixed)
            .map_err(exec_err)?;
        segments_to_py(py, segs)
    }

    /// Aggregate over `[start, end)`.
    fn reduce(&self, py: Python<'_>, start: i64, end: i64, func: &str) -> PyResult<Py<PyAny>> {
        let agg = parse_agg(func)?;
        let v = self
            .engine
            .reduce(&self.name, start, end, agg)
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Minimum over `[start, end)`.
    fn min(&self, py: Python<'_>, start: i64, end: i64) -> PyResult<Py<PyAny>> {
        let v = self
            .engine
            .reduce(&self.name, start, end, AggFunc::Min)
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Maximum over `[start, end)`.
    fn max(&self, py: Python<'_>, start: i64, end: i64) -> PyResult<Py<PyAny>> {
        let v = self
            .engine
            .reduce(&self.name, start, end, AggFunc::Max)
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Time-weighted mean over `[start, end)`.
    fn avg(&self, py: Python<'_>, start: i64, end: i64) -> PyResult<Py<PyAny>> {
        let v = self
            .engine
            .reduce(&self.name, start, end, AggFunc::Avg)
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Sum over `[start, end)`.
    fn sum(&self, py: Python<'_>, start: i64, end: i64) -> PyResult<Py<PyAny>> {
        let v = self
            .engine
            .reduce(&self.name, start, end, AggFunc::Sum)
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Number of segments over `[start, end)`.
    fn count(&self, py: Python<'_>, start: i64, end: i64) -> PyResult<Py<PyAny>> {
        let v = self
            .engine
            .reduce(&self.name, start, end, AggFunc::Count)
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Layer history, optionally filtered to layers overlapping `range`.
    #[pyo3(signature = (range = None))]
    fn history(&self, py: Python<'_>, range: Option<(i64, i64)>) -> PyResult<Py<PyAny>> {
        let layers = self.engine.history(&self.name, range).map_err(exec_err)?;
        layers_to_py(py, layers)
    }

    /// Set the time-to-live of this lens.
    fn set_ttl(&self, secs: i64) -> PyResult<()> {
        self.engine.set_ttl(&self.name, secs).map_err(exec_err)
    }

    /// Remove the time-to-live of this lens.
    fn unset_ttl(&self) -> PyResult<()> {
        self.engine.unset_ttl(&self.name).map_err(exec_err)
    }

    /// Set the compaction threshold override of this lens.
    fn set_compact(&self, threshold: usize) -> PyResult<()> {
        self.engine
            .set_compact(&self.name, threshold)
            .map_err(exec_err)
    }

    /// Remove the compaction threshold override of this lens.
    fn unset_compact(&self) -> PyResult<()> {
        self.engine.unset_compact(&self.name).map_err(exec_err)
    }

    /// Drop this lens.
    fn drop(&self) -> PyResult<()> {
        self.engine.drop_lens(&self.name).map_err(exec_err)
    }
}

impl_expr_ops!(PyLens);

// ---------------------------------------------------------------------------
// LayerInfo
// ---------------------------------------------------------------------------

/// Metadata about one layer.
#[pyclass(name = "LayerInfo", frozen, get_all)]
struct PyLayerInfo {
    id: u64,
    written_at: i64,
    min_start: i64,
    max_end: i64,
    tau_count: usize,
}

#[pymethods]
impl PyLayerInfo {
    fn __repr__(&self) -> String {
        format!(
            "LayerInfo(id={}, written_at={}, min_start={}, max_end={}, tau_count={})",
            self.id, self.written_at, self.min_start, self.max_end, self.tau_count
        )
    }
}

// ---------------------------------------------------------------------------
// Transaction
// ---------------------------------------------------------------------------

/// Context manager that commits on success and rolls back on an exception.
#[pyclass(name = "Transaction")]
struct PyTransaction {
    engine: Arc<Tau>,
}

#[pymethods]
impl PyTransaction {
    fn __enter__(&self) -> PyResult<()> {
        self.engine.begin().map_err(exec_err)
    }

    fn __exit__(
        &self,
        exc_type: &Bound<'_, PyAny>,
        _exc: &Bound<'_, PyAny>,
        _tb: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        if exc_type.is_none() {
            self.engine.commit().map_err(exec_err)?;
        } else {
            self.engine.rollback().map_err(exec_err)?;
        }
        Ok(false)
    }
}

// ---------------------------------------------------------------------------
// Tau
// ---------------------------------------------------------------------------

/// In-memory, WAL-backed or disk-backed Tau engine.
#[pyclass(name = "Tau")]
struct PyTau {
    inner: Arc<Tau>,
}

#[pymethods]
impl PyTau {
    /// In-memory engine with a `default` database.
    #[new]
    #[pyo3(signature = (compact_threshold = libtau::COMPACT_THRESHOLD))]
    fn new(compact_threshold: usize) -> PyResult<Self> {
        let inner = Tau::with_threshold(compact_threshold);
        inner.create_database("default").map_err(exec_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// WAL-backed engine. Creates or replays a `default` database.
    #[staticmethod]
    #[pyo3(signature = (path, compact_threshold = libtau::COMPACT_THRESHOLD))]
    fn open_wal(path: PathBuf, compact_threshold: usize) -> PyResult<Self> {
        let inner = Tau::open_wal_threshold(path, compact_threshold).map_err(io_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Alias of [`PyTau::open_wal`], kept for earlier examples.
    #[staticmethod]
    #[pyo3(signature = (path))]
    fn with_wal(path: PathBuf) -> PyResult<Self> {
        Self::open_wal(path, libtau::COMPACT_THRESHOLD)
    }

    /// Disk-backed engine. Databases persist under `dir`.
    #[staticmethod]
    #[pyo3(signature = (dir, compact_threshold = libtau::COMPACT_THRESHOLD, wal_fsync_each = true, wal_max_bytes = None))]
    fn open_disk(
        dir: PathBuf,
        compact_threshold: usize,
        wal_fsync_each: bool,
        wal_max_bytes: Option<u64>,
    ) -> PyResult<Self> {
        let inner = Tau::open_disk_options(dir, compact_threshold, wal_fsync_each, wal_max_bytes)
            .map_err(io_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Alias of [`PyTau::open_disk`], kept for earlier examples.
    #[staticmethod]
    #[pyo3(signature = (dir))]
    fn with_disk_backend(dir: PathBuf) -> PyResult<Self> {
        Self::open_disk(dir, libtau::COMPACT_THRESHOLD, true, None)
    }

    const fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __exit__(
        &self,
        _exc_type: &Bound<'_, PyAny>,
        _exc: &Bound<'_, PyAny>,
        _tb: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        self.inner.flush_wal().map_err(io_err)?;
        Ok(false)
    }

    fn __repr__(&self) -> String {
        format!("Tau(active={:?})", self.inner.active())
    }

    /// The active database name, or `None`.
    #[getter]
    fn active(&self) -> Option<String> {
        self.inner.active()
    }

    /// Sorted database names.
    #[getter]
    fn databases(&self) -> Vec<String> {
        self.inner.databases()
    }

    /// Sorted lens names in the active database.
    #[getter]
    fn lenses(&self) -> PyResult<Vec<String>> {
        self.inner.lenses().map_err(exec_err)
    }

    /// Whether a transaction is open.
    #[getter]
    fn is_in_transaction(&self) -> bool {
        self.inner.is_in_transaction()
    }

    /// `engine[name]` is `engine.lens(name)`.
    fn __getitem__(&self, name: &str) -> PyLens {
        PyLens {
            engine: self.inner.clone(),
            name: name.to_string(),
        }
    }

    /// Create a named database.
    fn create_database(&self, name: &str) -> PyResult<()> {
        self.inner.create_database(name).map_err(exec_err)
    }

    /// Drop a named database.
    fn drop_database(&self, name: &str) -> PyResult<()> {
        self.inner.drop_database(name).map_err(exec_err)
    }

    /// Select the active database.
    fn use_database(&self, name: &str) -> PyResult<()> {
        self.inner.use_database(name).map_err(exec_err)
    }

    /// A handle to a named lens.
    fn lens(&self, name: &str) -> PyLens {
        PyLens {
            engine: self.inner.clone(),
            name: name.to_string(),
        }
    }

    /// Create a 1-D base lens.
    fn create_lens(&self, name: &str, ty: &str) -> PyResult<PyLens> {
        let ty = parse_type(ty)?;
        self.inner.create_lens(name, ty).map_err(exec_err)?;
        Ok(self.lens(name))
    }

    /// Create a multi-axis base lens.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 extracts these owned containers from Python objects"
    )]
    fn create_lens_nd(&self, name: &str, ty: &str, axes: Vec<String>) -> PyResult<PyLens> {
        let ty = parse_type(ty)?;
        let axes_ref: Vec<&str> = axes.iter().map(String::as_str).collect();
        self.inner
            .create_lens_nd(name, ty, &axes_ref)
            .map_err(exec_err)?;
        Ok(self.lens(name))
    }

    /// Create a lazy derived lens.
    #[pyo3(signature = (name, expr, range = None))]
    fn derive(
        &self,
        name: &str,
        expr: &Bound<'_, PyAny>,
        range: Option<(i64, i64)>,
    ) -> PyResult<PyLens> {
        let expr = to_expr(expr)?;
        self.inner.derive(name, expr, range).map_err(exec_err)?;
        Ok(self.lens(name))
    }

    /// Create a materialised lens, refreshed when its sources change.
    #[pyo3(signature = (name, expr, range = None))]
    fn xderive(
        &self,
        name: &str,
        expr: &Bound<'_, PyAny>,
        range: Option<(i64, i64)>,
    ) -> PyResult<PyLens> {
        let expr = to_expr(expr)?;
        self.inner.xderive(name, expr, range).map_err(exec_err)?;
        Ok(self.lens(name))
    }

    /// Drop a lens.
    fn drop_lens(&self, name: &str) -> PyResult<()> {
        self.inner.drop_lens(name).map_err(exec_err)
    }

    /// Set a time-to-live in seconds.
    fn set_ttl(&self, name: &str, secs: i64) -> PyResult<()> {
        self.inner.set_ttl(name, secs).map_err(exec_err)
    }

    /// Remove a time-to-live.
    fn unset_ttl(&self, name: &str) -> PyResult<()> {
        self.inner.unset_ttl(name).map_err(exec_err)
    }

    /// Set a compaction threshold override.
    fn set_compact(&self, name: &str, threshold: usize) -> PyResult<()> {
        self.inner.set_compact(name, threshold).map_err(exec_err)
    }

    /// Remove a compaction threshold override.
    fn unset_compact(&self, name: &str) -> PyResult<()> {
        self.inner.unset_compact(name).map_err(exec_err)
    }

    /// Append one interval to a lens.
    fn append(&self, lens: &str, start: i64, end: i64, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let v = py_to_value(value)?;
        self.inner.append(lens, start, end, v).map_err(exec_err)
    }

    /// Append several non-overlapping intervals as one layer.
    fn append_batch(&self, lens: &str, taus: Vec<TauRow<'_>>) -> PyResult<()> {
        let mut converted = Vec::with_capacity(taus.len());
        for (s, e, v) in taus {
            converted.push((s, e, py_to_value(&v)?));
        }
        self.inner.append_batch(lens, converted).map_err(exec_err)
    }

    /// Append N-dimensional orthotopes as one layer.
    fn append_nd(&self, lens: &str, taus: Vec<NdRow<'_>>) -> PyResult<()> {
        let mut converted = Vec::with_capacity(taus.len());
        for (coords, v) in taus {
            converted.push((coords, py_to_value(&v)?));
        }
        self.inner.append_nd(lens, converted).map_err(exec_err)
    }

    /// Bulk-load a CSV file into a lens.
    fn copy_csv(&self, lens: &str, path: PathBuf) -> PyResult<()> {
        self.inner.copy_csv(lens, path).map_err(exec_err)
    }

    /// Point lookup at valid time `t`.
    fn at(&self, py: Python<'_>, lens: &str, t: i64) -> PyResult<Py<PyAny>> {
        let v = self.inner.at(lens, t).map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Point lookup as of transaction time `as_of`.
    fn at_as_of(&self, py: Python<'_>, lens: &str, t: i64, as_of: i64) -> PyResult<Py<PyAny>> {
        let v = self.inner.at_as_of(lens, t, as_of).map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Point lookup pinned to one layer id.
    fn at_layer(&self, py: Python<'_>, lens: &str, t: i64, layer_id: u64) -> PyResult<Py<PyAny>> {
        let v = self.inner.at_layer(lens, t, layer_id).map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// N-dimensional point lookup.
    #[pyo3(signature = (lens, coords, as_of = None))]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 extracts these owned containers from Python objects"
    )]
    fn at_nd(
        &self,
        py: Python<'_>,
        lens: &str,
        coords: Vec<i64>,
        as_of: Option<i64>,
    ) -> PyResult<Py<PyAny>> {
        let v = self.inner.at_nd(lens, &coords, as_of).map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Range scan over `[start, end)`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the signature mirrors the documented Python API"
    )]
    #[pyo3(signature = (lens, start, end, *, r#where = None, limit = None, offset = None))]
    fn range(
        &self,
        py: Python<'_>,
        lens: &str,
        start: i64,
        end: i64,
        r#where: Option<&Bound<'_, PyAny>>,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> PyResult<Py<PyAny>> {
        let filter = r#where.map(to_expr).transpose()?;
        let mut query = self.inner.range(lens, start, end);
        if let Some(f) = filter {
            query = query.filter(f);
        }
        if let Some(n) = limit {
            query = query.limit(n);
        }
        if let Some(n) = offset {
            query = query.offset(n);
        }
        segments_to_py(py, query.collect().map_err(exec_err)?)
    }

    /// N-dimensional range scan with the remaining axes fixed.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 extracts these owned containers from Python objects"
    )]
    fn range_nd(
        &self,
        py: Python<'_>,
        lens: &str,
        start: i64,
        end: i64,
        fixed: Vec<i64>,
    ) -> PyResult<Py<PyAny>> {
        let segs = self
            .inner
            .range_nd(lens, start, end, &fixed)
            .map_err(exec_err)?;
        segments_to_py(py, segs)
    }

    /// Aggregate over `[start, end)`.
    fn reduce(
        &self,
        py: Python<'_>,
        lens: &str,
        start: i64,
        end: i64,
        func: &str,
    ) -> PyResult<Py<PyAny>> {
        let agg = parse_agg(func)?;
        let v = self.inner.reduce(lens, start, end, agg).map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Layer history, optionally filtered to layers overlapping `range`.
    #[pyo3(signature = (lens, range = None))]
    fn history(
        &self,
        py: Python<'_>,
        lens: &str,
        range: Option<(i64, i64)>,
    ) -> PyResult<Py<PyAny>> {
        let layers = self.inner.history(lens, range).map_err(exec_err)?;
        layers_to_py(py, layers)
    }

    /// Back up a database to a WAL file at `path`.
    fn backup(&self, db_name: &str, path: PathBuf) -> PyResult<()> {
        self.inner.backup(db_name, path).map_err(exec_err)
    }

    /// Restore a database from a backup WAL file at `path`.
    fn restore(&self, db_name: &str, path: PathBuf) -> PyResult<()> {
        self.inner.restore(db_name, path).map_err(exec_err)
    }

    /// Begin a transaction.
    fn begin(&self) -> PyResult<()> {
        self.inner.begin().map_err(exec_err)
    }

    /// Commit the active transaction.
    fn commit(&self) -> PyResult<()> {
        self.inner.commit().map_err(exec_err)
    }

    /// Roll back the active transaction.
    fn rollback(&self) -> PyResult<()> {
        self.inner.rollback().map_err(exec_err)
    }

    /// Context manager: commits on success, rolls back on an exception.
    fn transaction(&self) -> PyTransaction {
        PyTransaction {
            engine: self.inner.clone(),
        }
    }

    /// Pin the clock to `ms`, or restore the system clock with `None`.
    #[pyo3(signature = (ms = None))]
    fn set_fixed_clock_ms(&self, ms: Option<i64>) {
        match ms {
            Some(ms) => self.inner.clock().set_fixed_now_ms(ms),
            None => self.inner.clock().clear_fixed(),
        }
    }

    /// Current engine time in milliseconds.
    fn now_ms(&self) -> i64 {
        self.inner.clock().now_ms()
    }

    /// Make the `nth` next WAL write fail.
    fn arm_wal_write_failure(&self, nth: u64) {
        self.inner.faults().arm_wal_write_failure(nth);
    }

    /// Cancel an armed WAL fault.
    fn disarm_faults(&self) {
        self.inner.faults().disarm();
    }

    /// Enable or disable per-record WAL fsync.
    fn set_wal_fsync_each(&self, on: bool) {
        self.inner.set_wal_fsync_each(on);
    }

    /// Set a soft WAL size cap in bytes.
    fn set_wal_max_bytes(&self, bytes: u64) {
        self.inner.set_wal_max_bytes(bytes);
    }

    /// Flush and sync the WAL files.
    fn flush_wal(&self) -> PyResult<()> {
        self.inner.flush_wal().map_err(io_err)
    }
}

// ---------------------------------------------------------------------------
// Module functions
// ---------------------------------------------------------------------------

/// Reference another lens by name inside an expression.
#[pyfunction]
fn lens(name: &str) -> PyExpr {
    PyExpr {
        inner: libtau::lens(name),
    }
}

/// Wrap a constant value as an expression.
#[pyfunction]
fn lit(value: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
    Ok(PyExpr {
        inner: libtau::lit(py_to_value(value)?),
    })
}

fn agg_expr(func: AggFunc, lens: &str, rel_start: i64, rel_end: i64) -> PyExpr {
    PyExpr {
        inner: libtau::agg(func, lens, rel_start, rel_end),
    }
}

/// Rolling minimum of `lens` over `[t + rel_start, t + rel_end)`.
#[pyfunction]
fn min(lens: &str, rel_start: i64, rel_end: i64) -> PyExpr {
    agg_expr(AggFunc::Min, lens, rel_start, rel_end)
}

/// Rolling maximum of `lens` over `[t + rel_start, t + rel_end)`.
#[pyfunction]
fn max(lens: &str, rel_start: i64, rel_end: i64) -> PyExpr {
    agg_expr(AggFunc::Max, lens, rel_start, rel_end)
}

/// Rolling time-weighted mean of `lens` over `[t + rel_start, t + rel_end)`.
#[pyfunction]
fn avg(lens: &str, rel_start: i64, rel_end: i64) -> PyExpr {
    agg_expr(AggFunc::Avg, lens, rel_start, rel_end)
}

/// Rolling sum of `lens` over `[t + rel_start, t + rel_end)`.
#[pyfunction]
fn sum(lens: &str, rel_start: i64, rel_end: i64) -> PyExpr {
    agg_expr(AggFunc::Sum, lens, rel_start, rel_end)
}

/// Rolling count of `lens` over `[t + rel_start, t + rel_end)`.
#[pyfunction]
fn count(lens: &str, rel_start: i64, rel_end: i64) -> PyExpr {
    agg_expr(AggFunc::Count, lens, rel_start, rel_end)
}

#[pymodule]
fn tau(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyTau>()?;
    m.add_class::<PyLens>()?;
    m.add_class::<PyExpr>()?;
    m.add_class::<PyLayerInfo>()?;
    m.add_class::<PyTransaction>()?;
    m.add("TauError", m.py().get_type::<TauError>())?;
    m.add_function(wrap_pyfunction!(lens, m)?)?;
    m.add_function(wrap_pyfunction!(lit, m)?)?;
    m.add_function(wrap_pyfunction!(min, m)?)?;
    m.add_function(wrap_pyfunction!(max, m)?)?;
    m.add_function(wrap_pyfunction!(avg, m)?)?;
    m.add_function(wrap_pyfunction!(sum, m)?)?;
    m.add_function(wrap_pyfunction!(count, m)?)?;
    Ok(())
}
