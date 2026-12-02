// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/factories/schema_factory.py`.

use cpact_pyshim::py_exception::PyException;

use crate::base_schema::SchemaValidate;
use crate::models::validation_result::SchemaValidationResult;
use crate::validators::validate_config_schema::ConfigSchemaValidator;
use crate::validators::validate_scenario_schema::ScenarioSchemaValidator;

/// A validator class in `ExecutorFactory.EXECUTOR_MAP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaExecutorClass {
    /// `ConfigSchemaValidator`
    Config,
    /// `ScenarioSchemaValidator`
    Scenario,
}

impl SchemaExecutorClass {
    /// The class `__name__`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Config => ConfigSchemaValidator::CLASS_NAME,
            Self::Scenario => ScenarioSchemaValidator::CLASS_NAME,
        }
    }

    /// `executor_cls(schema_path, schema_dir)`.
    ///
    /// # Errors
    /// See [`crate::base_schema::BaseSchema::new`].
    pub fn instantiate(self, schema: &str, schema_dir: &str) -> Result<SchemaExecutor, PyException> {
        Ok(match self {
            Self::Config => SchemaExecutor::Config(ConfigSchemaValidator::new(schema, schema_dir)?),
            Self::Scenario => SchemaExecutor::Scenario(ScenarioSchemaValidator::new(schema, schema_dir)?),
        })
    }
}

/// An instance of a validator class from the factory.
#[derive(Debug, Clone)]
pub enum SchemaExecutor {
    Config(ConfigSchemaValidator),
    Scenario(ScenarioSchemaValidator),
}

impl SchemaValidate for SchemaExecutor {
    fn validate_schema(&self, data_file: &str, frame: usize) -> Result<SchemaValidationResult, PyException> {
        match self {
            Self::Config(v) => v.validate_schema(data_file, frame),
            Self::Scenario(v) => v.validate_schema(data_file, frame),
        }
    }
}

/// `ExecutorFactory`: the validator class for a schema type.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExecutorFactory;

impl ExecutorFactory {
    /// `EXECUTOR_MAP`.
    // Python reference: cpact/schema_checker/factories/schema_factory.py:41
    pub const EXECUTOR_MAP: [(&'static str, SchemaExecutorClass); 2] =
        [("config", SchemaExecutorClass::Config), ("scenario", SchemaExecutorClass::Scenario)];

    /// `ExecutorFactory.get_executor(schema_type)`.
    ///
    /// # Errors
    /// `ValueError("Unsupported schema type: ...")`.
    pub fn get_executor(schema_type: &str) -> Result<SchemaExecutorClass, PyException> {
        Self::EXECUTOR_MAP.iter().find(|(name, _)| *name == schema_type).map(|(_, cls)| *cls).ok_or_else(|| {
            // Python reference: cpact/schema_checker/factories/schema_factory.py:52
            PyException::builtin("ValueError", format!("Unsupported schema type: {schema_type}"))
        })
    }
}
