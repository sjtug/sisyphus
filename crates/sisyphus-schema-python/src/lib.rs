use std::path::PathBuf;

use pyo3::create_exception;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyList, PyNone, PyString};
use serde_json::Value;
use sisyphus_schema_core::{CliOverrides, Config};

create_exception!(
    sisyphus_schema,
    ConfigError,
    PyValueError,
    "Raised when a canonical sisyphus KDL configuration fails parsing or validation."
);

fn json_to_py<'py>(py: Python<'py>, value: &Value) -> PyResult<Bound<'py, PyAny>> {
    match value {
        Value::Null => Ok(PyNone::get(py).to_owned().into_any()),
        Value::Bool(b) => Ok(PyBool::new(py, *b).to_owned().into_any()),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.into_pyobject(py)?.into_any())
            } else if let Some(u) = n.as_u64() {
                Ok(u.into_pyobject(py)?.into_any())
            } else if let Some(f) = n.as_f64() {
                Ok(f.into_pyobject(py)?.into_any())
            } else {
                Err(ConfigError::new_err(format!(
                    "unsupported numeric value in resolved config: {n}"
                )))
            }
        }
        Value::String(s) => Ok(PyString::new(py, s).into_any()),
        Value::Array(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(json_to_py(py, item)?)?;
            }
            Ok(list.into_any())
        }
        Value::Object(map) => {
            let dict = PyDict::new(py);
            for (k, v) in map {
                dict.set_item(k, json_to_py(py, v)?)?;
            }
            Ok(dict.into_any())
        }
    }
}

fn config_to_py_dict<'py>(py: Python<'py>, config: &Config) -> PyResult<Bound<'py, PyDict>> {
    let value = serde_json::to_value(config).map_err(|err| {
        ConfigError::new_err(format!("failed to serialize resolved config: {err}"))
    })?;
    let obj = json_to_py(py, &value)?;
    obj.cast_into::<PyDict>()
        .map_err(|_| ConfigError::new_err("resolved config did not serialize to a mapping"))
}

fn map_config_err(err: sisyphus_schema_core::ConfigError) -> PyErr {
    match err {
        sisyphus_schema_core::ConfigError::Io { source, .. } => source.into(),
        other => ConfigError::new_err(other.to_string()),
    }
}

/// Parse, validate, and resolve a canonical sisyphus KDL configuration string.
#[pyfunction]
fn loads_config<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyDict>> {
    let config = Config::from_kdl_str(text).map_err(map_config_err)?;
    config_to_py_dict(py, &config)
}

/// Read, parse, validate, and resolve a single canonical sisyphus KDL configuration file.
#[pyfunction]
fn load_config(py: Python<'_>, path: PathBuf) -> PyResult<Bound<'_, PyDict>> {
    let config = Config::load_file(&path, &CliOverrides::default()).map_err(map_config_err)?;
    config_to_py_dict(py, &config)
}

/// Read, parse, layer, validate, and resolve an ordered sequence of sisyphus KDL files.
#[pyfunction]
fn load_configs(py: Python<'_>, paths: Vec<PathBuf>) -> PyResult<Bound<'_, PyDict>> {
    let config = Config::load_files(&paths, &CliOverrides::default()).map_err(map_config_err)?;
    config_to_py_dict(py, &config)
}

/// Python bindings for the canonical sisyphus KDL configuration schema loader.
#[pymodule]
fn sisyphus_schema(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("ConfigError", m.py().get_type::<ConfigError>())?;
    m.add_function(wrap_pyfunction!(load_config, m)?)?;
    m.add_function(wrap_pyfunction!(load_configs, m)?)?;
    m.add_function(wrap_pyfunction!(loads_config, m)?)?;
    m.add(
        "__all__",
        ["ConfigError", "load_config", "load_configs", "loads_config"],
    )?;
    Ok(())
}
