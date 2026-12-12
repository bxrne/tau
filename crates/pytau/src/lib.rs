//! tau: Python bindings to embed the Tau bitemporal time-series engine.
//!
//! The module is a typed, Pythonic wrapper over `libtau`. Operations are
//! direct method calls, not SQL strings. Results are Python-native types.
//! Errors are [`TauError`].
//!
//! ```python
//! import tau
//!
//! engine = tau.Tau()
//! temp = engine.create_lens("temp", float)
//! temp.append(0, 3600, 18.5)
//! assert temp.at(1800) == 18.5
//! ```
//!
//! # Dtypes
//!
//! `create_lens(name, dtype)` requires a dtype. One coercion accepts
//! `tau.DType.FLOAT`, the builtin `float`, the name `"float"`, or a numpy
//! dtype such as `numpy.float64`, and likewise for `int`, `str` and `bool`.
//! Numpy is imported only when another form does not match.
//!
//! # numpy, pandas and matplotlib
//!
//! The core module has no third-party imports. Each export imports its
//! library lazily on first call:
//!
//! - `Lens.to_numpy()` returns a structured array with `start`, `end` and
//!   `value` fields. Bounds default to the full time axis.
//! - `Lens.to_frame()` returns a pandas `DataFrame` with the same columns.
//! - `Lens.to_step()` returns `(x, y)` for `ax.step(x, y, where="post")`.
//!   A gap between segments inserts one NaN so the line breaks.
//! - `Lens.append_array()` and `Lens.append_frame()` bulk-load parallel
//!   arrays or a dataframe as one atomic layer. They convert through
//!   `tolist()`, so they need no imports at all.
//! - `Lens.load()` is the one ingestion entry point. It accepts a CSV path,
//!   a frame-like or mapping source, a structured array, an iterable of
//!   `(start, end, value)` triples, or a loader object whose
//!   `__tau_batches__()` yields one batch per layer. It returns the row
//!   count loaded.

use std::path::PathBuf;
use std::sync::Arc;

use libtau::{AggFunc, BinOp, ExecError, Expr, Tau, Type, UnOp, Value};
use pyo3::exceptions::{PyOSError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PySlice, PyString};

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

/// Load a signing key file, generating and saving a fresh key when missing.
#[cfg(feature = "signing")]
fn load_or_generate_signing_key(key_path: &std::path::Path) -> PyResult<libtau::HybridSigningKey> {
    if key_path.exists() {
        libtau::HybridSigningKey::load_from_file(key_path).map_err(io_err)
    } else {
        libtau::HybridSigningKey::generate_key_file(key_path).map_err(io_err)
    }
}

/// Resolve a dtype specification to a Tau [`Type`].
///
/// Accepted forms: a [`PyDType`], the builtin types `int`, `float`, `str` and
/// `bool`, the names `"int"`, `"float"`, `"str"` and `"bool"`, and numpy
/// dtypes or scalar types such as `numpy.float64`. Numpy is imported lazily,
/// only when none of the dependency-free forms match.
fn coerce_dtype(obj: &Bound<'_, PyAny>) -> PyResult<Type> {
    if let Ok(dt) = obj.extract::<PyRef<'_, PyDType>>() {
        return Ok(dt.inner);
    }
    let py = obj.py();
    if obj.is(py.get_type::<PyBool>().as_any()) {
        return Ok(Type::Bool);
    }
    if obj.is(py.get_type::<PyInt>().as_any()) {
        return Ok(Type::Int);
    }
    if obj.is(py.get_type::<PyFloat>().as_any()) {
        return Ok(Type::Float);
    }
    if obj.is(py.get_type::<PyString>().as_any()) {
        return Ok(Type::Str);
    }
    let name = obj.extract::<String>().ok();
    if let Some(n) = &name
        && let Some(ty) = Type::parse(n)
    {
        return Ok(ty);
    }
    match dtype_from_numpy(obj) {
        Ok(ty) => Ok(ty),
        Err(_) => match name {
            Some(n) => Err(PyValueError::new_err(format!(
                "unknown dtype: {n}. Must be one of: int, float, str, bool"
            ))),
            None => Err(PyTypeError::new_err(format!(
                "cannot interpret {} as a tau dtype",
                obj.get_type().name()?
            ))),
        },
    }
}

/// Resolve a numpy dtype, scalar type or dtype name to a Tau [`Type`].
///
/// Imports numpy on every call; callers use this only as a fallback.
fn dtype_from_numpy(obj: &Bound<'_, PyAny>) -> PyResult<Type> {
    let np = PyModule::import(obj.py(), "numpy")?;
    let dtype = np.getattr("dtype")?.call1((obj,))?;
    let kind = dtype.getattr("kind")?.extract::<String>()?;
    match kind.as_str() {
        "i" | "u" => Ok(Type::Int),
        "f" => Ok(Type::Float),
        "b" => Ok(Type::Bool),
        "U" | "S" => Ok(Type::Str),
        _ => Err(PyValueError::new_err(format!(
            "unsupported numpy dtype kind: {kind}. Must be one of: int, float, str, bool"
        ))),
    }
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
/// `int`. Without that order, `True` would become `Value::Int(1)`. After the
/// builtin types, the fallbacks accept numpy scalars: `numpy.bool_`,
/// `numpy.int*`, `numpy.float*` and `numpy.str_`.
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
    if let Ok(b) = obj.extract::<bool>() {
        return Ok(Value::Bool(b));
    }
    if let Ok(i) = obj.extract::<i64>() {
        return Ok(Value::Int(i));
    }
    if let Ok(f) = obj.extract::<f64>() {
        return Ok(Value::Float(f));
    }
    if let Ok(s) = obj.extract::<String>() {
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

/// Declared value type of a base lens: `DType.INT`, `DType.FLOAT`,
/// `DType.STR` or `DType.BOOL`.
///
/// The constants are attached to the class in the module initialiser. Anywhere
/// a dtype is accepted, the builtin types and their names work too.
#[pyclass(name = "DType", frozen)]
#[derive(Clone, Copy)]
struct PyDType {
    inner: Type,
}

#[pymethods]
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "PyO3 methods borrow the receiver"
)]
impl PyDType {
    /// Short lowercase tag: `int`, `float`, `str` or `bool`.
    #[getter]
    const fn name(&self) -> &'static str {
        self.inner.as_str()
    }

    fn __repr__(&self) -> String {
        let variant = match self.inner {
            Type::Int => "INT",
            Type::Float => "FLOAT",
            Type::Str => "STR",
            Type::Bool => "BOOL",
        };
        format!("DType.{variant}")
    }

    const fn __str__(&self) -> &'static str {
        self.inner.as_str()
    }
}

