use std::fs;
use std::path::PathBuf;

use pyo3::create_exception;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyList, PyNone, PyString};
use serde_json::Value;
use sisyphus_schema_core::Config;

create_exception!(
    sisyphus_schema,
    ConfigError,
    PyValueError,
    "Raised when a canonical sisyphus TOML configuration fails parsing or validation."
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

/// Parse, validate, and resolve a canonical sisyphus TOML configuration string.
#[pyfunction]
fn loads_config<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyDict>> {
    let config =
        Config::from_toml_str(text).map_err(|err| ConfigError::new_err(err.to_string()))?;
    config_to_py_dict(py, &config)
}

/// Read, parse, validate, and resolve a canonical sisyphus TOML configuration file.
#[pyfunction]
fn load_config(py: Python<'_>, path: PathBuf) -> PyResult<Bound<'_, PyDict>> {
    let bytes = fs::read(&path)?;
    let text = String::from_utf8(bytes).map_err(|err| {
        ConfigError::new_err(format!(
            "config file {} is not valid UTF-8: {err}",
            path.display()
        ))
    })?;
    let config = Config::from_toml_str(&text)
        .map_err(|err| ConfigError::new_err(format!("{}: {err}", path.display())))?;
    config_to_py_dict(py, &config)
}

/// Python bindings for the canonical sisyphus TOML configuration schema loader.
#[pymodule]
fn sisyphus_schema(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("ConfigError", m.py().get_type::<ConfigError>())?;
    m.add_function(wrap_pyfunction!(load_config, m)?)?;
    m.add_function(wrap_pyfunction!(loads_config, m)?)?;
    m.add("__all__", ["ConfigError", "load_config", "loads_config"])?;
    Ok(())
}
