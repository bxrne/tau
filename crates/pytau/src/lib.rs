//! pytau: Python bindings to embed tau cleanly and run within another project.
//!
//! `Kernel` wraps `libtau::Tau`. Operations are called directly as Rust methods
//! (no SQL text parser). Results are Python-native types. Errors are `PytauError`.

use std::path::PathBuf;
use std::sync::Arc;

use libtau::{Type, ExecError, Tau, Value};
use pyo3::exceptions::{PyIOError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

pyo3::create_exception!(tau, TauError, pyo3::exceptions::PyException);

/// In-memory or disk-backed Tau kernel. Operations run synchronously.
#[pyclass(name = "Tau")]
struct PyTau {
    inner: Tau,
}

#[pymethods]
impl PyTau {
    /// In-memory kernel with a "default" database.
    #[new]
    fn new() -> Self {
        Self {
            inner: Tau::in_memory(),
        }
    }

    /// Write-ahead-log backed kernel. Creates/replays a "default" database.
    #[staticmethod]
    #[pyo3(signature = (path))]
    fn with_wal(path: PathBuf) -> PyResult<Self> {
        let inner = Tau::open_wal(&path).map_err(io_err)?;
        Ok(Self { inner })
    }

    /// Disk-backed kernel. Databases persist under `dir`.
    #[staticmethod]
    #[pyo3(signature = (dir))]
    fn with_disk_backend(dir: PathBuf) -> PyResult<Self> {
        let inner = Tau::open_disk(&dir).map_err(io_err)?;
        Ok(Self { inner })
    }

    // Database lifecycle

    fn create_database(&self, name: &str) -> PyResult<()> {
        self.inner.create_database(name).map_err(exec_err)?;
        Ok(())
    }

    fn drop_database(&self, name: &str) -> PyResult<()> {
        self.inner.drop_database(name).map_err(exec_err)?;
        Ok(())
    }

    fn use_database(&self, name: &str) -> PyResult<()> {
        self.inner.use_database(name).map_err(exec_err)?;
        Ok(())
    }

    fn databases(&self, py: Python<'_>) -> PyResult<Vec<Py<PyString>>> {
        let names = self.inner.databases();
        Ok(names
            .into_iter()
            .map(|n| PyString::new(py, n.as_str()).unbind())
            .collect())
    }

    fn active(&self, py: Python<'_>) -> PyResult<Option<Py<PyString>>> {
        let name = self.inner.active();
        Ok(name.map(|n| PyString::new(py, n.as_str()).unbind()))
    }

    // Lens lifecycle

    fn create_lens(&self, name: &str, ty: &str) -> PyResult<()> {
        let ty = Type::parse(ty).ok_or_else(|| {
            PyValueError::new_err(format!(
                "unknown type: {ty}. Must be one of: int, float, str, bool"
            ))
        })?;
        self.inner.create_lens(name, ty).map_err(exec_err)?;
        Ok(())
    }

    fn create_lens_nd(&self, name: &str, ty: &str, axes: Vec<String>) -> PyResult<()> {
        let ty = Type::parse(ty).ok_or_else(|| {
            PyValueError::new_err(format!(
                "unknown type: {ty}. Must be one of: int, float, str, bool"
            ))
        })?;
        let axes_ref: Vec<&str> = axes.iter().map(|s| s.as_str()).collect();
        self.inner
            .create_lens_nd(name, ty, &axes_ref)
            .map_err(exec_err)?;
        Ok(())
    }

    fn drop_lens(&self, name: &str) -> PyResult<()> {
        self.inner.drop_lens(name).map_err(exec_err)?;
        Ok(())
    }

    fn lenses(&self, py: Python<'_>) -> PyResult<Vec<Py<PyString>>> {
        let names = self.inner.lenses().map_err(exec_err)?;
        Ok(names
            .into_iter()
            .map(|n| PyString::new(py, n.as_str()).unbind())
            .collect())
    }

    // Write operations

    fn append(&self, py: Python<'_>, lens: &str, start: i64, end: i64, value: Py<PyAny>) -> PyResult<()> {
        let value = py_to_value(py, value)?;
        self.inner.append(lens, start, end, value).map_err(exec_err)?;
        Ok(())
    }

    fn append_batch(&self, py: Python<'_>, lens: &str, taus: Vec<(i64, i64, Py<PyAny>)>) -> PyResult<()> {
        let mut converted: Vec<(i64, i64, Value)> = Vec::with_capacity(taus.len());
        for (s, e, v) in taus {
            converted.push((s, e, py_to_value(py, v)?));
        }
        self.inner.append_batch(lens, converted).map_err(exec_err)?;
        Ok(())
    }

    fn copy_csv(&self, lens: &str, path: PathBuf) -> PyResult<()> {
        self.inner.copy_csv(lens, &path).map_err(exec_err)?;
        Ok(())
    }

    // Read operations

    fn at(&self, py: Python<'_>, lens: &str, t: i64) -> PyResult<Py<PyAny>> {
        let out = self.inner.at(lens, t).map_err(exec_err)?;
        value_to_py(py, out.as_ref())
    }

    fn at_as_of(&self, py: Python<'_>, lens: &str, t: i64, as_of: i64) -> PyResult<Py<PyAny>> {
        let out = self.inner.at_as_of(lens, t, as_of).map_err(exec_err)?;
        value_to_py(py, out.as_ref())
    }

    fn at_layer(&self, py: Python<'_>, lens: &str, t: i64, layer_id: u64) -> PyResult<Py<PyAny>> {
        let out = self.inner.at_layer(lens, t, layer_id).map_err(exec_err)?;
        value_to_py(py, out.as_ref())
    }

    fn range(&self, py: Python<'_>, lens: &str, start: i64, end: i64) -> PyResult<Py<PyAny>> {
        let segments = self.inner.range(lens, start, end).collect().map_err(exec_err)?;
        let list = PyList::empty(py);
        for (s, e, v) in &segments {
            let s_obj = PyInt::new(py, *s).unbind().into_any();
            let e_obj = PyInt::new(py, *e).unbind().into_any();
            let v_obj = value_to_py(py, Some(v))?;
            list.append(PyTuple::new(py, [s_obj, e_obj, v_obj])?)?;
        }
        Ok(list.unbind().into_any())
    }

    fn reduce(&self, py: Python<'_>, lens: &str, start: i64, end: i64, func: &str) -> PyResult<Py<PyAny>> {
        let agg = parse_agg(func)?;
        let out = self.inner.reduce(lens, start, end, agg).map_err(exec_err)?;
        value_to_py(py, out.as_ref())
    }

    fn history(&self, py: Python<'_>, lens: &str, range: Option<(i64, i64)>) -> PyResult<Py<PyAny>> {
        let range_opt = range.map(|(s, e)| (s, e));
        let layers = self.inner.history(lens, range_opt).map_err(exec_err)?;
        let list = PyList::empty(py);
        for layer in &layers {
            let dict = PyDict::new(py);
            dict.set_item("id", layer.id)?;
            dict.set_item("written_at", layer.written_at)?;
            dict.set_item("min_start", layer.min_start)?;
            dict.set_item("max_end", layer.max_end)?;
            dict.set_item("tau_count", layer.tau_count)?;
            list.append(dict)?;
        }
        Ok(list.unbind().into_any())
    }

    // Transactions

    fn begin(&self) -> PyResult<()> {
        self.inner.begin().map_err(exec_err)?;
        Ok(())
    }

    fn commit(&self) -> PyResult<()> {
        self.inner.commit().map_err(exec_err)?;
        Ok(())
    }

    fn rollback(&self) -> PyResult<()> {
        self.inner.rollback().map_err(exec_err)?;
        Ok(())
    }

    fn is_in_transaction(&self) -> PyResult<bool> {
        Ok(self.inner.is_in_transaction())
    }

    // WAL tuning

    fn set_wal_fsync_each(&self, on: bool) {
        self.inner.set_wal_fsync_each(on)
    }

    fn set_wal_max_bytes(&self, bytes: u64) {
        self.inner.set_wal_max_bytes(bytes)
    }

    fn flush_wal(&self) -> PyResult<()> {
        self.inner.flush_wal().map_err(io_err)?;
        Ok(())
    }
}

fn py_to_value(py: Python<'_>, obj: Py<PyAny>) -> PyResult<Value> {
    let obj = obj.bind(py);
    if obj.is_none() {
        return Ok(Value::Null);
    }
    if let Ok(i) = obj.extract::<i64>() {
        return Ok(Value::Int(i));
    }
    if let Ok(f) = obj.extract::<f64>() {
        return Ok(Value::Float(f));
    }
    if let Ok(b) = obj.extract::<bool>() {
        return Ok(Value::Bool(b));
    }
    if let Ok(s) = obj.extract::<String>() {
        return Ok(Value::Str(Arc::from(s.as_str())));
    }
    Err(PyValueError::new_err(format!(
        "cannot convert Python value to tau Value: {obj:?}"
    )))
}

fn value_to_py(py: Python<'_>, v: Option<&Value>) -> PyResult<Py<PyAny>> {
    match v {
        None | Some(Value::Null) => Ok(py.None()),
        Some(Value::Int(i)) => Ok(PyInt::new(py, *i).unbind().into_any()),
        Some(Value::Float(f)) => Ok(PyFloat::new(py, *f).unbind().into_any()),
        Some(Value::Bool(b)) => Ok(Py::from((*b).into_pyobject(py).unwrap()).into_any()),
        Some(Value::Str(s)) => Ok(PyString::new(py, s).unbind().into_any()),
    }
}

fn parse_agg(func: &str) -> PyResult<libtau::AggFunc> {
    match func {
        "min" => Ok(libtau::AggFunc::Min),
        "max" => Ok(libtau::AggFunc::Max),
        "avg" => Ok(libtau::AggFunc::Avg),
        "sum" => Ok(libtau::AggFunc::Sum),
        "count" => Ok(libtau::AggFunc::Count),
        _ => Err(PyValueError::new_err(format!(
            "unknown agg function: {func}. Must be one of: min, max, avg, sum, count"
        ))),
    }
}

fn io_err(e: std::io::Error) -> PyErr {
    PyIOError::new_err(e.to_string())
}

fn exec_err(e: ExecError) -> PyErr {
    TauError::new_err(exec_message(&e))
}

fn exec_message(e: &ExecError) -> String {
    match e {
        ExecError::NoActiveDatabase => "no active database".to_string(),
        ExecError::UnknownDatabase(name) => format!("unknown database: {name}"),
        ExecError::DuplicateDatabase(name) => format!("duplicate database: {name}"),
        ExecError::UnknownLens(name) => format!("unknown lens: {name}"),
        ExecError::DuplicateLens(name) => format!("duplicate lens: {name}"),
        ExecError::TypeMismatch { lens, expected, got } => {
            format!("type mismatch on lens {lens}: expected {expected:?}, got {got}")
        }
        ExecError::InvalidExpr(msg) => format!("invalid expression: {msg}"),
        ExecError::InvalidRange => "invalid range".to_string(),
        ExecError::Io(msg) => format!("io error: {msg}"),
        ExecError::CycleDetected(msg) => format!("cycle detected: {msg}"),
        ExecError::TransactionAlreadyActive => "transaction already active".to_string(),
        ExecError::NoActiveTransaction => "no active transaction".to_string(),
        ExecError::MaterialisedLens(name) => format!("materialised lens: {name}"),
    }
}

#[pymodule]
fn tau(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyTau>()?;
    m.add("TauError", m.py().get_type::<TauError>())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_message_formats_unknown_lens() {
        assert_eq!(
            exec_message(&ExecError::UnknownLens("temp".to_string())),
            "unknown lens: temp"
        );
    }

    #[test]
    fn parse_agg_accepts_known() {
        assert!(parse_agg("min").is_ok());
        assert!(parse_agg("max").is_ok());
        assert!(parse_agg("avg").is_ok());
        assert!(parse_agg("sum").is_ok());
        assert!(parse_agg("count").is_ok());
        assert!(parse_agg("bogus").is_err());
    }
}