/// Numpy dtype string for the value field of a structured export.
///
/// Float columns stay float so `None` becomes NaN. Other columns fall back to
/// object when a null is present, because numpy cannot store `None` in an
/// integer or boolean field. Strings are always object to avoid fixed-width
/// truncation, and mixed or empty exports are object as well.
fn numpy_value_dtype(segments: &[(i64, i64, Value)]) -> &'static str {
    let mut kind: Option<Type> = None;
    let mut has_null = false;
    for (_, _, value) in segments {
        match value.ty() {
            Some(ty) => match kind {
                None => kind = Some(ty),
                Some(k) if k == ty => {}
                Some(_) => return "O",
            },
            None => has_null = true,
        }
    }
    match (kind, has_null) {
        (Some(Type::Float), _) => "<f8",
        (Some(Type::Int), false) => "<i8",
        (Some(Type::Bool), false) => "?",
        _ => "O",
    }
}

/// Convert an array-like to a Python list through `tolist()` when present.
///
/// Numpy arrays and pandas Series expose `tolist()`. Plain sequences are used
/// as they are, so no array library is imported.
fn array_to_list<'py>(obj: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if obj.hasattr("tolist")? {
        obj.call_method0("tolist")
    } else if obj.hasattr("to_list")? {
        // polars Series use to_list() where numpy and pandas use tolist().
        obj.call_method0("to_list")
    } else {
        Ok(obj.clone())
    }
}

/// One converted `(start, end, value)` row ready for a batch append.
type ConvRow = (i64, i64, Value);

/// Convert three parallel column objects to rows. Lengths must be equal.
fn columns_to_rows(
    py: Python<'_>,
    starts_obj: &Bound<'_, PyAny>,
    ends_obj: &Bound<'_, PyAny>,
    values_obj: &Bound<'_, PyAny>,
) -> PyResult<Vec<ConvRow>> {
    let starts: Vec<i64> = array_to_list(starts_obj)?.extract()?;
    let ends: Vec<i64> = array_to_list(ends_obj)?.extract()?;
    let values: Vec<Py<PyAny>> = array_to_list(values_obj)?.extract()?;
    if starts.len() != ends.len() || starts.len() != values.len() {
        return Err(PyValueError::new_err(format!(
            "columns need equal lengths, got start={}, end={}, values={}",
            starts.len(),
            ends.len(),
            values.len()
        )));
    }
    let mut rows = Vec::with_capacity(starts.len());
    for ((s, e), value) in starts.into_iter().zip(ends).zip(values.iter()) {
        rows.push((s, e, py_to_value(value.bind(py))?));
    }
    Ok(rows)
}

/// Read one named column from a frame-like or mapping source.
fn column_of<'py>(source: &Bound<'py, PyAny>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    if source.hasattr("column_names")? && source.hasattr("column")? {
        // Arrow-style tables expose column_names and column(name).
        return source.call_method1("column", (name,));
    }
    source.get_item(name)
}

/// True when the source carries named columns: a frame-like object with
/// `columns`, an Arrow-style table, a dict, a mapping with the start key,
/// or a structured array whose dtype has field names.
fn is_column_source(source: &Bound<'_, PyAny>, start: &str) -> PyResult<bool> {
    if source.hasattr("columns")? {
        return Ok(true);
    }
    if source.hasattr("column_names")? && source.hasattr("column")? {
        return Ok(true);
    }
    if source.is_instance_of::<PyDict>() {
        return Ok(true);
    }
    if source.hasattr("keys")? && source.contains(start).unwrap_or(false) {
        return Ok(true);
    }
    if let Ok(dtype) = source.getattr("dtype")
        && let Ok(names) = dtype.getattr("names")
    {
        return Ok(!names.is_none());
    }
    Ok(false)
}

/// Collect an iterable of `(start, end, value)` triples into rows.
fn triples_to_rows(source: &Bound<'_, PyAny>) -> PyResult<Vec<ConvRow>> {
    let seq = array_to_list(source)?;
    let iter = seq.try_iter().map_err(|_| {
        PyTypeError::new_err(
            "load() source must be a path, loader, frame, mapping, structured \
             array, or iterable of (start, end, value) triples",
        )
    })?;
    let mut rows = Vec::new();
    for row in iter {
        let row = row?;
        let (s, e, v): TauRow<'_> = row
            .extract()
            .map_err(|_| PyTypeError::new_err("load() rows must be (start, end, value) triples"))?;
        rows.push((s, e, py_to_value(&v)?));
    }
    Ok(rows)
}

