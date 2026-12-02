// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/main.py` (`run_test`, `get_final_results`, `main`).
//!
//! `main()` parses the command line, sets up the workspace, the `TestLogger` and the
//! allowed roots, then lists recipes, checks schemas, discovers connections or runs the
//! matched recipes through the engine.
//!
//! Port notes:
//! * The package root (Python: the folder holding `cpact/`, i.e.
//!   `os.path.dirname(os.path.dirname(os.path.abspath(__file__)))`) is resolved once by
//!   the launcher ([`resolve_package_root`]: the executable's folder when `spec/` sits
//!   next to it, else the working directory) and installed with
//!   `cpact_schema::utils::schema_utils::set_package_root`; [`package_root`] reads it.
//! * `SystemExit` (argparse exits, `sys.exit(1)`) and exceptions are both carried by
//!   [`MainExit`]; `main.py` catches only the exceptions.
//! * `--run_scenario_creator` (the excluded PyQt5 GUI) prints
//!   `--run_scenario_creator: Not implemented for now` and exits 1 (decision D6).

use std::collections::HashSet;
use std::sync::Arc;

use cpact_connections::logic::connection_factory::ConnectionFactory;
use cpact_connections::process::PyNum;
use cpact_engine::pyobj::{PyResultExt as _, get, get_or, getitem, s};
use cpact_engine::{ExecutionContext, Orchestrator};
use cpact_pyshim::ToPyException as _;
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_io::{self, Encoding};
use cpact_pyshim::py_json;
use cpact_pyshim::py_logging::{self, Logger};
use cpact_pyshim::py_ops::py_contains;
use cpact_pyshim::py_os;
use cpact_pyshim::py_os_path;
use cpact_pyshim::py_sys;
use cpact_pyshim::value::{PyDict, PyValue, StrKey};
use cpact_results::result_builder::{ResultCollector, is_failed_status, lock as rc_lock};
use cpact_scoring::ScoreManager;
use cpact_scoring::score_result::ScorePrinter;
use cpact_utils::logger_utils::TestLogger;
use cpact_utils::path_guard::configure_allowed_roots;
use cpact_utils::path_resolver::resolve_paths_in_yaml;
use cpact_utils::scenario_parser::load_yaml_file;

use crate::argparse::{ArgExit, ArgumentParser, Namespace};
use crate::connection_checks::discover_and_test_connections;
use crate::parser::build_parser;
use crate::recipe_validation::{validate_recipe, validate_schema};
use crate::test_discovery::{Filters, discover_tests, list_tests};
use crate::versions::get_version_info;

/// How `main()` ended other than by returning.
#[derive(Debug)]
pub enum MainExit {
    /// `SystemExit(status)` (argparse's `exit`/`error`, `sys.exit(1)`); not caught by
    /// `main.py`'s `except Exception`.
    SystemExit(i32),
    /// An exception; `main.py` reports it with `CustomExceptionHandler` and exits 1.
    Exception(PyException),
}

impl From<PyException> for MainExit {
    fn from(e: PyException) -> Self {
        Self::Exception(e)
    }
}

impl From<ArgExit> for MainExit {
    fn from(e: ArgExit) -> Self {
        match e {
            ArgExit::Exit(status) => Self::SystemExit(status),
            ArgExit::Raise(exc) => Self::Exception(exc),
        }
    }
}

impl From<py_sys::StreamError> for MainExit {
    fn from(e: py_sys::StreamError) -> Self {
        Self::Exception(PyException::from(e))
    }
}

/// `print(*args)`.
fn print(args: &[&str]) -> Result<(), PyException> {
    py_sys::print(args).map_err(PyException::from)
}

/// `repr(list_of_str)`.
fn repr_str_list(items: &[String]) -> String {
    py_fmt::repr(&PyValue::List(items.iter().map(|x| s(x)).collect()))
}

