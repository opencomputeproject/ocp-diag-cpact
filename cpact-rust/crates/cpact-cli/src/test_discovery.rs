// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/test_discovery.py` (recipe discovery and listing for the CLI).
//!
//! `discover_tests` finds scenario YAML files under `--test_dir` (with the metadata
//! filters of the parsed arguments), `list_tests` prints them as a table, and
//! `list_scenarios_with_connections` (not called by `main()`, translated for
//! completeness) adds whether every connection a scenario uses is configured.

use cpact_engine::pyobj::{get, get_or, getitem, s};
use cpact_pylibs::tabulate::{Headers, Options, TableFmt, tabulate};
use cpact_pyshim::py_builtins::hash_key;
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_ops::{py_contains, py_iter, py_str_join};
use cpact_pyshim::py_os;
use cpact_pyshim::py_os_path;
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_pyshim::ToPyException as _;
use cpact_utils::custom_exception_handler::CustomExceptionHandler;
use cpact_utils::logger_utils::TestLogger;
use cpact_utils::path_guard::{PathGuardError, resolve_allowed_path};
use cpact_utils::scenario_parser::load_yaml_file;

/// The metadata filters `discover_tests` reads from the parsed arguments with
/// `getattr(filters, name, None)` (`--test_id`, `--test_name`, `--test_group`, `--tags`).
/// `None` (or an empty value) means the filter is not applied, as Python's truthiness
/// test does.
#[derive(Debug, Clone, Copy, Default)]
pub struct Filters<'a> {
    /// `filters.test_id`: list of accepted IDs.
    pub test_id: Option<&'a [String]>,
    /// `filters.test_name`: case-insensitive substring.
    pub test_name: Option<&'a str>,
    /// `filters.test_group`: exact match.
    pub test_group: Option<&'a str>,
    /// `filters.tags`: any shared tag.
    pub tags: Option<&'a [String]>,
}

/// `logger or TestLogger().get_logger()`.
fn logger_or_default(logger: Option<&Logger>) -> Result<Logger, PyException> {
    match logger {
        Some(l) => Ok(l.clone()),
        None => Ok(TestLogger::instance()?.get_logger()),
    }
}

/// `x.lower()` on a value that must be a `str`.
fn lower_of(v: &PyValue) -> Result<String, PyException> {
    match v {
        // Python's `str.lower()`: Unicode 14 full lowercase mapping with final sigma.
        PyValue::Str(x) => Ok(cpact_pyshim::py_str::lower(x)),
        // CATCH-ALL: `.lower()` exists on `str` only.
        other => Err(cpact_pyshim::py_ops::attribute_error(other, "lower")),
    }
}

/// `set(x)` of a value: iterate, hashing each element (`TypeError` for unhashable items).
fn py_set(v: &PyValue) -> Result<Vec<PyKey>, PyException> {
    let mut out: Vec<PyKey> = Vec::new();
    for item in py_iter(v)? {
        let key = hash_key(&item).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?;
        if !out.contains(&key) {
            out.push(key);
        }
    }
    Ok(out)
}