/// Count data rows in a CSV file loaded through `copy_csv`.
fn count_csv_rows(path: &PathBuf) -> PyResult<usize> {
    let text = std::fs::read_to_string(path).map_err(io_err)?;
    Ok(text
        .lines()
        .filter(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with('#')
        })
        .count())
}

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
        Expr::ident(&self.name)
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
        return Ok(Expr::ident(&l.name));
    }
    if let Ok(v) = py_to_value(obj) {
        return Ok(Expr::Lit(v));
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

/// A named handle to one lens of an engine.
///
/// The lens binds to the database that was active when the handle was
/// created. Every operation runs against that database, not against the
/// engine's mutable active-database cursor.
#[pyclass(name = "Lens", frozen)]
struct PyLens {
    engine: Arc<Tau>,
    name: String,
    /// Database the handle was created from. `None` when no database was
    /// active at creation time, so the operation fails with
    /// `NoActiveDatabase` like any other engine call.
    db: Option<String>,
}

/// Run a lens operation against the database the handle was created from.
///
/// libtau resolves every lens call through the active-database cursor, and
/// its public API has no database-scoped entry point. The closure therefore
/// re-selects the bound database first, then restores the cursor the caller
/// had chosen. libtau exposes no way to make the switch and the operation
/// one atomic step, so a `use_database` racing inside that short window on
/// another thread can still interleave. Single-database use is race-free.
fn run_bound<T>(
    engine: &Arc<Tau>,
    db: Option<&str>,
    name: &str,
    op: impl FnOnce(libtau::Lens<'_>) -> Result<T, ExecError>,
) -> Result<T, ExecError> {
    let lens = engine.lens(name);
    let Some(db) = db else {
        return op(lens);
    };
    let prev = engine.active();
    if prev.as_deref() == Some(db) {
        return op(lens);
    }
    engine.use_database(db)?;
    let result = op(engine.lens(name));
    if let Some(prev) = prev {
        // Best effort restore of the caller's cursor. The previous database
        // may be gone if another thread dropped it concurrently; the
        // operation result must win over that restore error.
        let _ = engine.use_database(&prev);
    }
    result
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
            inner: Expr::ident(&self.name),
        }
    }

    fn __repr__(&self) -> String {
        format!("Lens({:?}, db={:?})", self.name, self.db)
    }

    /// `lens[t]` is `lens.at(t)`. `lens[a:b]` is `lens.range(a, b)`.
    ///
    /// A missing bound means the full time axis: `None` start is `i64::MIN`
    /// and `None` stop is `i64::MAX`. A slice step other than `None` or `1`
    /// raises `TypeError`.
    fn __getitem__(&self, key: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let py = key.py();
        if let Ok(t) = key.extract::<i64>() {
            let engine = Arc::clone(&self.engine);
            let db = self.db.clone();
            let name = self.name.clone();
            let v = py
                .detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.at(t)))
                .map_err(exec_err)?;
            return Ok(value_to_py(py, v.as_ref()));
        }
        if let Ok(slice) = key.cast::<PySlice>() {
            let step: Option<i64> = slice.getattr("step")?.extract()?;
            if let Some(s) = step
                && s != 1
            {
                return Err(PyTypeError::new_err(format!(
                    "Lens slice step must be None or 1, got {s}"
                )));
            }
            let start: Option<i64> = slice.getattr("start")?.extract()?;
            let end: Option<i64> = slice.getattr("stop")?.extract()?;
            let start = start.unwrap_or(i64::MIN);
            let end = end.unwrap_or(i64::MAX);
            let engine = Arc::clone(&self.engine);
            let db = self.db.clone();
            let name = self.name.clone();
            let segs = py
                .detach(move || {
                    run_bound(&engine, db.as_deref(), &name, |l| {
                        l.range(start, end).collect()
                    })
                })
                .map_err(exec_err)?;
            return segments_to_py(py, segs);
        }
        Err(PyTypeError::new_err("Lens index must be an int or a slice"))
    }

    /// Append one interval as a new layer.
    fn append(
        &self,
        py: Python<'_>,
        start: i64,
        end: i64,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let v = py_to_value(value)?;
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        py.detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.append(start, end, v)))
            .map_err(exec_err)
    }

    /// Append several non-overlapping intervals as one layer.
    fn append_batch(&self, py: Python<'_>, taus: Vec<TauRow<'_>>) -> PyResult<()> {
        let mut converted = Vec::with_capacity(taus.len());
        for (s, e, v) in taus {
            converted.push((s, e, py_to_value(&v)?));
        }
        self.append_converted_rows(py, converted)
    }

    /// Append parallel arrays of starts, ends and values as one layer.
    ///
    /// Accepts numpy arrays, pandas Series or plain sequences: each argument
    /// is converted through `tolist()` when available, so no array library is
    /// imported. The three arguments must have equal length.
    fn append_array(
        &self,
        py: Python<'_>,
        start: &Bound<'_, PyAny>,
        end: &Bound<'_, PyAny>,
        values: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let converted = columns_to_rows(py, start, end, values)?;
        self.append_converted_rows(py, converted)
    }

    /// Append a dataframe with start, end and value columns as one layer.
    ///
    /// Column names default to `start`, `end` and `value` and are configurable.
    /// Columns are read through `__getitem__` and `tolist()`, so a pandas
    /// `DataFrame` works without pandas being imported here.
    #[pyo3(signature = (frame, *, start = "start", end = "end", value = "value"))]
    fn append_frame(
        &self,
        py: Python<'_>,
        frame: &Bound<'_, PyAny>,
        start: &str,
        end: &str,
        value: &str,
    ) -> PyResult<()> {
        let starts = frame.get_item(start)?;
        let ends = frame.get_item(end)?;
        let values = frame.get_item(value)?;
        self.append_array(py, &starts, &ends, &values)
    }

    /// Load any supported source into this lens. Returns the row count.
    ///
    /// Accepted sources: a CSV path (`str` or path-like, in `copy_csv`
    /// format), a frame-like object or dict with `start`, `end` and
    /// `value` columns (names configurable), a structured array with
    /// those fields, an iterable of `(start, end, value)` triples, or a
    /// loader object whose `__tau_batches__()` yields batches. Each
    /// batch loads as one layer.
    #[pyo3(signature = (source, *, start = "start", end = "end", value = "value"))]
    fn load(
        &self,
        py: Python<'_>,
        source: &Bound<'_, PyAny>,
        start: &str,
        end: &str,
        value: &str,
    ) -> PyResult<usize> {
        self.load_source(py, source, start, end, value)
    }

    /// Append N-dimensional orthotopes as one layer.
    fn append_nd(&self, py: Python<'_>, taus: Vec<NdRow<'_>>) -> PyResult<()> {
        let mut converted = Vec::with_capacity(taus.len());
        for (coords, v) in taus {
            converted.push((coords, py_to_value(&v)?));
        }
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        py.detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.append_nd(converted)))
            .map_err(exec_err)
    }

    /// Bulk-load a CSV file into this lens.
    fn copy_csv(&self, py: Python<'_>, path: PathBuf) -> PyResult<()> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        py.detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.copy_csv(path)))
            .map_err(exec_err)
    }

    /// Point lookup at valid time `t`.
    ///
    /// `as_of` and `layer_id` are mutually exclusive; passing both raises
    /// `TypeError`.
    #[pyo3(signature = (t, *, as_of = None, layer_id = None))]
    fn at(
        &self,
        py: Python<'_>,
        t: i64,
        as_of: Option<i64>,
        layer_id: Option<u64>,
    ) -> PyResult<Py<PyAny>> {
        if let (Some(a), Some(id)) = (as_of, layer_id) {
            return Err(PyTypeError::new_err(format!(
                "at() arguments as_of and layer_id are mutually exclusive, \
                 but got as_of={a} with layer_id={id}"
            )));
        }
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let v = py
            .detach(move || {
                run_bound(&engine, db.as_deref(), &name, |l| match (as_of, layer_id) {
                    (Some(a), _) => l.at_as_of(t, a),
                    (_, Some(id)) => l.at_layer(t, id),
                    _ => l.at(t),
                })
            })
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// N-dimensional point lookup.
    ///
    /// `as_of` and `layer_id` are mutually exclusive; passing both raises
    /// `TypeError`.
    #[pyo3(signature = (coords, *, as_of = None, layer_id = None))]
    fn at_nd(
        &self,
        py: Python<'_>,
        coords: Vec<i64>,
        as_of: Option<i64>,
        layer_id: Option<u64>,
    ) -> PyResult<Py<PyAny>> {
        if let (Some(a), Some(id)) = (as_of, layer_id) {
            return Err(PyTypeError::new_err(format!(
                "at_nd() arguments as_of and layer_id are mutually exclusive, \
                 but got as_of={a} with layer_id={id}"
            )));
        }
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let v = py
            .detach(move || {
                run_bound(&engine, db.as_deref(), &name, |l| match (as_of, layer_id) {
                    (Some(a), _) => l.at_nd(&coords, Some(a)),
                    (_, Some(id)) => l.at_layer_nd(&coords, id),
                    _ => l.at_nd(&coords, None),
                })
            })
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Range scan over `[start, end)`.
    ///
    /// `as_of` pins the scan, filter included, to a transaction time and
    /// bypasses TTL.
    #[pyo3(signature = (start, end, *, r#where = None, limit = None, offset = None, as_of = None))]
    #[expect(
        clippy::too_many_arguments,
        reason = "the signature mirrors the Python range() keyword arguments"
    )]
    fn range(
        &self,
        py: Python<'_>,
        start: i64,
        end: i64,
        r#where: Option<&Bound<'_, PyAny>>,
        limit: Option<usize>,
        offset: Option<usize>,
        as_of: Option<i64>,
    ) -> PyResult<Py<PyAny>> {
        let filter = r#where.map(to_expr).transpose()?;
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let segs = py
            .detach(move || {
                run_bound(&engine, db.as_deref(), &name, |l| {
                    let mut query = l.range(start, end);
                    if let Some(f) = filter {
                        query = query.filter(f);
                    }
                    if let Some(n) = limit {
                        query = query.limit(n);
                    }
                    if let Some(n) = offset {
                        query = query.offset(n);
                    }
                    if let Some(a) = as_of {
                        query = query.as_of(a);
                    }
                    query.collect()
                })
            })
            .map_err(exec_err)?;
        segments_to_py(py, segs)
    }

    /// Range segments as a numpy structured array.
    ///
    /// The dtype has fields `start` and `end` (`<i8`) plus `value`, whose
    /// dtype is inferred from the non-null values: `<f8`, `<i8`, `?` or
    /// object. Empty and all-null exports use object. Bounds default to the
    /// full time axis. Numpy is imported lazily on first use.
    #[pyo3(signature = (start = None, end = None, *, as_of = None))]
    fn to_numpy(
        &self,
        py: Python<'_>,
        start: Option<i64>,
        end: Option<i64>,
        as_of: Option<i64>,
    ) -> PyResult<Py<PyAny>> {
        let segs = self.collect_range(py, start, end, as_of)?;
        let value_dtype = numpy_value_dtype(&segs);
        let rows = segments_to_py(py, segs)?;
        let np = PyModule::import(py, "numpy")?;
        let fields = PyList::new(
            py,
            [("start", "<i8"), ("end", "<i8"), ("value", value_dtype)],
        )?;
        let dtype = np.getattr("dtype")?.call1((fields,))?;
        let array = np.getattr("array")?.call1((rows, dtype))?;
        Ok(array.unbind())
    }

    /// Range segments as a pandas `DataFrame` with `start`, `end` and `value`
    /// columns. Bounds default to the full time axis.
    ///
    /// Pandas is imported lazily on first use.
    #[pyo3(signature = (start = None, end = None, *, as_of = None))]
    fn to_frame(
        &self,
        py: Python<'_>,
        start: Option<i64>,
        end: Option<i64>,
        as_of: Option<i64>,
    ) -> PyResult<Py<PyAny>> {
        let segs = self.collect_range(py, start, end, as_of)?;
        let pd = PyModule::import(py, "pandas")?;
        let starts = PyList::new(py, segs.iter().map(|(s, _, _)| *s))?;
        let ends = PyList::new(py, segs.iter().map(|(_, e, _)| *e))?;
        let values = PyList::empty(py);
        for (_, _, v) in &segs {
            values.append(value_to_py(py, Some(v)))?;
        }
        let data = PyDict::new(py);
        data.set_item("start", starts)?;
        data.set_item("end", ends)?;
        data.set_item("value", values)?;
        let frame = pd.getattr("DataFrame")?.call1((data,))?;
        Ok(frame.unbind())
    }

    /// `(x, y)` points for a step plot of the range segments.
    ///
    /// Pass the result to `matplotlib.axes.Axes.step(x, y, where="post")`.
    /// Each segment contributes its start and end; a gap between segments adds
    /// one NaN so the line breaks instead of interpolating. No plotting or
    /// array library is imported.
    #[pyo3(signature = (start = None, end = None, *, as_of = None))]
    fn to_step(
        &self,
        py: Python<'_>,
        start: Option<i64>,
        end: Option<i64>,
        as_of: Option<i64>,
    ) -> PyResult<(Py<PyList>, Py<PyList>)> {
        let segs = self.collect_range(py, start, end, as_of)?;
        let xs = PyList::empty(py);
        let ys = PyList::empty(py);
        let mut prev_end: Option<i64> = None;
        for (s, e, v) in segs {
            if let Some(pe) = prev_end
                && s > pe
            {
                xs.append(pe)?;
                ys.append(f64::NAN)?;
            }
            let value = value_to_py(py, Some(&v));
            xs.append(s)?;
            ys.append(value.clone_ref(py))?;
            xs.append(e)?;
            ys.append(value)?;
            prev_end = Some(e);
        }
        Ok((xs.unbind(), ys.unbind()))
    }

    /// N-dimensional range scan with the remaining axes fixed.
    #[pyo3(signature = (start, end, fixed, *, as_of = None))]
    fn range_nd(
        &self,
        py: Python<'_>,
        start: i64,
        end: i64,
        fixed: Vec<i64>,
        as_of: Option<i64>,
    ) -> PyResult<Py<PyAny>> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let segs = py
            .detach(move || {
                run_bound(&engine, db.as_deref(), &name, |l| {
                    l.range_nd(start, end, &fixed, as_of)
                })
            })
            .map_err(exec_err)?;
        segments_to_py(py, segs)
    }

    /// Aggregate over `[start, end)`.
    #[pyo3(signature = (start, end, func, *, as_of = None))]
    fn reduce(
        &self,
        py: Python<'_>,
        start: i64,
        end: i64,
        func: &str,
        as_of: Option<i64>,
    ) -> PyResult<Py<PyAny>> {
        let agg = parse_agg(func)?;
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let v = py
            .detach(move || {
                run_bound(&engine, db.as_deref(), &name, |l| {
                    l.reduce(start, end, agg, as_of)
                })
            })
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Minimum over `[start, end)`.
    #[pyo3(signature = (start, end, *, as_of = None))]
    fn min(&self, py: Python<'_>, start: i64, end: i64, as_of: Option<i64>) -> PyResult<Py<PyAny>> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let v = py
            .detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.min(start, end, as_of)))
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Maximum over `[start, end)`.
    #[pyo3(signature = (start, end, *, as_of = None))]
    fn max(&self, py: Python<'_>, start: i64, end: i64, as_of: Option<i64>) -> PyResult<Py<PyAny>> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let v = py
            .detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.max(start, end, as_of)))
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Time-weighted mean over `[start, end)`.
    #[pyo3(signature = (start, end, *, as_of = None))]
    fn avg(&self, py: Python<'_>, start: i64, end: i64, as_of: Option<i64>) -> PyResult<Py<PyAny>> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let v = py
            .detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.avg(start, end, as_of)))
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Sum over `[start, end)`.
    #[pyo3(signature = (start, end, *, as_of = None))]
    fn sum(&self, py: Python<'_>, start: i64, end: i64, as_of: Option<i64>) -> PyResult<Py<PyAny>> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let v = py
            .detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.sum(start, end, as_of)))
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Number of segments over `[start, end)`.
    #[pyo3(signature = (start, end, *, as_of = None))]
    fn count(
        &self,
        py: Python<'_>,
        start: i64,
        end: i64,
        as_of: Option<i64>,
    ) -> PyResult<Py<PyAny>> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let v = py
            .detach(move || {
                run_bound(&engine, db.as_deref(), &name, |l| {
                    l.count(start, end, as_of)
                })
            })
            .map_err(exec_err)?;
        Ok(value_to_py(py, v.as_ref()))
    }

    /// Rolling minimum over `[t + rel_start, t + rel_end)`.
    fn min_over(&self, rel_start: i64, rel_end: i64) -> PyExpr {
        PyExpr {
            inner: self.handle().min_over(rel_start, rel_end),
        }
    }

    /// Rolling maximum over `[t + rel_start, t + rel_end)`.
    fn max_over(&self, rel_start: i64, rel_end: i64) -> PyExpr {
        PyExpr {
            inner: self.handle().max_over(rel_start, rel_end),
        }
    }

    /// Rolling time-weighted mean over `[t + rel_start, t + rel_end)`.
    fn avg_over(&self, rel_start: i64, rel_end: i64) -> PyExpr {
        PyExpr {
            inner: self.handle().avg_over(rel_start, rel_end),
        }
    }

    /// Rolling sum over `[t + rel_start, t + rel_end)`.
    fn sum_over(&self, rel_start: i64, rel_end: i64) -> PyExpr {
        PyExpr {
            inner: self.handle().sum_over(rel_start, rel_end),
        }
    }

    /// Rolling count over `[t + rel_start, t + rel_end)`.
    fn count_over(&self, rel_start: i64, rel_end: i64) -> PyExpr {
        PyExpr {
            inner: self.handle().count_over(rel_start, rel_end),
        }
    }

    /// Layer history, optionally filtered to layers overlapping `range`.
    ///
    /// Only base and materialised lenses have layers; calling this on a
    /// lazy derived lens raises `TauError`.
    #[pyo3(signature = (range = None))]
    fn history(&self, py: Python<'_>, range: Option<(i64, i64)>) -> PyResult<Py<PyAny>> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let layers = py
            .detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.history(range)))
            .map_err(exec_err)?;
        layers_to_py(py, layers)
    }

    /// Summary info for this lens: schema, storage counts and
    /// dtype-dynamic value stats over the resolved segments.
    ///
    /// Live info applies TTL; `as_of` pins the view to a transaction
    /// time and bypasses TTL. Statistics are per segment, matching a
    /// `describe()` of `to_frame()`. Multi-axis lenses report storage
    /// facts only (`stats` is `None`).
    #[pyo3(signature = (*, as_of = None))]
    fn info(&self, py: Python<'_>, as_of: Option<i64>) -> PyResult<PyLensInfo> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        let inner = py
            .detach(move || {
                run_bound(&engine, db.as_deref(), &name, |l| {
                    as_of.map_or_else(|| l.info(), |a| l.info_as_of(a))
                })
            })
            .map_err(exec_err)?;
        Ok(PyLensInfo { inner })
    }

    /// Alias of `info`, matching the pandas `describe` name.
    #[pyo3(signature = (*, as_of = None))]
    fn describe(&self, py: Python<'_>, as_of: Option<i64>) -> PyResult<PyLensInfo> {
        self.info(py, as_of)
    }

    /// Set the time-to-live of this lens.
    fn set_ttl(&self, secs: i64) -> PyResult<()> {
        self.bound_admin(|l| l.set_ttl(secs).map(|_| ()))
            .map_err(exec_err)
    }

    /// Remove the time-to-live of this lens.
    fn unset_ttl(&self) -> PyResult<()> {
        self.bound_admin(|l| l.unset_ttl().map(|_| ()))
            .map_err(exec_err)
    }

    /// Set the compaction threshold override of this lens.
    fn set_compact(&self, threshold: usize) -> PyResult<()> {
        self.bound_admin(|l| l.set_compact(threshold).map(|_| ()))
            .map_err(exec_err)
    }

    /// Remove the compaction threshold override of this lens.
    fn unset_compact(&self) -> PyResult<()> {
        self.bound_admin(|l| l.unset_compact().map(|_| ()))
            .map_err(exec_err)
    }

    /// Drop this lens.
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the fn item libtau::Lens::drop fails higher-ranked lifetime check here"
    )]
    fn drop(&self) -> PyResult<()> {
        self.bound_admin(|l| l.drop()).map_err(exec_err)
    }
}

