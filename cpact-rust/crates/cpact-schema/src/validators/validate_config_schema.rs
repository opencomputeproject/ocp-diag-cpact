// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/validators/validate_config_schema.py`.

use cpact_pylibs::jsonschema::{Draft7Validator, sorted_by_path};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_os_path;
use cpact_pyshim::value::{PyDict, PyValue};

use crate::base_schema::{BaseSchema, SchemaValidate};
use crate::models::validation_result::{SchemaValidationResult, ValidationEntry};
use cpact_pyshim::py_exception::ToPyException as _;
use crate::utils::case_normalizer::{normalize_data, normalize_schema};
use crate::validators::{error_path, get_or};

/// `ConfigSchemaValidator(BaseSchema)`: validates a connection config file.
#[derive(Debug, Clone)]
pub struct ConfigSchemaValidator {
    /// The `BaseSchema` part (`schema`, `schema_dir`, `logger`).
    pub base: BaseSchema,
    /// `self.report` (initialised, never used).
    pub report: Vec<PyValue>,
}

impl ConfigSchemaValidator {
    /// `type(self).__name__`.
    pub const CLASS_NAME: &'static str = "ConfigSchemaValidator";

    /// `ConfigSchemaValidator(schema, schema_dir)`.
    ///
    /// # Errors
    /// See [`BaseSchema::new`].
    pub fn new(schema: &str, schema_dir: &str) -> Result<Self, PyException> {
        Ok(Self { base: BaseSchema::new(Self::CLASS_NAME, schema, schema_dir)?, report: Vec::new() })
    }
}

/// `data.get("test_scenario", {}).get(key, "")`.
fn scenario_field(data: &PyValue, key: &str) -> Result<PyValue, PyException> {
    let scenario = get_or(data, "test_scenario", PyValue::Dict(PyDict::new()), PyValue::type_name)?;
    get_or(&scenario, key, PyValue::Str(String::new()), PyValue::type_name)
}

impl SchemaValidate for ConfigSchemaValidator {
    /// `validate_schema(data_file)`: validates the config against the schema with
    /// connection fields compared case-insensitively.
    ///
    /// # Errors
    /// What loading the file raises, `RecursionError` from the normalizer or validator,
    /// the validator's exceptions for malformed schemas, and `AttributeError` when the
    /// file is not a mapping (or its `test_scenario` is not one).
    fn validate_schema(&self, data_file: &str, frame: usize) -> Result<SchemaValidationResult, PyException> {
        let logger = &self.base.logger;
        let mut entries: Vec<ValidationEntry> = Vec::new();
        let data = self.base.load_schema(data_file)?;
        // Connection fields are validated case-insensitively
        let validator =
            Draft7Validator::new(normalize_schema(&self.base.schema, frame)?).map_err(|e| e.to_py_exception())?;
        let instance = normalize_data(&data, frame)?;
        let errors = validator.iter_errors_at_depth(&instance, frame).map_err(|e| e.to_py_exception())?;
        let errors = sorted_by_path(errors).map_err(|e| e.to_py_exception())?;
        let collateral = py_os_path::basename(data_file);

        if errors.is_empty() {
            // Python reference: cpact/schema_checker/validators/validate_config_schema.py:59
            logger.info("\u{2705} Config Schema is valid");
            entries.push(ValidationEntry::new("Config Schema", collateral, "SUCCESS", "Config Schema is valid"));
            return Ok(SchemaValidationResult {
                recipe_name: scenario_field(&data, "test_name")?,
                map_file: scenario_field(&data, "map_file")?,
                config_name: PyValue::Str(data_file.to_owned()),
                schema_version: get_or(&data, "schema_version", PyValue::Str(String::new()), PyValue::type_name)?,
                recipe_schema_valid: None,
                map_schema_valid: None,
                config_schema_valid: Some(true),
                entries,
            });
        }

        // Python reference: cpact/schema_checker/validators/validate_config_schema.py:81
        logger.info("\u{274c} Validation error");
        for error in &errors {
            let path = error_path(error);
            entries.push(ValidationEntry {
                path: path.clone(),
                ..ValidationEntry::new("Config Schema", collateral.clone(), "ERROR", error.message.clone())
            });
            if !path.is_empty() {
                logger.debug(format!("   Path: {path}"));
            }
            logger.info("\n");
        }
        Ok(SchemaValidationResult {
            recipe_name: scenario_field(&data, "test_name")?,
            map_file: scenario_field(&data, "map_file")?,
            config_name: PyValue::Str(data_file.to_owned()),
            schema_version: get_or(&data, "schema_version", PyValue::Str(String::new()), PyValue::type_name)?,
            recipe_schema_valid: None,
            map_schema_valid: None,
            config_schema_valid: Some(errors.is_empty()),
            entries,
        })
    }
}
