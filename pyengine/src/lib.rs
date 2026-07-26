use pyo3::prelude::*;

/// Proves the Python <-> Rust wiring works end to end.
#[pyfunction]
fn ping() -> String {
    "pyengine ok".to_string()
}

// TODO: once engine has real types/logic, expose a Game class here
// (reset/step/legal_moves) as the actual Python SDK.

#[pymodule]
fn pyengine(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(ping, m)?)?;
    Ok(())
}