/// The package root: the folder that plays the role of the one holding `cpact/`.
///
/// Port decision (needs the lead's approval as a D-decision): Python's root is the folder
/// of `main.py`. The `cpact` executable takes that role when the CPACT data layout
/// (`spec/`) sits next to it (the NuGet/.NET wrapper layout: `python <tool dir>/main.py`
/// becomes `<tool dir>/cpact`); otherwise (a development build under `target/`) the
/// working directory is used, which is where `python main.py` is run from in CI and in
/// the process goldens.
#[must_use]
pub fn resolve_package_root() -> String {
    let exe_dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|p| p.to_string_lossy().into_owned()));
    if let Some(dir) = exe_dir
        && py_os_path::isdir(&py_os_path::join(&dir, &["spec"]))
    {
        return dir;
    }
    py_os_path::getcwd().unwrap_or_default()
}

/// The package root set by the launcher ([`resolve_package_root`]).
#[must_use]
pub fn package_root() -> String {
    cpact_schema::utils::schema_utils::package_root()
}

/// `not doc or "test_scenario" not in doc`.
fn missing_scenario(doc: &PyValue) -> Result<bool, PyException> {
    Ok(!doc.is_truthy() || !py_contains(doc, &s("test_scenario"))?)
}

// --------------------------------------------------------------------------------------
// Execution
// --------------------------------------------------------------------------------------

/// `run_test(file_path, workspace, logger=None, historical_data=None,
/// score_weights_path=None, schema_check=True)`: run one recipe and write the result
/// files into the log folder.
/// Python reference: cpact/main.py:79
///
/// # Errors
/// What loading, validating, running or writing the results raises (it reaches `main`).
pub fn run_test(
    file_path: &str,
    _workspace: &str,
    logger: Option<&Logger>,
    historical_data: Option<&[String]>,
    score_weights_path: Option<&str>,
    schema_check: bool,
) -> Result<(), PyException> {
    let logger = match logger {
        Some(l) => l.clone(),
        None => TestLogger::instance()?.get_logger(),
    };
    // Python reference: cpact/main.py:103
    logger.info(format!("\n\u{1f680} Running Test: {file_path}"));

    let scenario_doc = load_yaml_file(file_path)?;
    if missing_scenario(&scenario_doc)? {
        // Python reference: cpact/main.py:107
        logger.error(format!("\u{274c} Invalid test scenario in {file_path}. Skipping."));
        return Ok(());
    }

    let start_time = cpact_engine::pyobj::time();

    let mut scenario_data = getitem(&scenario_doc, "test_scenario")?;
    // resolve_paths_in_yaml(scenario_data, scenario_data.get("paths", {})): the same
    // `paths` object, so `None` (the resolver then reads `scenario_data["paths"]`).
    get_or(&scenario_data, "paths", PyValue::Dict(PyDict::new()))?;
    resolve_paths_in_yaml(&mut scenario_data, None, false).py()?;
    let score_manager = ScoreManager::new(score_weights_path).py()?;
    let context = ExecutionContext::new(logger.clone(), Arc::clone(&score_manager));

    let mut orchestrator = Orchestrator::new(context)?;
    let test_id = get(&scenario_data, "test_id")?;
    score_manager.start_run(test_id.clone(), get(&scenario_data, "test_name")?, PyValue::None).py()?;

    let valid = if schema_check {
        let mut visited = HashSet::new();
        validate_recipe(
            "scenario",
            None,
            file_path,
            &logger,
            &score_manager,
            &test_id,
            &mut visited,
            cpact_schema::RUN_CALLER_FRAMES,
        )?
    } else {
        // --no-schema-check: no schema/map events are recorded, so the Schema
        // and Map score categories show as N/A instead of counting against it.
        // Python reference: cpact/main.py:135
        logger.warning(format!("Schema check disabled (--no-schema-check); not validating {file_path}"));
        true
    };

    if !valid {
        score_manager.end_run(&test_id).py()?;
        return Ok(());
    }

    orchestrator.run(&scenario_data, Some(file_path))?;

    score_manager.end_run(&test_id).py()?;

    let elapsed_time = cpact_engine::pyobj::time() - start_time;
    // Python reference: cpact/main.py:148
    logger.info(format!("\u{2705} Test completed in {} seconds", py_fmt::format_fixed(elapsed_time, 2)));
    logger.info("---------------------- Test Summary -------------------------");

    // Cache singleton instances to avoid repeated lookups
    let test_logger = TestLogger::instance()?;
    let log_dir = test_logger.get_log_dir();
    ResultCollector::new()?;
    let rc = ResultCollector::get_instance()?;
    let rc = rc_lock(&rc);

    rc.print_summary()?;
    rc.dump_results(&py_os_path::join(&log_dir, &["test_results.json"]))?;

    // Historical merging & standardized output. Both filters mutate their input and
    // this block runs after every recipe on the cumulative results, so they work on
    // copies (copy.deepcopy).
    let filtered_current = rc.filter_historical_data(historical_data.unwrap_or(&[]), rc.scenario_output.clone())?;
    rc.dump_custom_scenario_output(
        &py_os_path::join(&log_dir, &["scenario_results.json"]),
        &PyValue::Dict(filtered_current.clone()),
    )?;
    let standardized = rc.filter_map_file(filtered_current)?;
    rc.dump_custom_scenario_output(
        &py_os_path::join(&log_dir, &["standardized_results.json"]),
        &PyValue::Dict(standardized.clone()),
    )?;
    rc.dump_diagnostics(&py_os_path::join(&log_dir, &["diagnostics_result_codes.json"]), &PyValue::Dict(standardized))?;
    rc.print_summary_table()?;
    // Python reference: cpact/main.py:177
    logger.info(format!("\u{23f1}\u{fe0f} Total execution time: {}s\n", py_fmt::format_fixed(elapsed_time, 2)));
    Ok(())
}

