// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/validators/validate_scenario_schema.py`.
//!
//! Scenario files are read three times, as in Python: `load_yaml_file` (PyYAML, locale
//! encoding) in the caller, [`ScenarioSchemaValidator::scan_duplicates`] (UTF-8, line by
//! line, universal newlines) and [`ScenarioSchemaValidator::load_yaml_with_duplicates`]
//! (ruamel round-trip, UTF-8, duplicate keys allowed: decision D7).

use std::collections::HashMap;

use cpact_pylibs::jsonschema::{Draft7Validator, sorted_by_path};
use cpact_pyshim::py_exception::{OsApi, PyException, ToPyException};
use cpact_pyshim::py_io::Encoding;
use cpact_pyshim::py_yaml::{self, RtLoad};
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_pyshim::{py_fmt, py_io, py_os_path, py_str, py_warnings};
use cpact_results::result_builder::ResultCollector;
use cpact_utils::custom_exception_handler::CustomExceptionHandler;
use cpact_utils::path_guard::{PathGuardError, resolve_allowed_path};
use cpact_utils::path_resolver::resolve_paths_in_yaml;

use crate::base_schema::{BaseSchema, SchemaValidate};
use crate::models::validation_result::{SchemaValidationResult, ValidationEntry};
use crate::utils::case_normalizer::{normalize_data, normalize_schema};
use crate::validators::{error_path, get_or, ruamel_type_name};

/// One duplicate found by `scan_duplicates`: `{"key": key, "line": line_num}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateKey {
    pub key: String,
    pub line: usize,
}

impl DuplicateKey {
    /// The Python dict `{"key": ..., "line": ...}`.
    #[must_use]
    pub fn to_py_value(&self) -> PyValue {
        let mut d = PyDict::new();
        d.insert(PyKey::str("key"), PyValue::Str(self.key.clone()));
        d.insert(PyKey::str("line"), PyValue::Int(i64::try_from(self.line).unwrap_or(i64::MAX)));
        PyValue::Dict(d)
    }
}

/// `ScenarioSchemaValidator(BaseSchema)`: validates a scenario recipe and its map file.
#[derive(Debug, Clone)]
pub struct ScenarioSchemaValidator {
    /// The `BaseSchema` part (`schema`, `schema_dir`, `logger`).
    pub base: BaseSchema,
    /// `self.report` (initialised, never used).
    pub report: Vec<PyValue>,
}

/// `str` `.get` default.
fn empty() -> PyValue {
    PyValue::Str(String::new())
}

/// `ResultCollector.get_instance()` (the result is unused; the call creates the
/// singleton on first use).
fn touch_result_collector() -> Result<(), PyException> {
    ResultCollector::get_instance().map(drop)
}

impl ScenarioSchemaValidator {
    /// `type(self).__name__`.
    pub const CLASS_NAME: &'static str = "ScenarioSchemaValidator";

    /// `ScenarioSchemaValidator(schema, schema_dir)`.
    ///
    /// # Errors
    /// See [`BaseSchema::new`].
    pub fn new(schema: &str, schema_dir: &str) -> Result<Self, PyException> {
        Ok(Self { base: BaseSchema::new(Self::CLASS_NAME, schema, schema_dir)?, report: Vec::new() })
    }

    /// `scan_duplicates(yaml_file)`: keys repeated within one mapping level, found by
    /// indentation (a heuristic over the raw lines; `self` is not used).
    ///
    /// # Errors
    /// `OSError` from `open()`; `UnicodeDecodeError` (UTF-8, reported for the 8192-byte
    /// chunk the line reader was decoding).
    pub fn scan_duplicates(yaml_file: &str) -> Result<Vec<DuplicateKey>, PyException> {
        // with open(yaml_file, "r", encoding="utf-8") as file:
        let bytes = std::fs::read(yaml_file).map_err(|e| PyException::from_io(&e, Some(yaml_file), OsApi::Crt))?;
        let text = py_io::decode_text_stream(&bytes, Encoding::Utf8).map_err(|(e, _)| e.to_py_exception())?;
        let text = py_io::universal_newlines(&text);

        let mut duplicates = Vec::new();
        let mut stack: Vec<HashMap<String, i64>> = vec![HashMap::new()];
        let mut indent_level: Vec<usize> = vec![0];

        for (index, line) in text.split_inclusive('\n').enumerate() {
            let line_num = index.saturating_add(1);
            let mut stripped_line = py_str::strip(line).to_owned();
            if stripped_line.is_empty() || stripped_line.starts_with('#') {
                continue;
            }

            let current_indent = py_str::len(line).saturating_sub(py_str::len(&stripped_line));
            while indent_level.last().is_some_and(|&top| current_indent < top) {
                stack.pop();
                indent_level.pop();
            }

            if stripped_line.starts_with('-') {
                stack.push(HashMap::new());
                indent_level.push(current_indent.saturating_add(1));
                let rest: String = stripped_line.chars().skip(2).collect();
                stripped_line = py_str::strip(&rest).to_owned();
            }

            if stripped_line.contains(':') {
                let key = py_str::strip(stripped_line.split(':').next().unwrap_or("")).to_owned();
                // The stack always keeps its first level (indent 0 never pops).
                if let Some(level) = stack.last_mut() {
                    if level.contains_key(&key) {
                        duplicates.push(DuplicateKey { key: key.clone(), line: line_num });
                    }
                    let count = level.entry(key).or_insert(0);
                    *count = count.saturating_add(1);
                }

                if stripped_line.ends_with(':') {
                    stack.push(HashMap::new());
                    indent_level.push(current_indent.saturating_add(1));
                }
            }
        }

        Ok(duplicates)
    }

