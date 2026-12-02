// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `cpact_scoring` duck-typing adapters (Python passes objects with the attributes the
//! scoring code reads; Rust needs trait impls, and the orphan rule keeps them out of both
//! `cpact-schema` and `cpact-scoring`).
//!
//! * [`SchemaOutcome`]: `ScoreManager.record_schema_validation(execution_id,
//!   validation_result=<SchemaValidationResult>)` (`recipe_validation.validate_recipe`;
//!   `ScenarioInvoker` has the call commented out). `SchemaValidationResult` has no
//!   `recipe_schema`/`map_schema` attributes, so the defaults (`None`) apply.
//! * [`PassedOutcome`]: `ScoreManager.record_execution_step(execution_id,
//!   execution_result)` for any object with `.passed` (no CPACT caller).

use cpact_pyshim::value::PyValue;
use cpact_schema::SchemaValidationResult;
use cpact_scoring::{ExecutionOutcome, SchemaValidationOutcome};

/// A `SchemaValidationResult` as the `validation_result` argument of
/// `record_schema_validation`.
#[derive(Debug, Clone, Copy)]
pub struct SchemaOutcome<'a>(pub &'a SchemaValidationResult);

fn opt_bool(v: Option<bool>) -> PyValue {
    v.map_or(PyValue::None, PyValue::Bool)
}

impl SchemaValidationOutcome for SchemaOutcome<'_> {
    fn recipe_schema_valid(&self) -> PyValue {
        opt_bool(self.0.recipe_schema_valid)
    }

    fn map_schema_valid(&self) -> PyValue {
        opt_bool(self.0.map_schema_valid)
    }
}

/// An object whose `.passed` attribute is the given value.
#[derive(Debug, Clone)]
pub struct PassedOutcome(pub PyValue);

impl ExecutionOutcome for PassedOutcome {
    fn passed(&self) -> PyValue {
        self.0.clone()
    }
}