/// `get_final_results()`: `False` if any step failed, any scenario was reported FAIL,
/// or any recipe failed schema validation.
/// Python reference: cpact/main.py:181
///
/// # Errors
/// `AttributeError` for a malformed scenario `results` entry; scoring errors.
pub fn get_final_results() -> Result<bool, PyException> {
    ResultCollector::new()?;
    let rc = ResultCollector::get_instance()?;
    let rc = rc_lock(&rc);
    let step_results = rc.get_step_results();

    if step_results.iter().any(|step| is_failed_status(step.get(&StrKey("status")).unwrap_or(&PyValue::None))) {
        return Ok(false);
    }

    for scenario in rc.scenario_output.values() {
        if let PyValue::Dict(d) = scenario {
            // (scenario.get("results") or {}).get("status") == "FAIL"
            let results =
                d.get(&StrKey("results")).filter(|r| r.is_truthy()).cloned().unwrap_or_else(|| PyValue::Dict(PyDict::new()));
            if get(&results, "status")? == s("FAIL") {
                return Ok(false);
            }
        }
    }

    let score_manager = ScoreManager::instance(None).py()?;
    for execution_id in score_manager.all_execution_ids() {
        if let Some(ctx) = score_manager.get_context(&execution_id).py()? {
            let st = ctx.lock();
            if st.schema_exists && !st.schema_passed.is_truthy() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// The metadata filters of the parsed arguments (`getattr(args, name, None)`).
fn filters_of(args: &Namespace) -> Filters<'_> {
    Filters {
        test_id: args.list("test_id"),
        test_name: args.str_opt("test_name"),
        test_group: args.str_opt("test_group"),
        tags: args.list("tags"),
    }
}

/// `a or b` for an optional string argument.
fn or_default(value: Option<&str>, default: impl FnOnce() -> String) -> String {
    match value {
        Some(v) if !v.is_empty() => v.to_owned(),
        // CATCH-ALL: None or "" (falsy).
        _ => default(),
    }
}

/// `json.load(open(path, "r", encoding="utf-8"))` of the connection config: any JSON
/// value (`ConnectionFactory` keeps a non-object one and fails where it is first used,
/// as Python does).
fn load_conn_config(path: &str) -> Result<PyValue, PyException> {
    let text = py_io::read_text(path, Some(Encoding::Utf8)).py()?;
    py_json::loads(&text).py()
}

/// `main()`. Python reference: cpact/main.py:208
///
/// # Errors
/// [`MainExit::SystemExit`] for argparse exits and a failed run (`sys.exit(1)`);
/// [`MainExit::Exception`] for any exception.
pub fn main() -> Result<(), MainExit> {
    let rule = "=".repeat(80);
    print(&[&rule])?;
    print(&[&get_version_info()])?;
    print(&[&rule])?;
    print(&["Starting framework initialization...\n"])?;

    let parser: ArgumentParser = build_parser()?;
    let argv = py_sys::argv();
    let args = parser.parse_args(argv.get(1..).unwrap_or(&[]))?;
    if args.flag("run_scenario_creator") {
        // Decision D6: the PyQt5 scenario recipe creator is excluded from the port.
        return Err(parser.exit(1, Some("--run_scenario_creator: Not implemented for now\n")).into());
    }
    let root = package_root();
    let test_dir = or_default(args.str_opt("test_dir"), || py_os_path::join(&root, &["tests"]));
    if !py_os_path::exists(&test_dir) {
        // Python reference: cpact/main.py:348
        return Err(parser.error(&format!("Test directory does not exist: {test_dir}")).into());
    }

    let workspace = or_default(args.str_opt("workspace"), || py_os_path::join(&root, &["workspace"]));
    let score_weights_path =
        or_default(args.str_opt("score_weights"), || py_os_path::join(&root, &["spec", "input", "score_weights.json"]));
    print(&["test dir", &test_dir])?;
    if !py_os_path::exists(&workspace) {
        py_os::makedirs(&workspace, true)?;
    }

    // Initialize logger and log paths
    match args.str_opt("log_override").filter(|v| !v.is_empty()) {
        Some(log_override) => {
            if py_os_path::exists(log_override) && !py_os_path::isdir(log_override) {
                // Python reference: cpact/main.py:363
                return Err(parser
                    .error(&format!("--log_override path exists but is not a directory: {log_override}"))
                    .into());
            }
            TestLogger::new(Some(log_override), true)?;
        }
        None => {
            TestLogger::new(Some(&py_os_path::join(&workspace, &["logs"])), false)?;
        }
    }
    let logger = TestLogger::instance()?.get_logger();
    let log_dir = TestLogger::instance()?.get_log_dir();
    logger.info(format!("Log directory: {log_dir}"));
    let cwd = py_os_path::getcwd()?;
    let mut root_args: Vec<Option<&str>> = vec![Some(&cwd), Some(&workspace), Some(&test_dir), Some(&log_dir)];
    root_args.extend(args.list("allowed_path").unwrap_or(&[]).iter().map(|p| Some(p.as_str())));
    let roots = configure_allowed_roots(&root_args).map_err(|e| e.to_py_exception())?;
    logger.info(format!("Allowed roots for recipe paths: {}", repr_str_list(&roots)));
    logger.info(format!("Starting test discovery in: {test_dir}"));

    let any_filter = args.flag("test_group") || args.flag("test_id") || args.flag("test_name") || args.flag("tags");
    let listing = args.flag("list_scenarios") || args.flag("list");
    // Initial discovery (no filters) for listing-only flows
    if any_filter && listing {
        logger.info("Note: --list will show all discovered tests without applying filters.");
        let filters = filters_of(&args);
        let all_tests_list = discover_tests(&test_dir, Some(&filters), Some(&logger), None)?;
        if all_tests_list.is_empty() {
            logger.warning("\u{26a0}\u{fe0f} No matching test cases found.");
            return Ok(());
        }
        list_tests(&all_tests_list, Some(&logger))?;
        logger.info(format!("Found {} matching test cases.", all_tests_list.len()));
        return Ok(());
    } else if listing {
        let all_tests_list = discover_tests(&test_dir, None, Some(&logger), None)?;
        if all_tests_list.is_empty() {
            logger.warning("\u{26a0}\u{fe0f} No matching test cases found.");
            return Ok(());
        }
        logger.info(format!("Found {} matching test cases.", all_tests_list.len()));
        list_tests(&all_tests_list, Some(&logger))?;
        return Ok(());
    }

    // Schema check mode (explicit)
    if let Some(schema_check) = args.list("schema_check").filter(|v| !v.is_empty()) {
        let (Some(schema_type), Some(file_or_dir)) = (schema_check.first(), schema_check.get(1)) else {
            // Python reference: cpact/main.py:401
            return Err(parser.error("At least SCHEMA_TYPE and FILE_OR_DIR are required.").into());
        };
        let schema_file = schema_check.get(2..).unwrap_or(&[]);
        validate_schema(schema_type, Some(schema_file), file_or_dir, Some(&logger), cpact_schema::SCHEMA_CHECK_CALLER_FRAMES)?;
        return Ok(());
    }

    // Load connection config if provided
    // conn_config: Dict[str, Any] = {}
    let mut conn_config = PyValue::Dict(PyDict::new());
    if let Some(cc) = args.str_opt("conn_config").filter(|v| !v.is_empty()) {
        if !py_os_path::exists(cc) {
            // Python reference: cpact/main.py:410
            logger.error(format!("\u{274c} Test result: FAIL, Connection config file not found: {cc}"));
            return Ok(());
        }
        conn_config = load_conn_config(cc)?;
    }

    // Optional: discover/test connections
    if args.flag("discover_connections") {
        logger.info("Discovering and testing all connections...");
        let results = discover_and_test_connections(&conn_config, PyNum::Int(30), false)?;
        let field = |k: &str| results.get(&StrKey(k)).map(py_fmt::str).unwrap_or_default();
        logger.info(format!("Discovery results: {}", field("discovery")));
        logger.info(format!("Test results: {}", field("test_results")));
        logger.info(format!("Statistics: {}", field("statistics")));
        if !args.flag("run_with_discover_connections") {
            logger.info("Skipping test execution as --discover_connections was specified.");
            return Ok(());
        }
    }

    // Prepare connection factory for execution phase
    let factory = ConnectionFactory::initialize(Some(&conn_config))?;
    let mut discovery_errors: Vec<String> = Vec::new();
    let run_all = args.flag("run_all_scenarios");
    let filtered = !run_all && any_filter;
    let matched_files = if run_all {
        logger.info("Running all scenarios without filtering.");
        discover_tests(&test_dir, None, Some(&logger), Some(&mut discovery_errors))?
    } else {
        let filters = filters_of(&args);
        discover_tests(&test_dir, Some(&filters), Some(&logger), Some(&mut discovery_errors))?
    };

    // Nothing executed must not PASS; unparseable recipes fail unfiltered runs
    // (with filters an unparseable file cannot be matched, so it is only logged).
    let mut discovery_ok = true;
    if matched_files.is_empty() {
        // Python reference: cpact/main.py:446
        logger.error(format!("No recipes matched under {test_dir}; nothing was executed."));
        discovery_ok = false;
    }
    if !discovery_errors.is_empty() {
        // Python reference: cpact/main.py:449
        let message = format!(
            "{} recipe file(s) under {test_dir} could not be parsed: {}",
            discovery_errors.len(),
            discovery_errors.join(", ")
        );
        if filtered {
            logger.warning(message);
        } else {
            logger.error(message);
            discovery_ok = false;
        }
    }

    print(&["Matched Files are: ", &repr_str_list(&matched_files)])?;
    let historical_data = args.list("historical_data");
    let schema_check = args.flag("run_with_schema_check");
    for file_path in &matched_files {
        // Python reference: cpact/main.py:461 (typo kept)
        print(&["Runnig File: ", file_path])?;
        run_test(file_path, &workspace, Some(&logger), historical_data, Some(&score_weights_path), schema_check)?;
    }
    let score_result = ScorePrinter::new(None, Some(logger.clone())).py()?;
    score_result.print_framework_report().py()?;
    factory.close_all_connections();
    logger.info("Test execution completed.");
    let result = get_final_results()? && discovery_ok;
    logger.info(format!("Final Test Result: {}", if result { "PASS" } else { "FAIL" }));
    if !result {
        py_logging::shutdown()?;
        return Err(MainExit::SystemExit(1));
    }
    py_logging::shutdown()?;
    Ok(())
}