    /// `load_yaml_with_duplicates(yaml_file)`: ruamel `YAML(typ="rt")` with
    /// `allow_duplicate_keys = True` over `open(yaml_file, "r", encoding="utf-8")`;
    /// `frame` is this method's Python frame depth (the caller of `YAML.load`, which sets
    /// where ruamel raises `RecursionError`). Warnings ruamel issues are printed as
    /// `warnings.warn` prints them.
    ///
    /// # Errors
    /// `OSError`, `UnicodeDecodeError`, ruamel's errors.
    pub fn load_yaml_with_duplicates(&self, yaml_file: &str, frame: usize) -> Result<RtLoad, PyException> {
        let text = py_io::read_text_for_reader(yaml_file, Encoding::Utf8)?;
        let load =
            py_yaml::ruamel_rt_load_full_at(&text, yaml_file, frame).map_err(|e| py_yaml::ruamel_exception(&e))?;
        for w in &load.warnings {
            py_warnings::warn_default(w.category, &w.message, &py_yaml::ruamel_warning_location(w));
        }
        Ok(load)
    }

    /// `validate_map_schema(map_file_path)`: validates the map JSON file against
    /// `<schema_dir>/map_recipe_schema.json`; `frame` is this method's Python frame depth.
    ///
    /// # Errors
    /// `OSError` from `os.path.abspath`, the validator's exceptions (load failures are
    /// reported and return `(False, [])`).
    pub fn validate_map_schema(&self, map_file_path: &str, frame: usize) -> Result<(bool, Vec<ValidationEntry>), PyException> {
        let logger = &self.base.logger;
        let mut entries: Vec<ValidationEntry> = Vec::new();
        // Python reference: cpact/schema_checker/validators/validate_scenario_schema.py:276
        logger.info(format!("\u{1f4cd} Attempting to load map file from: {}", py_os_path::abspath(map_file_path)?));
        let map_data = match self.base.load_schema(map_file_path) {
            Ok(v) => v,
            Err(e) => {
                CustomExceptionHandler::print_exception(&e)?;
                logger.error(format!("\u{274c} Failed to load map file '{map_file_path}': {e}"));
                return Ok((false, entries));
            }
        };
        // try: spec_schema_dir = self.schema_dir (an attribute read cannot fail here)
        let spec_schema_dir = &self.base.schema_dir;

        // Find files like map_file_schema_0.7.json, map_file_schema_1.2.json
        let map_schema_file = py_os_path::join(spec_schema_dir, &["map_recipe_schema.json"]);
        if map_schema_file.is_empty() {
            logger.error(format!("\u{274c} No map recipe schemas found in: {}", self.base.schema_dir));
            return Ok((false, entries));
        }

        let map_schema = match self.base.load_schema(&map_schema_file) {
            Ok(v) => v,
            Err(e) => {
                CustomExceptionHandler::print_exception(&e)?;
                logger.error(format!("\u{274c} Failed to load map schema '{map_schema_file}': {e}"));
                return Ok((false, entries));
            }
        };

        let validator = Draft7Validator::new(map_schema).map_err(|e| e.to_py_exception())?;
        let errors = validator.iter_errors_at_depth(&map_data, frame).map_err(|e| e.to_py_exception())?;
        let errors = sorted_by_path(errors).map_err(|e| e.to_py_exception())?;
        let collateral = py_os_path::basename(map_file_path);

        if errors.is_empty() {
            logger.info("\u{2705} Map Schema is valid");
            entries.push(ValidationEntry::new("Map Schema", collateral, "SUCCESS", "Map schema is valid"));
            return Ok((true, entries));
        }

        logger.error(format!("\u{274c} Map Schema validation FAILED: {map_file_path}"));
        for error in &errors {
            let path = error_path(error);
            entries.push(ValidationEntry {
                path: path.clone(),
                ..ValidationEntry::new("Map Schema", collateral.clone(), "ERROR", error.message.clone())
            });
            if !path.is_empty() {
                logger.debug(format!("   Path: {path}\n"));
            }
        }

        Ok((false, entries))
    }
}

