// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/recipe_validation.py` (`--schema_check` and the pre-run
//! validation of a recipe and every nested recipe it invokes).
//!
//! Port addition: `caller_frames`, the Python frame depth of the code that calls
//! `SchemaService.validate` (see [`cpact_schema::SCHEMA_CHECK_CALLER_FRAMES`] and
//! [`cpact_schema::RUN_CALLER_FRAMES`]); Python's `RecursionError` thresholds in the
//! schema validators depend on it.

use std::collections::HashSet;

use cpact_engine::adapters::SchemaOutcome;
use cpact_engine::pyobj::{PyResultExt as _, get, get_or, getitem, s};
use cpact_pyshim::ToPyException as _;
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_ops::{py_contains, py_iter};
use cpact_pyshim::py_os_path;
use cpact_pyshim::py_pathlib::path_str;
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_schema::{SchemaService, ValidationRequest, ValidationResult, ValidationSource};
use cpact_scoring::ScoreManager;
use cpact_utils::path_guard::{PathGuardError, resolve_allowed_path};
use cpact_utils::path_resolver::resolve_paths_in_yaml;
use cpact_utils::scenario_parser::load_yaml_file;

/// `schema_file[0] if schema_file else None`.
fn first_schema_file(schema_file: Option<&[String]>) -> Option<String> {
    schema_file.and_then(<[String]>::first).cloned()
}

/// `validate_schema(schema_type, schema_file, data, logger)`: validate `data` (a file or
/// directory path) against the schema type, publishing the report.
/// Python reference: cpact/recipe_validation.py:28
///
/// # Errors
/// What the validation raises (e.g. `FileNotFoundError` for a directory argument).
pub fn validate_schema(
    schema_type: &str,
    schema_file: Option<&[String]>,
    data: &str,
    logger: Option<&Logger>,
    caller_frames: usize,
) -> Result<ValidationResult, PyException> {
    let service = SchemaService::new(logger.cloned(), caller_frames)?;

    let request = ValidationRequest::new(ValidationSource::Str(data.to_owned()), schema_type, first_schema_file(schema_file));

    service.validate(&request, true)
}

/// `not doc or "test_scenario" not in doc`.
fn missing_scenario(doc: &PyValue) -> Result<bool, PyException> {
    Ok(!doc.is_truthy() || !py_contains(doc, &s("test_scenario"))?)
}

/// `{"message": message}`.
fn message_metadata(message: &str) -> PyDict {
    let mut md = PyDict::new();
    md.insert(PyKey::str("message"), s(message));
    md
}

/// `validate_recipe(schema_type, schema_file, scenario_path, logger, score_manager,
/// execution_id, visited=None)`: validate a recipe, record the result on
/// `execution_id`, then validate each `invoke_scenario` child (as a nested run
/// `"{execution_id}.{child test_id}"`). `caller_frames` is the Python stack depth of
/// this call's caller of `SchemaService.validate` (one more per nesting level).
/// Python reference: cpact/recipe_validation.py:62
///
/// # Errors
/// What loading, resolving, validating or recording raises.
#[expect(clippy::too_many_arguments, reason = "the Python signature plus the frame depth")]
pub fn validate_recipe(
    schema_type: &str,
    schema_file: Option<&[String]>,
    scenario_path: &str,
    logger: &Logger,
    score_manager: &ScoreManager,
    execution_id: &PyValue,
    visited: &mut HashSet<String>,
    caller_frames: usize,
) -> Result<bool, PyException> {
    // str(Path(scenario_path).resolve())
    let scenario_path = path_str(&py_os_path::realpath(scenario_path)?);
    // Prevent circular invocation
    let scenario_doc = load_yaml_file(&scenario_path)?;
    if missing_scenario(&scenario_doc)? {
        // Python reference: cpact/recipe_validation.py:78
        logger.error(format!("Invalid scenario file: {scenario_path}"));
        return Ok(false);
    }

    let mut scenario_data = getitem(&scenario_doc, "test_scenario")?;
    // resolve_paths_in_yaml(scenario_data, scenario_data.get("paths", {}))
    get_or(&scenario_data, "paths", PyValue::Dict(PyDict::new()))?;
    resolve_paths_in_yaml(&mut scenario_data, None, false).py()?;

    if visited.contains(&scenario_path) {
        // Python reference: cpact/recipe_validation.py:87
        logger.warning(format!("Circular invocation detected: {scenario_path}"));
        return Ok(false);
    }

    visited.insert(scenario_path.clone());

    let service = SchemaService::new(Some(logger.clone()), caller_frames)?;

    let request =
        ValidationRequest::new(ValidationSource::Str(scenario_path.clone()), schema_type, first_schema_file(schema_file));

    let result = service.validate(&request, true)?;
    let recipe = result.results.first().ok_or_else(|| PyException::builtin("IndexError", "list index out of range"))?;
    if recipe.recipe_schema_valid != Some(true) {
        score_manager.record_schema_validation(execution_id, &SchemaOutcome(recipe)).py()?;
        return Ok(false);
    }
    // Record this recipe's validation result
    score_manager.record_schema_validation(execution_id, &SchemaOutcome(recipe)).py()?;

    let mut child_no: i64 = 1;

    let steps = get_or(&scenario_data, "test_steps", PyValue::List(Vec::new()))?;
    for step in py_iter(&steps)? {
        if get(&step, "step_type")? != s("invoke_scenario") {
            continue;
        }

        let child_path = get(&step, "scenario_path")?;
        if !child_path.is_truthy() {
            continue;
        }
        let child_path = match resolve_allowed_path(&child_path, "scenario_path", Some(&scenario_path), None) {
            Ok(p) => p,
            Err(PathGuardError::NotAllowed(m)) => {
                logger.error(&m);
                // Record on the parent so the run's final verdict is FAIL.
                score_manager.schema_validation(execution_id, PyValue::Bool(false), Some(message_metadata(&m))).py()?;
                return Ok(false);
            }
            Err(e @ PathGuardError::Os(_)) => return Err(e.to_py_exception()),
        };
        let child_doc = load_yaml_file(&child_path)?;
        if missing_scenario(&child_doc)? {
            // Python reference: cpact/recipe_validation.py:138
            let message = format!("Invalid scenario file: {child_path}");
            logger.error(&message);
            score_manager.schema_validation(execution_id, PyValue::Bool(false), Some(message_metadata(&message))).py()?;
            return Ok(false);
        }

        let mut child_data = getitem(&child_doc, "test_scenario")?;
        get_or(&child_data, "paths", PyValue::Dict(PyDict::new()))?;
        resolve_paths_in_yaml(&mut child_data, None, false).py()?;
        // f"{execution_id}.{scenario_data.get('test_id', f'child_{child_no}')}"
        let child_id = get_or(&child_data, "test_id", s(&format!("child_{child_no}")))?;
        let child_execution_id = s(&format!("{}.{}", py_fmt::str(execution_id), py_fmt::str(&child_id)));
        score_manager.start_nested_run(execution_id, &child_execution_id, &get(&child_data, "test_name")?).py()?;
        let valid = validate_recipe(
            schema_type,
            schema_file,
            &child_path,
            logger,
            score_manager,
            &child_execution_id,
            visited,
            caller_frames.saturating_add(1),
        )?;
        if !valid {
            return Ok(false);
        }

        child_no = child_no.saturating_add(1);
    }

    Ok(true)
}
