// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! YAML/JSON scenario loading.
//!
//! Python reference: `cpact/utils/scenario_parser.py`.
//!
//! `open(file_path, "r")` uses the locale encoding (cp1252 on Windows) with universal
//! newlines. `yaml.safe_load(f)` reads through `TextIOWrapper`, which decodes 8192-byte
//! chunks, so a `UnicodeDecodeError` position is relative to the chunk that failed;
//! `json.load(f)` decodes the whole file at once (absolute position). When a file larger
//! than one chunk has both a YAML error and an undecodable byte in a later chunk, which
//! one Python reports depends on its read-ahead; this port reports the decode error
//! (UNVERIFIED, no corpus file is affected).

use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::py_io;
use cpact_pyshim::py_json;
use cpact_pyshim::py_os_path;
use cpact_pyshim::py_yaml::{self, YamlError};
use cpact_pyshim::value::PyValue;

/// The Python exception for a failed PyYAML load (`type(e)` with its module):
/// [`py_yaml::pyyaml_exception`].
#[must_use]
pub fn yaml_error_exception(e: &YamlError) -> PyException {
    py_yaml::pyyaml_exception(e)
}

/// `load_yaml_file(file_path)`: a YAML or JSON test scenario file as a Python value.
///
/// # Errors
/// `FileNotFoundError("File not found: ...")`, `OSError` from `open()`,
/// `UnicodeDecodeError`, `ValueError("Invalid YAML format in ...")` (context: the
/// `YAMLError`), `ValueError("Invalid JSON format in ...")` (context: the
/// `JSONDecodeError`), `ValueError("Unsupported file type: ...")`, and exceptions the
/// loaders raise outside their error hierarchy.
pub fn load_yaml_file(file_path: &str) -> Result<PyValue, PyException> {
    if !py_os_path::isfile(file_path) {
        return Err(PyException::builtin("FileNotFoundError", format!("File not found: {file_path}")));
    }
    let ext = cpact_pyshim::py_str::lower(&py_os_path::splitext(file_path).1);
    // with open(file_path, "r") as f:
    let mut file = py_io::open_read(file_path).map_err(|e| e.to_py_exception())?;
    let encoding = py_io::locale_encoding();
    if ext == ".yaml" || ext == ".yml" {
        // yaml.safe_load(f) reads through TextIOWrapper chunks; a decode error in a later
        // chunk is raised from `Reader.peek`'s `except IndexError:` handler.
        let bytes = py_io::read_all(&mut file).map_err(|e| e.to_py_exception())?;
        let text = py_io::decode_for_reader(&bytes, encoding)?;
        match py_yaml::safe_load(&text, file_path) {
            Ok(v) => Ok(v),
            Err(e) if e.is_yaml_error() => Err(PyException::builtin(
                "ValueError",
                format!("Invalid YAML format in {file_path}: {}", e.message()),
            )
            .with_context(yaml_error_exception(&e))),
            Err(e) => Err(yaml_error_exception(&e)),
        }
    } else if ext == ".json" {
        let bytes = py_io::read_all(&mut file).map_err(|e| e.to_py_exception())?;
        let text = py_io::decode(&bytes, encoding).map_err(|e| e.to_py_exception())?;
        let text = py_io::universal_newlines(&text);
        match py_json::loads(&text) {
            Ok(v) => Ok(v),
            Err(py_json::DecodeError::Json(e)) => Err(PyException::builtin(
                "ValueError",
                format!("Invalid JSON format in {file_path}: {e}"),
            )
            .with_context(py_json::DecodeError::Json(e).to_py_exception())),
            Err(e) => Err(e.to_py_exception()),
        }
    } else {
        Err(PyException::builtin("ValueError", format!("Unsupported file type: {ext}")))
    }
}

/// `convert_yaml_to_json(yaml_path, output_dir=None)`: writes `<name>.json` (indent 2)
/// next to the YAML file or into `output_dir`; returns its path.
///
/// `json.dump` writes chunk by chunk ([`py_json::dump_indent_partial`]), so a value it
/// cannot serialise leaves the chunks before it in the file, as in Python.
///
/// # Errors
/// [`load_yaml_file`]'s errors, `OSError` from `open()`, `TypeError`/`ValueError` from
/// `json.dump`.
pub fn convert_yaml_to_json(yaml_path: &str, output_dir: Option<&str>) -> Result<String, PyException> {
    let data = load_yaml_file(yaml_path)?;
    let base_name = py_os_path::splitext(&py_os_path::basename(yaml_path)).0;
    let output_dir = match output_dir.filter(|d| !d.is_empty()) {
        Some(d) => d.to_owned(),
        None => py_os_path::dirname(yaml_path),
    };
    let output_file = py_os_path::join(&output_dir, &[format!("{base_name}.json").as_str()]);
    // with open(output_file, "w") as f: json.dump(data, f, indent=2)
    // (the chunks written before an exception are flushed when the file closes)
    let (text, err) = py_json::dump_indent_partial(&data, 2);
    py_io::write_text(&output_file, &text, None, false).map_err(|e| e.to_py_exception())?;
    if let Some(e) = err {
        return Err(e.to_py_exception());
    }
    Ok(output_file)
}
