// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/base_schema.py`.
//!
//! `BaseSchema` is an abstract class: [`BaseSchema`] holds its state and concrete methods,
//! [`SchemaValidate`] is its abstract `validate_schema`.

use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::{py_io, py_json};
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_yaml;
use cpact_pyshim::value::PyValue;
use cpact_utils::logger_utils::TestLogger;

use crate::models::validation_result::SchemaValidationResult;

/// `"Unsupported schema file format."`
// Python reference: cpact/schema_checker/base_schema.py:82, :96
const UNSUPPORTED_FORMAT: &str = "Unsupported schema file format.";

/// The schema kind `check_schema_type` derives from a file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaType {
    /// `"yaml"` (`.yaml`, `.yml`)
    Yaml,
    /// `"json"` (`.json`)
    Json,
    /// `""` (anything else)
    Unsupported,
}

impl SchemaType {
    /// The string Python returns.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yaml => "yaml",
            Self::Json => "json",
            Self::Unsupported => "",
        }
    }
}

/// `self.logger.error(...)` where `self.logger` may not be set yet: during `__init__`,
/// `load_schema` runs before the logger attribute exists, so Python raises
/// `AttributeError: '<Class>' object has no attribute 'logger'`.
fn log_error(logger: Option<&Logger>, class_name: &str, msg: &str) -> Result<(), PyException> {
    match logger {
        Some(l) => {
            l.error(msg);
            Ok(())
        }
        None => Err(PyException::builtin("AttributeError", format!("'{class_name}' object has no attribute 'logger'"))),
    }
}

fn check_schema_type_impl(schema_file: &str, logger: Option<&Logger>, class_name: &str) -> Result<SchemaType, PyException> {
    if schema_file.ends_with(".yaml") || schema_file.ends_with(".yml") {
        Ok(SchemaType::Yaml)
    } else if schema_file.ends_with(".json") {
        Ok(SchemaType::Json)
    } else {
        log_error(logger, class_name, UNSUPPORTED_FORMAT)?;
        Ok(SchemaType::Unsupported)
    }
}

fn load_schema_impl(schema_file: &str, logger: Option<&Logger>, class_name: &str) -> Result<PyValue, PyException> {
    match check_schema_type_impl(schema_file, logger, class_name)? {
        SchemaType::Yaml => {
            // with open(schema_file, "r") as file: return yaml.safe_load(file)
            let text = py_io::read_text_for_reader(schema_file, py_io::locale_encoding())?;
            py_yaml::safe_load(&text, schema_file).map_err(|e| py_yaml::pyyaml_exception(&e))
        }
        SchemaType::Json => {
            // with open(schema_file, "r") as file: return json.load(file)
            let text = py_io::read_text_whole(schema_file, py_io::locale_encoding())?;
            py_json::loads(&text).map_err(|e| e.to_py_exception())
        }
        SchemaType::Unsupported => {
            log_error(logger, class_name, UNSUPPORTED_FORMAT)?;
            Ok(PyValue::Str(schema_file.to_owned()))
        }
    }
}

/// `BaseSchema`'s state and concrete methods.
#[derive(Debug, Clone)]
pub struct BaseSchema {
    /// `self.schema`: the loaded schema (or the path itself for an unsupported format).
    pub schema: PyValue,
    /// `self.schema_dir`
    pub schema_dir: String,
    /// `self.logger` (`TestLogger().get_logger()`)
    pub logger: Logger,
    /// `type(self).__name__` (appears in `AttributeError` messages).
    class_name: &'static str,
}

impl BaseSchema {
    /// `BaseSchema.__init__(schema, schema_dir)` for the subclass `class_name`:
    /// `self.schema = self.load_schema(schema)` (before `self.logger` is set), then
    /// `self.schema_dir`, then `self.logger = TestLogger().get_logger()`.
    ///
    /// # Errors
    /// What loading the schema raises (`OSError`, `UnicodeDecodeError`,
    /// `JSONDecodeError`, YAML errors, `AttributeError` for an unsupported file format)
    /// and what `TestLogger()` raises on first use.
    pub fn new(class_name: &'static str, schema: &str, schema_dir: &str) -> Result<Self, PyException> {
        let schema = load_schema_impl(schema, None, class_name)?;
        let logger = TestLogger::instance()?.get_logger();
        Ok(Self { schema, schema_dir: schema_dir.to_owned(), logger, class_name })
    }

    /// `load_file(file_name)`: `json.load(open(file_name, "r"))`.
    ///
    /// # Errors
    /// `OSError`, `UnicodeDecodeError`, `JSONDecodeError`, `RecursionError`.
    pub fn load_file(&self, file_name: &str) -> Result<PyValue, PyException> {
        let text = py_io::read_text_whole(file_name, py_io::locale_encoding())?;
        py_json::loads(&text).map_err(|e| e.to_py_exception())
    }

    /// `load_schema(schema_file)`: a `.yaml`/`.yml` file through `yaml.safe_load`, a
    /// `.json` file through `json.load`; any other name is logged as unsupported (twice:
    /// `check_schema_type` and `load_schema` both log) and returned as it is.
    ///
    /// # Errors
    /// `OSError`, `UnicodeDecodeError`, `JSONDecodeError`, YAML errors.
    pub fn load_schema(&self, schema_file: &str) -> Result<PyValue, PyException> {
        load_schema_impl(schema_file, Some(&self.logger), self.class_name)
    }

    /// `check_schema_type(schema_file)`: `"yaml"`, `"json"` or `""` (logged).
    #[must_use]
    pub fn check_schema_type(&self, schema_file: &str) -> SchemaType {
        // With a logger, logging cannot fail.
        check_schema_type_impl(schema_file, Some(&self.logger), self.class_name).unwrap_or(SchemaType::Unsupported)
    }
}

/// `BaseSchema.validate_schema` (abstract).
pub trait SchemaValidate {
    /// `validate_schema(data_file)`; `frame` is the Python frame depth of this method's
    /// own frame (`len(inspect.stack(0))` inside it), which sets where `RecursionError`
    /// would occur.
    ///
    /// # Errors
    /// The base method raises `NotImplementedError`; implementations raise what Python's
    /// do.
    fn validate_schema(&self, data_file: &str, frame: usize) -> Result<SchemaValidationResult, PyException> {
        let _ = (data_file, frame);
        // Python reference: cpact/schema_checker/base_schema.py:104
        Err(PyException::builtin("NotImplementedError", "Subclasses must implement this method."))
    }
}
