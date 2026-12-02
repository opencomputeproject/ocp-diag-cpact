// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/validators/schema_validator.py`.

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_pathlib::path_str;
use cpact_pyshim::value::PyValue;
use cpact_utils::scenario_parser::load_yaml_file;

use crate::base_schema::SchemaValidate;
use crate::factories::schema_factory::ExecutorFactory;
use crate::models::validation_request::{ValidationRequest, ValidationSource};
use crate::models::validation_result::{SchemaValidationResult, ValidationEntry, ValidationResult};
use cpact_pyshim::py_pathlib;
use crate::utils::schema_utils::SchemaUtils;

/// `VALID_TYPES = {"config", "scenario"}`.
// Python reference: cpact/schema_checker/validators/schema_validator.py:93
pub const VALID_TYPES: [&str; 2] = ["config", "scenario"];

/// `repr(VALID_TYPES)`. Python's set order follows the per-process string hash
/// (`PYTHONHASHSEED`), so either order can appear; this is the order with hash seed 0.
const VALID_TYPES_REPR: &str = "{'config', 'scenario'}";

/// `isinstance(e, ValueError)` for the exceptions `load_yaml_file` and `SchemaUtils`
/// raise.
fn is_value_error(e: &PyException) -> bool {
    (e.module == "builtins"
        && matches!(
            e.qualname.as_str(),
            "ValueError" | "UnicodeError" | "UnicodeDecodeError" | "UnicodeEncodeError" | "UnicodeTranslateError"
        ))
        || (e.module == "json.decoder" && e.qualname == "JSONDecodeError")
}

/// `SchemaValidator`: validates requests, resolves schemas and runs the validators.
#[derive(Debug, Clone, Copy, Default)]
pub struct SchemaValidator;

impl SchemaValidator {
    /// `validate(request)`; `frame` is this method's Python frame depth.
    ///
    /// # Errors
    /// `ValueError` for an unknown schema type, and whatever validating a source raises.
    pub fn validate(&self, request: &ValidationRequest, frame: usize) -> Result<ValidationResult, PyException> {
        self.validate_request(request)?;

        let mut results: Vec<SchemaValidationResult> = Vec::new();

        for source in self.normalize(&request.source) {
            let result = self.validate_source(
                source,
                &request.schema_type,
                request.schema_file.as_deref(),
                frame.saturating_add(1),
            )?;

            results.push(result);
        }

        let passed = results.iter().filter(|r| r.passed()).count();
        Ok(ValidationResult {
            success: passed == results.len(),
            total: results.len(),
            passed,
            failed: results.len().saturating_sub(passed),
            results,
        })
    }

    /// `_normalize(source)`: a list as it is, anything else as a one-item list.
    #[must_use]
    pub fn normalize<'a>(&self, source: &'a ValidationSource) -> Vec<&'a ValidationSource> {
        match source {
            ValidationSource::List(items) => items.iter().collect(),
            other => vec![other],
        }
    }

    /// `_validate_request(request)`.
    ///
    /// # Errors
    /// `ValueError(f"schema_type must be one of {VALID_TYPES}")`.
    pub fn validate_request(&self, request: &ValidationRequest) -> Result<(), PyException> {
        if !VALID_TYPES.contains(&request.schema_type.as_str()) {
            // Python reference: cpact/schema_checker/validators/schema_validator.py:166
            return Err(PyException::builtin("ValueError", format!("schema_type must be one of {VALID_TYPES_REPR}")));
        }
        Ok(())
    }

    /// `_validate_source(source, schema_type, schema_file)`; `frame` is this method's
    /// Python frame depth.
    ///
    /// # Errors
    /// `TypeError` for a source that is not a `str`/`Path`; `FileNotFoundError` and the
    /// other non-`ValueError` exceptions of `load_yaml_file`; `FileNotFoundError` when no
    /// schema version exists; the factory's and validators' exceptions.
    pub fn validate_source(
        &self,
        source: &ValidationSource,
        schema_type: &str,
        schema_file: Option<&str>,
        frame: usize,
    ) -> Result<SchemaValidationResult, PyException> {
        let source = match source {
            ValidationSource::Str(s) => s.clone(),
            ValidationSource::Path(p) => path_str(p),
            other => {
                return Err(PyException::builtin("TypeError", format!("Unsupported source type: {}", other.class_repr())));
            }
        };

        let data = match load_yaml_file(&source) {
            Ok(d) => d,
            Err(exc) if is_value_error(&exc) => return Ok(Self::failed_result(&source, schema_type, "", &exc.message)),
            Err(exc) => return Err(exc),
        };

        if !matches!(data, PyValue::Dict(_)) {
            return Ok(Self::failed_result(
                &source,
                schema_type,
                "",
                &format!("Expected a mapping at the top level, got {}", data.type_name()),
            ));
        }

        // Scenarios declare their version under test_scenario; configs at the top level.
        let schema_version = if schema_type == "scenario" {
            match data.get("test_scenario") {
                Some(scenario @ PyValue::Dict(_)) => scenario.get("schema_version").cloned().unwrap_or(PyValue::None),
                // CATCH-ALL: a missing or non-dict test_scenario has no version.
                _ => PyValue::None,
            }
        } else {
            data.get("schema_version").cloned().unwrap_or(PyValue::None)
        };

        let schema_dir = match SchemaUtils::get_schema_dir(&schema_version) {
            Ok(d) => d,
            Err(exc) if is_value_error(&exc) => {
                // str(schema_version or "")
                let version = if schema_version.is_truthy() { py_fmt::str(&schema_version) } else { String::new() };
                return Ok(Self::failed_result(&source, schema_type, &version, &exc.message));
            }
            Err(exc) => return Err(exc),
        };

        let schema_path = match schema_file.filter(|f| !f.is_empty()) {
            Some(f) => f.to_owned(),
            None => SchemaUtils::get_schema_file(&schema_dir, schema_type),
        };

        let executor_cls = ExecutorFactory::get_executor(schema_type)?;

        let executor = executor_cls.instantiate(&schema_path, &schema_dir)?;

        executor.validate_schema(&source, frame.saturating_add(1))
    }

    /// `_failed_result(source, schema_type, schema_version, message)`: the result for a
    /// source that could not be validated (`source` is `str(source)`).
    #[must_use]
    pub fn failed_result(source: &str, schema_type: &str, schema_version: &str, message: &str) -> SchemaValidationResult {
        let is_scenario = schema_type == "scenario";
        let s = |x: &str| PyValue::Str(x.to_owned());
        SchemaValidationResult {
            recipe_name: if is_scenario { s(source) } else { s("") },
            config_name: if is_scenario { s("") } else { s(source) },
            map_file: s(""),
            schema_version: s(schema_version),
            recipe_schema_valid: if is_scenario { Some(false) } else { None },
            map_schema_valid: if is_scenario { Some(false) } else { None },
            config_schema_valid: if is_scenario { None } else { Some(false) },
            entries: vec![ValidationEntry::new(
                if is_scenario { "Scenario Schema" } else { "Config Schema" },
                py_pathlib::name(source),
                "FAIL",
                message,
            )],
        }
    }
}
