//! pytau: Python bindings to embed tau cleanly and run within another project.

use pyo3::prelude::*;

/// Native Python module exposed by `pytau`.
#[pymodule]
fn pytau(_m: &Bound<'_, PyModule>) -> PyResult<()> {
    Ok(())
}