/// Apply the filters to one recipe's `test_scenario` metadata; `Ok(false)` = `continue`.
fn passes_filters(metadata: &PyValue, filters: &Filters<'_>) -> Result<bool, PyException> {
    // test_id: list of accepted IDs
    if let Some(ids) = filters.test_id.filter(|v| !v.is_empty()) {
        let id = get(metadata, "test_id")?;
        if !ids.iter().any(|x| id == s(x)) {
            return Ok(false);
        }
    }

    // test_name: substring match (case-insensitive)
    if let Some(wanted) = filters.test_name.filter(|v| !v.is_empty()) {
        let name = get_or(metadata, "test_name", s(""))?;
        // Python evaluates `filters.test_name.lower()` first, then `name.lower()`.
        let wanted = cpact_pyshim::py_str::lower(wanted);
        if !lower_of(&name)?.contains(wanted.as_str()) {
            return Ok(false);
        }
    }

    // test_group: exact match
    if let Some(group) = filters.test_group.filter(|v| !v.is_empty())
        && s(group) != get(metadata, "test_group")?
    {
        return Ok(false);
    }

    // tags: intersection with scenario tags
    if let Some(tags) = filters.tags.filter(|v| !v.is_empty()) {
        let scenario_tags = py_set(&get_or(metadata, "tags", PyValue::List(Vec::new()))?)?;
        if !tags.iter().any(|t| scenario_tags.contains(&PyKey::str(t))) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `discover_tests(test_dir, filters, logger=None, errors=None)`: every `.yaml`/`.yml`
/// file under `test_dir` (os.walk order) whose metadata passes the filters. A file that
/// fails to load is reported (`CustomExceptionHandler.print_exception` + an error log
/// line), appended to `errors` and skipped.
/// Python reference: cpact/test_discovery.py:29
///
/// # Errors
/// What reporting a failed file raises (writing to `sys.stderr`, the logger).
pub fn discover_tests(
    test_dir: &str,
    filters: Option<&Filters<'_>>,
    logger: Option<&Logger>,
    mut errors: Option<&mut Vec<String>>,
) -> Result<Vec<String>, PyException> {
    let logger = logger_or_default(logger)?;
    let mut matched_tests: Vec<String> = Vec::new();

    for entry in py_os::walk(test_dir) {
        for file in &entry.filenames {
            // Keep behavior: only YAML/YML considered (JSON commented in original)
            if !(file.ends_with(".yaml") || file.ends_with(".yml")) {
                continue;
            }

            let file_path = py_os_path::join(&entry.dirpath, &[file.as_str()]);
            let attempt = || -> Result<bool, PyException> {
                let data = load_yaml_file(&file_path)?;
                let metadata = get_or(&data, "test_scenario", PyValue::Dict(PyDict::new()))?;

                // Apply filters only if provided (an argparse Namespace is always truthy)
                if let Some(filters) = filters {
                    return passes_filters(&metadata, filters);
                }
                Ok(true)
            };
            match attempt() {
                Ok(true) => matched_tests.push(file_path),
                Ok(false) => {}
                Err(exc) => {
                    CustomExceptionHandler::print_exception(&exc)?;
                    // Python reference: cpact/test_discovery.py:91
                    logger.error(format!("Failed to parse {file_path}: {exc}"));
                    if let Some(errors) = errors.as_deref_mut() {
                        errors.push(file_path);
                    }
                }
            }
        }
    }

    Ok(matched_tests)
}

/// `not doc or "test_scenario" not in doc`.
fn missing_scenario(doc: &PyValue) -> Result<bool, PyException> {
    Ok(!doc.is_truthy() || !py_contains(doc, &s("test_scenario"))?)
}

/// `", ".join([str(t) for t in v])` over an iterable value.
fn join_str_items(v: &PyValue) -> Result<String, PyException> {
    let items: Vec<PyValue> = py_iter(v)?.iter().map(|t| PyValue::Str(py_fmt::str(t))).collect();
    py_str_join(", ", &PyValue::List(items))
}

/// `tabulate(rows, headers=headers, tablefmt="grid")`.
fn grid(rows: Vec<PyValue>, headers: &[&str]) -> Result<String, PyException> {
    tabulate(&rows, &Headers::strs(headers), &Options::new(TableFmt::Grid)).map_err(|e| e.to_py_exception())
}

/// `list_tests(test_files, logger=None)`: a grid table of the recipes' metadata, then the
/// files that have no `test_scenario`.
/// Python reference: cpact/test_discovery.py:99
///
/// # Errors
/// What loading a recipe raises (not caught here) and `TypeError`/`AttributeError` for
/// malformed metadata.
pub fn list_tests(test_files: &[String], logger: Option<&Logger>) -> Result<(), PyException> {
    let logger = logger_or_default(logger)?;

    // Python reference: cpact/test_discovery.py:112
    let headers = ["Test ID", "Test Name", "Test Group", "Tags", "Description"];
    let skipped_header = ["Test File", "Reason"];
    let mut rows: Vec<PyValue> = Vec::new();
    let mut skipped_tests: Vec<PyValue> = Vec::new();

    for test_file in test_files {
        logger.info(format!("Processing test file: {test_file}"));
        let scenario_doc = load_yaml_file(test_file)?;

        if missing_scenario(&scenario_doc)? {
            // Keep both error lines from original
            // Python reference: cpact/test_discovery.py:123
            logger.error(format!("\u{274c} Invalid test scenario in {test_file}. Skipping."));
            logger.error(format!("\u{274c} No test scenario found in {test_file}. Skipping."));
            skipped_tests.push(PyValue::List(vec![s(test_file), s("No test scenario found or invalid format")]));
            continue;
        }

        let test_scenario = getitem(&scenario_doc, "test_scenario")?;
        let row = vec![
            s(&py_fmt::str(&get_or(&test_scenario, "test_id", s(""))?)),
            s(&py_fmt::str(&get_or(&test_scenario, "test_name", s(""))?)),
            s(&py_fmt::str(&get_or(&test_scenario, "test_group", s(""))?)),
            s(&join_str_items(&get_or(&test_scenario, "tags", PyValue::List(Vec::new()))?)?),
            s(&py_fmt::str(&get_or(&test_scenario, "description", s(""))?)),
        ];
        rows.push(PyValue::List(row));
    }

    if !rows.is_empty() {
        logger.info(format!("\n{}", grid(rows, &headers)?));
    }

    logger.info("=".repeat(60));
    if !skipped_tests.is_empty() {
        // Python reference: cpact/test_discovery.py:146
        logger.info(format!("\u{26a0}\u{fe0f} Skipped {} invalid test scenarios:", skipped_tests.len()));
        logger.info(format!("\n{}", grid(skipped_tests, &skipped_header)?));
    }
    Ok(())
}

/// `get_scenario_connection_details(scenario_data)` (nested in
/// `list_scenarios_with_connections`): `(connection, connection_type)` pairs of the
/// scenario's steps and, recursively, of the scenarios they reference.
/// Python reference: cpact/test_discovery.py:170
///
/// # Errors
/// `AttributeError`/`TypeError` for malformed steps, what loading a nested recipe raises.
pub fn get_scenario_connection_details(scenario_data: &PyValue) -> Result<Vec<(PyValue, PyValue)>, PyException> {
    let mut details: Vec<(PyValue, PyValue)> = Vec::new();
    let steps = get_or(scenario_data, "test_steps", PyValue::List(Vec::new()))?;
    let scenario_steps = if steps.is_truthy() { steps } else { PyValue::List(Vec::new()) };

    for step in py_iter(&scenario_steps)? {
        // Direct connection info
        if py_contains(&step, &s("connection"))? && py_contains(&step, &s("connection_type"))? {
            details.push((getitem(&step, "connection")?, getitem(&step, "connection_type")?));
        }

        // Nested scenario reference
        let mut scenario_path = get(&step, "scenario_path")?;
        if scenario_path.is_truthy() {
            match resolve_allowed_path(&scenario_path, "scenario_path", None, None) {
                Ok(p) => scenario_path = PyValue::Str(p),
                Err(PathGuardError::NotAllowed(m)) => {
                    TestLogger::instance()?.get_logger().warning(m);
                    continue;
                }
                Err(e @ PathGuardError::Os(_)) => return Err(e.to_py_exception()),
            }
        }
        if let PyValue::Str(path) = &scenario_path
            && !path.is_empty()
            && py_os_path::exists(path)
        {
            let nested_doc = load_yaml_file(path)?;
            let nested = get(&nested_doc, "test_scenario")?;
            if nested.is_truthy() {
                details.extend(get_scenario_connection_details(&nested)?);
            }
        }
    }
    Ok(details)
}

/// `check_scenario_connections(scenario_details, conn_config)` (nested in
/// `list_scenarios_with_connections`): every connection exists and its type entry is
/// not an "empty" marker.
/// Python reference: cpact/test_discovery.py:207
///
/// # Errors
/// `TypeError` for unhashable names, `AttributeError` for non-dict sections.
pub fn check_scenario_connections(scenario_details: &[(PyValue, PyValue)], conn_config: &PyDict) -> Result<bool, PyException> {
    for (conn_name, conn_type) in scenario_details {
        let key = hash_key(conn_name).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?;
        let c = conn_config.get(&key).cloned().unwrap_or(PyValue::None);
        if !c.is_truthy() {
            return Ok(false);
        }
        let c_t = match &c {
            PyValue::Dict(d) => {
                let k = hash_key(conn_type).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?;
                d.get(&k).cloned().unwrap_or(PyValue::None)
            }
            // CATCH-ALL: `.get` exists on dicts only.
            other => return Err(cpact_pyshim::py_ops::attribute_error(other, "get")),
        };
        // Python reference: cpact/test_discovery.py:224
        let empty = [s("N/A"), s("None"), s("n/a"), s("none"), s(""), PyValue::None];
        if empty.contains(&c_t) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `list_scenarios_with_connections(test_files, connections, logger=None)`: a grid table
/// of the recipes' metadata plus an "Executable" column; returns the rows.
/// Python reference: cpact/test_discovery.py:152
///
/// # Errors
/// What loading a recipe raises and `TypeError`/`AttributeError` for malformed data.
pub fn list_scenarios_with_connections(
    test_files: &[String],
    connections: &PyDict,
    logger: Option<&Logger>,
) -> Result<Vec<Vec<PyValue>>, PyException> {
    let logger = logger_or_default(logger)?;

    // Python reference: cpact/test_discovery.py:229
    let headers = ["Test ID", "Test Name", "Test Group", "Tags", "Description", "Executable"];
    let mut rows: Vec<Vec<PyValue>> = Vec::new();

    for test_file in test_files {
        let doc = load_yaml_file(test_file)?;
        let test_scenario = get_or(&doc, "test_scenario", PyValue::Dict(PyDict::new()))?;
        if !test_scenario.is_truthy() {
            // Python reference: cpact/test_discovery.py:243
            logger.error(format!("\u{274c} No test scenario found in {test_file}. Skipping."));
            continue;
        }

        let conn_details = get_scenario_connection_details(&test_scenario)?;
        rows.push(vec![
            get_or(&test_scenario, "test_id", s(""))?,
            get_or(&test_scenario, "test_name", s(""))?,
            get_or(&test_scenario, "test_group", s(""))?,
            s(&join_str_items(&get_or(&test_scenario, "tags", PyValue::List(Vec::new()))?)?),
            get_or(&test_scenario, "description", s(""))?,
            PyValue::Bool(check_scenario_connections(&conn_details, connections)?),
        ]);
    }

    if !rows.is_empty() {
        let table: Vec<PyValue> = rows.iter().map(|r| PyValue::List(r.clone())).collect();
        logger.info(format!("\n{}", grid(table, &headers)?));
    }
    Ok(rows)
}
