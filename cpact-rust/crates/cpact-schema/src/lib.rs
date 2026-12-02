// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python sources: `cpact/schema_checker/**` (the schema validation framework).
//!
//! | Python module | Rust module |
//! |---|---|
//! | `schema_checker/__init__.py` | re-exports below |
//! | `base_schema.py` | [`base_schema`] |
//! | `schema_service.py` | [`schema_service`] |
//! | `factories/schema_factory.py` | [`factories::schema_factory`] |
//! | `models/validation_context.py`, `validation_request.py`, `validation_result.py` | [`models`] |
//! | `reports/schema_reports.py` | [`reports::schema_reports`] |
//! | `utils/case_normalizer.py`, `schema_report.py`, `schema_utils.py` | [`utils`] |
//! | `validators/schema_validator.py`, `validate_config_schema.py`, `validate_scenario_schema.py` | [`validators`] |
//!
//! **Python frame depth.** Where Python raises `RecursionError` (YAML loaders, the case
//! normalizer, jsonschema) depends on how deep the call stack already is. The entry
//! point, [`SchemaService::new`], takes the Python frame depth of its caller; the methods
//! below it carry their own frame depth (`frame` arguments) exactly as Python's call
//! chain adds frames.
//!
//! **Package root.** `SchemaUtils.get_schema_dir` locates `spec/schema` relative to the
//! Python package; see [`utils::schema_utils::set_package_root`].
//!
//! Differential test: `tests/schema_cases.rs` against
//! `tools/oracle/capture_schema_cases.py`.

pub mod base_schema;
pub mod factories;
pub mod models;
pub mod reports;
pub mod schema_service;
pub mod utils;
pub mod validators;

pub use base_schema::{BaseSchema, SchemaValidate};
pub use models::validation_context::ValidationContext;
pub use models::validation_request::{ValidationRequest, ValidationSource};
pub use models::validation_result::{SchemaValidationResult, ValidationEntry, ValidationResult};
pub use schema_service::SchemaService;

/// Python frames on the stack in the caller of `SchemaService.validate` for
/// `--schema_check` (`main.py` module, `cpact.main.main`, `recipe_validation.validate_schema`).
pub const SCHEMA_CHECK_CALLER_FRAMES: usize = 3;

/// Python frames in the caller of `SchemaService.validate` during a run with schema
/// checking (`main.py` module, `main`, `run_test`, `validate_recipe`); add one per nested
/// `invoke_scenario` level (`validate_recipe` recurses).
pub const RUN_CALLER_FRAMES: usize = 4;