/// `scenario_data.get(key, "")` on a ruamel value.
fn field(scenario_data: &PyValue, key: &str) -> Result<PyValue, PyException> {
    get_or(scenario_data, key, empty(), ruamel_type_name)
}

impl SchemaValidate for ScenarioSchemaValidator {
    /// `validate_schema(data_file)`: duplicate-key scan, ruamel load, schema validation
    /// (connection fields case-insensitive), then the map file.
    ///
    /// # Errors
    /// `OSError`/`UnicodeDecodeError` from the duplicate scan, `RecursionError` from the
    /// normalizer or validator, the validator's exceptions for malformed schemas,
    /// `AttributeError` when the document or its `test_scenario` is not a mapping,
    /// path-resolution errors, `OSError` from resolving the map path.
    fn validate_schema(&self, data_file: &str, frame: usize) -> Result<SchemaValidationResult, PyException> {
        let logger = &self.base.logger;
        let mut entries: Vec<ValidationEntry> = Vec::new();
        // Python reference: cpact/schema_checker/validators/validate_scenario_schema.py:111
        logger.info(format!("Validating {data_file} against scenario schema..."));
        // Check the duplicate keys in the YAML file
        let duplicate_warnings = Self::scan_duplicates(data_file)?;
        let collateral = py_os_path::basename(data_file);
        for dup in &duplicate_warnings {
            touch_result_collector()?;
            entries.push(ValidationEntry {
                line: dup.line.to_string(),
                ..ValidationEntry::new("Duplicate Key", collateral.clone(), "WARNING", format!("Duplicate key '{}'", dup.key))
            });
        }
        if !duplicate_warnings.is_empty() {
            logger.warning("Duplicate keys found in the YAML file:");
            for warning in &duplicate_warnings {
                logger.warning(format!(" * {}", py_fmt::repr(&warning.to_py_value())));
            }
        }

        // Load the YAML file with duplicate keys allowed
        let load = match self.load_yaml_with_duplicates(data_file, frame.saturating_add(1)) {
            Ok(l) => l,
            Err(e) => {
                CustomExceptionHandler::print_exception(&e)?;
                logger.error(format!("Failed to load YAML file: {e}"));
                entries.push(ValidationEntry::new("Scenario Schema", collateral, "FAIL", e.message.clone()));
                return Ok(SchemaValidationResult {
                    recipe_name: PyValue::Str(data_file.to_owned()),
                    config_name: empty(),
                    map_file: empty(),
                    schema_version: empty(),
                    recipe_schema_valid: Some(false),
                    map_schema_valid: Some(false),
                    config_schema_valid: None,
                    entries,
                });
            }
        };
        let data = &load.value;
        // data.get("test_scenario", {})
        let scenario_data = match data {
            PyValue::Dict(_) => data.get("test_scenario").cloned().unwrap_or_else(|| PyValue::Dict(PyDict::new())),
            _ => {
                return Err(PyException::builtin(
                    "AttributeError",
                    format!("'{}' object has no attribute 'get'", load.root_type),
                ));
            }
        };
        // Validate the data against the schema (connection fields are case-insensitive)
        let validator =
            Draft7Validator::new(normalize_schema(&self.base.schema, frame)?).map_err(|e| e.to_py_exception())?;
        let instance = normalize_data(data, frame)?;
        let errors = validator.iter_errors_at_depth(&instance, frame).map_err(|e| e.to_py_exception())?;
        let errors = sorted_by_path(errors).map_err(|e| e.to_py_exception())?;
        if !errors.is_empty() {
            for error in &errors {
                let path = error_path(error);
                touch_result_collector()?;
                entries.push(ValidationEntry {
                    path: path.clone(),
                    ..ValidationEntry::new("Scenario Schema", collateral.clone(), "FAIL", error.message.clone())
                });
                logger.error(format!(" * {}", error.message));
                if !path.is_empty() {
                    logger.debug(format!("   Path: {path}\n"));
                }
            }
            return Ok(SchemaValidationResult {
                recipe_name: field(&scenario_data, "test_name")?,
                config_name: empty(),
                map_file: field(&scenario_data, "map_file")?,
                recipe_schema_valid: Some(false),
                map_schema_valid: Some(false),
                config_schema_valid: None,
                schema_version: field(&scenario_data, "schema_version")?,
                entries,
            });
        }
        logger.info("\u{2705} Scenario Schema is valid");
        touch_result_collector()?;
        entries.push(ValidationEntry::new("Scenario Schema", collateral, "SUCCESS", "Scenario schema is valid"));
        logger.info("\u{1f50d} Starting MAP Schema Validation...");

        let mut map_valid = true;
        let mut scenario_data = scenario_data;
        // Python reference: cpact/schema_checker/validators/validate_scenario_schema.py:202 →
        // cpact/utils/path_resolver.py:250 (`yaml_data.get("paths", {})`): a non-mapping
        // document fails with ruamel's class name (`CommentedSeq`, `ScalarFloat`, ...).
        if !matches!(scenario_data, PyValue::Dict(_)) {
            return Err(PyException::builtin(
                "AttributeError",
                format!("'{}' object has no attribute 'get'", ruamel_type_name(&scenario_data)),
            ));
        }
        resolve_paths_in_yaml(&mut scenario_data, None, false).map_err(|e| e.to_py_exception())?;

        let map_file = if scenario_data.is_truthy() { field(&scenario_data, "map_file")? } else { empty() };
        if map_file.is_truthy() {
            let scenario_map_file = map_file;
            let scenario_dir = py_os_path::dirname(&py_os_path::abspath(data_file)?);
            let map_str = match &scenario_map_file {
                PyValue::Str(s) => s.clone(),
                other => {
                    // os.path.dirname(scenario_map_file) → os.fspath(...)
                    return Err(PyException::builtin(
                        "TypeError",
                        format!("expected str, bytes or os.PathLike object, not {}", ruamel_type_name(other)),
                    ));
                }
            };
            let resolved_map_file = if py_os_path::dirname(&map_str).is_empty() {
                py_os_path::join(&scenario_dir, &[map_str.as_str()])
            } else {
                map_str.clone()
            };
            let resolved_map_file =
                match resolve_allowed_path(&PyValue::Str(resolved_map_file), "map_file", Some(data_file), None) {
                    Ok(p) => p,
                    Err(PathGuardError::NotAllowed(exc)) => {
                        logger.error(format!("\u{274c} {exc}"));
                        entries.push(ValidationEntry::new(
                            "Map Schema",
                            py_os_path::basename(&map_str),
                            "FAIL",
                            exc.clone(),
                        ));
                        return Ok(SchemaValidationResult {
                            recipe_name: field(&scenario_data, "test_name")?,
                            config_name: empty(),
                            map_file: scenario_map_file,
                            schema_version: field(&scenario_data, "schema_version")?,
                            recipe_schema_valid: Some(false),
                            map_schema_valid: Some(false),
                            config_schema_valid: None,
                            entries,
                        });
                    }
                    Err(other) => return Err(other.to_py_exception()),
                };
            // Python reference: cpact/schema_checker/validators/validate_scenario_schema.py:235
            logger.info(format!("\u{1f4cd} Resolved map file absolute path: {resolved_map_file}"));

            logger.info(format!("map_file detected in YAML: {resolved_map_file}"));
            let (valid, map_entries) = self.validate_map_schema(&resolved_map_file, frame.saturating_add(1))?;
            map_valid = valid;
            entries.extend(map_entries);
        }
        Ok(SchemaValidationResult {
            recipe_name: field(&scenario_data, "test_name")?,
            config_name: empty(),
            map_file: field(&scenario_data, "map_file")?,
            schema_version: field(&scenario_data, "schema_version")?,
            recipe_schema_valid: Some(errors.is_empty()),
            map_schema_valid: Some(map_valid),
            config_schema_valid: None,
            entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(text: &str) -> Vec<(String, usize)> {
        let dir = std::env::temp_dir().join(format!("cpact_schema_scan_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("t{}.yaml", text.len()));
        std::fs::write(&path, text).unwrap();
        let out = ScenarioSchemaValidator::scan_duplicates(&path.to_string_lossy()).unwrap();
        let _ = std::fs::remove_file(&path);
        out.into_iter().map(|d| (d.key, d.line)).collect()
    }

    #[test]
    fn duplicates_by_indentation() {
        assert_eq!(scan("a: 1\nb: 2\na: 3\n"), [("a".to_owned(), 3)]);
        assert_eq!(scan("x:\n  a: 1\ny:\n  a: 2\n"), Vec::<(String, usize)>::new());
        assert_eq!(scan("l:\n  - a: 1\n    a: 2\n  - a: 3\n"), [("a".to_owned(), 3)]);
        assert_eq!(scan("# a: 1\n\na: 1\r\na: 2\r\n"), [("a".to_owned(), 4)]);
    }
}
