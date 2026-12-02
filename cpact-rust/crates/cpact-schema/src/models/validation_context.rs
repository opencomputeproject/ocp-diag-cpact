// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/models/validation_context.py`.
//!
//! Both dataclasses are declared but unused by CPACT (`ValidationContext` is exported
//! from `cpact.schema_checker`; this module's `SchemaValidationResult` is shadowed by the
//! one in `validation_result.py`).

use cpact_pyshim::value::PyDict;

/// `ValidationContext`.
// Python reference: cpact/schema_checker/models/validation_context.py:38
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationContext {
    pub schema_type: String,
    pub schema_version: String,
    pub schema_dir: String,
    pub schema_file: String,
}

/// `SchemaValidationResult` as declared in `validation_context.py`.
// Python reference: cpact/schema_checker/models/validation_context.py:46
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaValidationResult {
    pub recipe_schema_valid: bool,
    pub map_schema_valid: bool,
    pub config_schema_valid: bool,
    /// `metadata: dict = field(default_factory=dict)`
    pub metadata: PyDict,
}