impl PyLens {
    /// A borrowed handle to this lens on its engine.
    fn handle(&self) -> libtau::Lens<'_> {
        self.engine.lens(&self.name)
    }

    /// Collect range segments, defaulting the bounds to the full time axis.
    fn collect_range(
        &self,
        py: Python<'_>,
        start: Option<i64>,
        end: Option<i64>,
        as_of: Option<i64>,
    ) -> PyResult<Vec<(i64, i64, Value)>> {
        let start = start.unwrap_or(i64::MIN);
        let end = end.unwrap_or(i64::MAX);
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        py.detach(move || {
            run_bound(&engine, db.as_deref(), &name, |l| {
                let mut query = l.range(start, end);
                if let Some(a) = as_of {
                    query = query.as_of(a);
                }
                query.collect()
            })
        })
        .map_err(exec_err)
    }

    /// Append already converted rows as one layer.
    fn append_converted_rows(&self, py: Python<'_>, rows: Vec<ConvRow>) -> PyResult<()> {
        let engine = Arc::clone(&self.engine);
        let db = self.db.clone();
        let name = self.name.clone();
        py.detach(move || run_bound(&engine, db.as_deref(), &name, |l| l.append_batch(rows)))
            .map_err(exec_err)
    }

    /// Recursive worker for `load`. Loader batches recurse through here.
    fn load_source(
        &self,
        py: Python<'_>,
        source: &Bound<'_, PyAny>,
        start: &str,
        end: &str,
        value: &str,
    ) -> PyResult<usize> {
        if source.hasattr("__tau_batches__")? {
            let batches = source.call_method0("__tau_batches__")?;
            let mut total = 0usize;
            for batch in batches.try_iter()? {
                let batch = batch?;
                total = total.saturating_add(self.load_source(py, &batch, start, end, value)?);
            }
            return Ok(total);
        }
        if (source.is_instance_of::<PyString>() || source.hasattr("__fspath__")?)
            && let Ok(path) = source.extract::<PathBuf>()
        {
            self.copy_csv(py, path.clone())?;
            return count_csv_rows(&path);
        }
        let rows = if is_column_source(source, start)? {
            let starts = column_of(source, start)?;
            let ends = column_of(source, end)?;
            let values = column_of(source, value)?;
            columns_to_rows(py, &starts, &ends, &values)?
        } else {
            triples_to_rows(source)?
        };
        let n = rows.len();
        self.append_converted_rows(py, rows)?;
        Ok(n)
    }

    /// Run a synchronous admin operation against the bound database.
    fn bound_admin<T>(
        &self,
        op: impl FnOnce(libtau::Lens<'_>) -> Result<T, ExecError>,
    ) -> Result<T, ExecError> {
        run_bound(&self.engine, self.db.as_deref(), &self.name, op)
    }
}

