//! pytau: Python bindings to embed tau cleanly and run within another project.
//!
//! `Kernel` wraps `libtau::Kernel`. Statements are SQL strings parsed with
//! `libtau::parse`. Results are `libtau::Output`. Errors are `PytauError`.

use std::path::PathBuf;

use libtau::{COMPACT_THRESHOLD, DEFAULT_ZSTD_LEVEL, ExecError, Kernel, LayerInfo, Output, Value};
use pyo3::exceptions::{PyIOError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

pyo3::create_exception!(pytau, PytauError, pyo3::exceptions::PyException);

/// In-memory or disk-backed Tau kernel. Statements run synchronously.
#[pyclass(name = "Kernel")]
struct PyKernel {
    inner: Kernel,
}

#[pymethods]
impl PyKernel {
    /// In-memory kernel.
    #[new]
    fn new() -> Self {
        Self {
            inner: Kernel::new(),
        }
    }

    /// Write-ahead-log backed kernel. `key` is an optional 32-byte secret.
    #[staticmethod]
    #[pyo3(signature = (path, key = None))]
    fn with_wal(path: PathBuf, key: Option<Vec<u8>>) -> PyResult<Self> {
        let key = key_32(key)?;
        let inner = Kernel::with_wal(path, key).map_err(io_err)?;
        Ok(Self { inner })
    }

    /// Disk-backed kernel. Databases persist under `dir`.
    #[staticmethod]
    #[pyo3(signature = (dir, compact_threshold = COMPACT_THRESHOLD, compression_level = DEFAULT_ZSTD_LEVEL, wal_fsync_each = true))]
    fn with_disk_backend(
        dir: PathBuf,
        compact_threshold: usize,
        compression_level: i32,
        wal_fsync_each: bool,
    ) -> PyResult<Self> {
        let inner = Kernel::with_disk_backend(
            dir,
            compact_threshold,
            compression_level,
            None,
            wal_fsync_each,
            None,
        )
        .map_err(io_err)?;
        Ok(Self { inner })
    }

    /// Parse and execute one statement. Returns the `Output`.
    fn exec(&self, py: Python<'_>, sql: &str) -> PyResult<Py<PyAny>> {
        let stmt = parse_one(sql)?;
        let out = self.inner.exec(&stmt).map_err(exec_err)?;
        output_to_py(py, &out)
    }

    /// Read-only execution. Mutating statements raise `PytauError`.
    fn exec_read(&self, py: Python<'_>, sql: &str) -> PyResult<Py<PyAny>> {
        let stmt = parse_one(sql)?;
        let out = self.inner.exec_read(&stmt).map_err(exec_err)?;
        output_to_py(py, &out)
    }

    /// Execute on behalf of `caller`, applying permission checks.
    fn exec_as(&self, py: Python<'_>, sql: &str, caller: &str) -> PyResult<Py<PyAny>> {
        let stmt = parse_one(sql)?;
        let out = self.inner.exec_as(&stmt, caller).map_err(exec_err)?;
        output_to_py(py, &out)
    }

    /// Read-only execution on behalf of `caller`.
    fn exec_read_as(&self, py: Python<'_>, sql: &str, caller: &str) -> PyResult<Py<PyAny>> {
        let stmt = parse_one(sql)?;
        let out = self.inner.exec_read_as(&stmt, caller).map_err(exec_err)?;
        output_to_py(py, &out)
    }
}

fn parse_one(sql: &str) -> PyResult<libtau::Stmt> {
    match libtau::parse(sql) {
        Ok((_, stmt)) => Ok(stmt),
        Err(e) => Err(PyValueError::new_err(libtau::format_parse_error(sql, e))),
    }
}

fn exec_err(e: ExecError) -> PyErr {
    PytauError::new_err(exec_message(&e))
}

fn exec_message(e: &ExecError) -> String {
    match e {
        ExecError::NoActiveDatabase => "no active database".to_string(),
        ExecError::UnknownDatabase(name) => format!("unknown database: {name}"),
        ExecError::DuplicateDatabase(name) => format!("duplicate database: {name}"),
        ExecError::UnknownLens(name) => format!("unknown lens: {name}"),
        ExecError::DuplicateLens(name) => format!("duplicate lens: {name}"),
        ExecError::TypeMismatch {
            lens,
            expected,
            got,
        } => {
            format!("type mismatch on lens {lens}: expected {expected:?}, got {got}")
        }
        ExecError::InvalidExpr(msg) => format!("invalid expression: {msg}"),
        ExecError::InvalidRange => "invalid range".to_string(),
        ExecError::Io(msg) => format!("io error: {msg}"),
        ExecError::CycleDetected(msg) => format!("cycle detected: {msg}"),
        ExecError::PermissionDenied(msg) => format!("permission denied: {msg}"),
        ExecError::DuplicateUser(name) => format!("duplicate user: {name}"),
        ExecError::UnknownUser(name) => format!("unknown user: {name}"),
        ExecError::TransactionAlreadyActive => "transaction already active".to_string(),
        ExecError::NoActiveTransaction => "no active transaction".to_string(),
        ExecError::MaterialisedLens(name) => format!("materialised lens: {name}"),
    }
}

fn io_err(e: std::io::Error) -> PyErr {
    PyIOError::new_err(e.to_string())
}

fn key_32(key: Option<Vec<u8>>) -> PyResult<Option<[u8; 32]>> {
    match key {
        None => Ok(None),
        Some(bytes) => {
            let arr: [u8; 32] = bytes
                .try_into()
                .map_err(|_| PyValueError::new_err("key must be exactly 32 bytes"))?;
            Ok(Some(arr))
        }
    }
}

fn value_to_py(py: Python<'_>, v: &Value) -> Py<PyAny> {
    match v {
        Value::Int(i) => PyInt::new(py, *i).unbind().into_any(),
        Value::Float(f) => PyFloat::new(py, *f).unbind().into_any(),
        Value::Bool(b) => Py::from((*b).into_pyobject(py).unwrap()).into_any(),
        Value::Str(s) => PyString::new(py, s).unbind().into_any(),
        Value::Null => py.None(),
    }
}

fn output_to_py(py: Python<'_>, out: &Output) -> PyResult<Py<PyAny>> {
    let obj = match out {
        Output::Empty => py.None(),
        Output::Value(None) => py.None(),
        Output::Value(Some(v)) => value_to_py(py, v),
        Output::Range(segments) => {
            let list = PyList::empty(py);
            for (start, end, value) in segments {
                let start_obj = PyInt::new(py, *start).unbind().into_any();
                let end_obj = PyInt::new(py, *end).unbind().into_any();
                let value_obj = value_to_py(py, value);
                list.append(PyTuple::new(py, [start_obj, end_obj, value_obj])?)?;
            }
            list.unbind().into_any()
        }
        Output::Names(names) => {
            let list = PyList::empty(py);
            for name in names {
                list.append(name.as_str())?;
            }
            list.unbind().into_any()
        }
        Output::Grants(grants) => {
            let list = PyList::empty(py);
            for (user, grant_list) in grants {
                let inner = PyList::empty(py);
                for (db, perm) in grant_list {
                    let perm_str = perm.to_string();
                    inner.append(PyTuple::new(py, [db.as_str(), perm_str.as_str()])?)?;
                }
                let user_obj: Py<PyAny> = PyString::new(py, user).unbind().into_any();
                let inner_obj: Py<PyAny> = inner.unbind().into_any();
                list.append(PyTuple::new(py, [user_obj, inner_obj])?)?;
            }
            list.unbind().into_any()
        }
        Output::LayerHistory(layers) => {
            let list = PyList::empty(py);
            for layer in layers {
                list.append(layer_to_py(py, layer)?)?;
            }
            list.unbind().into_any()
        }
        Output::Status(pairs) => {
            let list = PyList::empty(py);
            for (key, value) in pairs {
                list.append(PyTuple::new(py, [key.as_str(), value.as_str()])?)?;
            }
            list.unbind().into_any()
        }
    };
    Ok(obj)
}

fn layer_to_py(py: Python<'_>, layer: &LayerInfo) -> PyResult<Py<PyAny>> {
    let dict = PyDict::new(py);
    dict.set_item("id", layer.id)?;
    dict.set_item("written_at", layer.written_at)?;
    dict.set_item("min_start", layer.min_start)?;
    dict.set_item("max_end", layer.max_end)?;
    dict.set_item("tau_count", layer.tau_count)?;
    Ok(dict.unbind().into_any())
}

/// Native Python module exposed by `pytau`.
#[pymodule]
fn pytau(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyKernel>()?;
    m.add("PytauError", m.py().get_type::<PytauError>())?;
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
    fn key_32_validates_length() {
        assert!(key_32(None).unwrap().is_none());
        assert!(key_32(Some(vec![0u8; 32])).unwrap().is_some());
        assert!(key_32(Some(vec![0u8; 31])).is_err());
        assert!(key_32(Some(vec![0u8; 33])).is_err());
    }

    #[test]
    fn parse_one_rejects_garbage() {
        assert!(parse_one("this is not sql").is_err());
        assert!(parse_one("CREATE DATABASE x").is_ok());
    }
}