impl_expr_ops!(PyLens);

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

/// Lens summary as a dict, dynamic on the dtype of the values. The `kind`
/// key is `numeric`, `str`, `bool` or `mixed`.
fn stats_to_dict(py: Python<'_>, stats: &libtau::LensStats) -> PyResult<Py<PyDict>> {
    use libtau::LensStats;
    let d = PyDict::new(py);
    match stats {
        LensStats::Numeric(s) => {
            d.set_item("kind", "numeric")?;
            d.set_item("count", s.count)?;
            d.set_item("missing", s.missing)?;
            d.set_item("non_finite", s.non_finite)?;
            d.set_item("min", s.min)?;
            d.set_item("max", s.max)?;
            d.set_item("mean", s.mean)?;
            d.set_item("stddev", s.stddev)?;
            d.set_item("p25", s.p25)?;
            d.set_item("p50", s.p50)?;
            d.set_item("p75", s.p75)?;
        }
        LensStats::Text(s) => {
            d.set_item("kind", "str")?;
            d.set_item("count", s.count)?;
            d.set_item("missing", s.missing)?;
            d.set_item("distinct", s.distinct)?;
            match &s.most_frequent {
                Some((value, count)) => {
                    let pair = PyList::empty(py);
                    pair.append(value.clone())?;
                    pair.append(count)?;
                    d.set_item("most_frequent", pair)?;
                }
                None => d.set_item("most_frequent", py.None())?,
            }
            d.set_item("min_len", s.min_len)?;
            d.set_item("max_len", s.max_len)?;
            d.set_item("mean_len", s.mean_len)?;
        }
        LensStats::Bool(s) => {
            d.set_item("kind", "bool")?;
            d.set_item("count", s.count)?;
            d.set_item("missing", s.missing)?;
            d.set_item("true_count", s.true_count)?;
            d.set_item("false_count", s.false_count)?;
            d.set_item("true_fraction", s.true_fraction)?;
        }
        LensStats::Mixed(s) => {
            d.set_item("kind", "mixed")?;
            d.set_item("count", s.count)?;
            d.set_item("missing", s.missing)?;
            d.set_item("int_count", s.int_count)?;
            d.set_item("float_count", s.float_count)?;
            d.set_item("str_count", s.str_count)?;
            d.set_item("bool_count", s.bool_count)?;
        }
    }
    Ok(d.unbind())
}

/// Summary of one lens: schema, storage counts and dtype-dynamic value
/// stats over the resolved segments. `print(info)` renders pandas-style
/// text. `stats` is `None` for multi-axis lenses.
#[pyclass(name = "LensInfo", frozen)]
struct PyLensInfo {
    inner: libtau::LensInfo,
}

#[pymethods]
impl PyLensInfo {
    #[getter]
    fn name(&self) -> String {
        self.inner.name.clone()
    }

    /// `base`, `derived` or `materialised`.
    #[getter]
    const fn kind(&self) -> &'static str {
        self.inner.kind.as_str()
    }

    /// Declared dtype tag, or `None` for a lazy derived lens.
    #[getter]
    fn dtype(&self) -> Option<&'static str> {
        self.inner.dtype.map(Type::as_str)
    }

    #[getter]
    fn axes(&self) -> Vec<String> {
        self.inner.axes.clone()
    }

    #[getter]
    const fn ttl_secs(&self) -> Option<i64> {
        self.inner.ttl_secs
    }

    #[getter]
    const fn as_of(&self) -> Option<i64> {
        self.inner.as_of
    }

    #[getter]
    const fn layers(&self) -> usize {
        self.inner.layers
    }

    #[getter]
    const fn stored_taus(&self) -> usize {
        self.inner.stored_taus
    }

    #[getter]
    const fn first_written_at(&self) -> Option<i64> {
        self.inner.first_written_at
    }

    #[getter]
    const fn last_written_at(&self) -> Option<i64> {
        self.inner.last_written_at
    }

    #[getter]
    const fn valid_from(&self) -> Option<i64> {
        self.inner.valid_from
    }

    #[getter]
    const fn valid_to(&self) -> Option<i64> {
        self.inner.valid_to
    }

    #[getter]
    const fn segments(&self) -> usize {
        self.inner.segments
    }

    #[getter]
    const fn covered(&self) -> i64 {
        self.inner.covered
    }

    #[getter]
    const fn null_segments(&self) -> usize {
        self.inner.null_segments
    }

    /// Value summary by dtype, or `None` for multi-axis lenses.
    #[getter]
    fn stats(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        match &self.inner.stats {
            Some(stats) => Ok(Some(stats_to_dict(py, stats)?)),
            None => Ok(None),
        }
    }

    fn __repr__(&self) -> String {
        self.inner.to_string()
    }

    fn __str__(&self) -> String {
        self.inner.to_string()
    }
}

/// Summary of one database: name, active flag and per-lens infos.
#[pyclass(name = "DatabaseInfo", frozen)]
struct PyDatabaseInfo {
    inner: libtau::DatabaseInfo,
}

#[pymethods]
impl PyDatabaseInfo {
    #[getter]
    fn name(&self) -> String {
        self.inner.name.clone()
    }

    #[getter]
    const fn active(&self) -> bool {
        self.inner.active
    }

    #[getter]
    fn lenses(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let list = PyList::empty(py);
        for lens in &self.inner.lenses {
            list.append(Py::new(
                py,
                PyLensInfo {
                    inner: lens.clone(),
                },
            )?)?;
        }
        Ok(list.unbind().into_any())
    }

    fn __repr__(&self) -> String {
        self.inner.to_string()
    }

    fn __str__(&self) -> String {
        self.inner.to_string()
    }
}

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

    /// Signed WAL-backed engine. Every entry carries a hybrid Ed25519 +
    /// ML-DSA-65 signature chained to the WAL genesis key. The key file
    /// defaults to `<path>.signingkey` beside the WAL; it is created with
    /// owner-only permissions on first use and loaded afterwards.
    #[cfg(feature = "signing")]
    #[staticmethod]
    #[pyo3(signature = (path, key_path = None, compact_threshold = libtau::COMPACT_THRESHOLD))]
    fn open_wal_signed(
        path: PathBuf,
        key_path: Option<PathBuf>,
        compact_threshold: usize,
    ) -> PyResult<Self> {
        let key_file =
            key_path.unwrap_or_else(|| PathBuf::from(format!("{}.signingkey", path.display())));
        let key = load_or_generate_signing_key(&key_file)?;
        let inner = Tau::open_wal_signed_threshold(path, key, compact_threshold).map_err(io_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Read-only signed WAL-backed engine. Verification uses the genesis
    /// key embedded in the WAL, so a copied file verifies anywhere. Writes
    /// fail.
    #[cfg(feature = "signing")]
    #[staticmethod]
    #[pyo3(signature = (path, compact_threshold = libtau::COMPACT_THRESHOLD))]
    fn open_wal_verifying(path: PathBuf, compact_threshold: usize) -> PyResult<Self> {
        let inner = Tau::open_wal_verifying_threshold(path, compact_threshold).map_err(io_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Load the signing key at `key_path`, generating and saving it when
    /// missing. Returns the key fingerprint (hex), the signer identity
    /// other replicas can compare out of band.
    #[cfg(feature = "signing")]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "pyo3 argument extraction takes owned values"
    )]
    #[staticmethod]
    fn generate_signing_key(key_path: PathBuf) -> PyResult<String> {
        let key = load_or_generate_signing_key(&key_path)?;
        Ok(key.fingerprint())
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

    /// Summary info for every database, sorted by name. Each entry lists
    /// its lenses with schema, storage counts and dtype-dynamic stats.
    fn info(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let dbs = self.inner.info().map_err(exec_err)?;
        let list = PyList::empty(py);
        for db in dbs {
            list.append(Py::new(py, PyDatabaseInfo { inner: db })?)?;
        }
        Ok(list.unbind().into_any())
    }

    /// Summary info for the named database, active or not.
    fn database_info(&self, name: &str) -> PyResult<PyDatabaseInfo> {
        Ok(PyDatabaseInfo {
            inner: self.inner.database_info(name).map_err(exec_err)?,
        })
    }

    /// Whether a transaction is open.
    #[getter]
    fn is_in_transaction(&self) -> bool {
        self.inner.is_in_transaction()
    }

    /// `engine[name]` is `engine.lens(name)`.
    fn __getitem__(&self, name: &str) -> PyLens {
        self.make_lens(name)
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

    /// A handle to a named lens, bound to the active database.
    fn lens(&self, name: &str) -> PyLens {
        self.make_lens(name)
    }

    /// Create a 1-D base lens.
    ///
    /// `dtype` accepts `DType`, the builtin types `int`, `float`, `str` and
    /// `bool`, their names, or a numpy dtype such as `numpy.float64`.
    fn create_lens(&self, name: &str, dtype: &Bound<'_, PyAny>) -> PyResult<PyLens> {
        let ty = coerce_dtype(dtype)?;
        self.inner.create_lens(name, ty).map_err(exec_err)?;
        Ok(self.lens(name))
    }

    /// Create a multi-axis base lens. `dtype` accepts the same forms as
    /// [`create_lens`].
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 extracts these owned containers from Python objects"
    )]
    fn create_lens_nd(
        &self,
        name: &str,
        dtype: &Bound<'_, PyAny>,
        axes: Vec<String>,
    ) -> PyResult<PyLens> {
        let ty = coerce_dtype(dtype)?;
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

impl PyTau {
    /// Build a lens handle bound to the currently active database.
    fn make_lens(&self, name: &str) -> PyLens {
        PyLens {
            engine: self.inner.clone(),
            name: name.to_string(),
            db: self.inner.active(),
        }
    }
}

#[pymodule]
fn tau(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyTau>()?;
    m.add_class::<PyLens>()?;
    m.add_class::<PyExpr>()?;
    m.add_class::<PyLayerInfo>()?;
    m.add_class::<PyLensInfo>()?;
    m.add_class::<PyDatabaseInfo>()?;
    m.add_class::<PyTransaction>()?;
    m.add_class::<PyDType>()?;
    let dtype = m.py().get_type::<PyDType>();
    for (name, inner) in [
        ("INT", Type::Int),
        ("FLOAT", Type::Float),
        ("STR", Type::Str),
        ("BOOL", Type::Bool),
    ] {
        dtype.setattr(name, Py::new(m.py(), PyDType { inner })?)?;
    }
    m.add("TauError", m.py().get_type::<TauError>())?;
    Ok(())
}
