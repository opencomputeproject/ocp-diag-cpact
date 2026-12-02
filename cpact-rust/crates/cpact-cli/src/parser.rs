// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPACT's command-line parser: the `argparse.ArgumentParser` that `cpact/main.py` `main()`
//! builds, option by option, in declaration order (help texts byte-for-byte).
//!
//! Python reference: `cpact/main.py:214-329`. The program name is `main.py` (decision D2:
//! Python's `prog` is `os.path.basename(sys.argv[0])`).

use crate::argparse::{ActionName, ArgValue, ArgumentParser, Kwargs, Nargs, TypeFunc};
use cpact_pyshim::py_exception::PyException;

/// `prog` of CPACT's parser (D2).
pub const PROG: &str = "main.py";

/// The parser `cpact/main.py` `main()` builds before `parser.parse_args()`.
///
/// # Errors
/// The exception `add_argument` raises for an invalid declaration (none for these).
pub fn build_parser() -> Result<ArgumentParser, PyException> {
    // Python reference: cpact/main.py:214
    let mut parser = ArgumentParser::new(PROG, Some("YAML-Based Test Executor"));
    // Python reference: cpact/main.py:215-217
    parser.add_argument(
        &["--test_dir"],
        Kwargs::new().type_func(TypeFunc::Str).required(false).help("Path to the root tests directory"),
    )?;
    // Python reference: cpact/main.py:218-220
    parser.add_argument(
        &["--score_weights"],
        Kwargs::new().type_func(TypeFunc::Str).required(false).help("Path to the score weights file"),
    )?;
    // Python reference: cpact/main.py:221-232
    parser.add_argument(
        &["--allowed_path"],
        Kwargs::new().action(ActionName::Append).default(ArgValue::List(Vec::new())).metavar("DIR").help(concat!(
            "Extra folder that recipe paths (log_analysis_path, expected_output_path, ",
            "scenario_path, map_file) may point into. Repeatable. The working directory, ",
            "--workspace, --test_dir, the log folder and each recipe's own folder are ",
            "always allowed."
        )),
    )?;
    // Python reference: cpact/main.py:233-238
    parser.add_argument(
        &["--workspace"],
        Kwargs::new().type_func(TypeFunc::Str).required(false).help("Directory for logs, JSON, and results"),
    )?;
    // Python reference: cpact/main.py:239-249
    parser.add_argument(
        &["--log_override"],
        Kwargs::new().type_func(TypeFunc::Str).required(false).metavar("LOG_DIR").help(concat!(
            "Manual override for the output log folder. Logs and results are written ",
            "directly into LOG_DIR (no timestamped test_run_<timestamp> sub-folder). ",
            "The folder is reused if it already exists, otherwise it is created."
        )),
    )?;
    // Python reference: cpact/main.py:250
    parser.add_argument(&["--test_id"], Kwargs::new().nargs(Nargs::OneOrMore).help("Filter by test_id"))?;
    // Python reference: cpact/main.py:251
    parser.add_argument(&["--test_name"], Kwargs::new().type_func(TypeFunc::Str).help("Filter by test_name"))?;
    // Python reference: cpact/main.py:252
    parser.add_argument(&["--test_group"], Kwargs::new().type_func(TypeFunc::Str).help("Filter by test_group"))?;
    // Python reference: cpact/main.py:253
    parser.add_argument(&["--tags"], Kwargs::new().nargs(Nargs::OneOrMore).help("Filter by tags"))?;
    // Python reference: cpact/main.py:254-256
    parser.add_argument(
        &["--conn_config", "-cc"],
        Kwargs::new().type_func(TypeFunc::Str).help("Path to the connection config file"),
    )?;
    // Python reference: cpact/main.py:257-262
    parser.add_argument(
        &["--list", "-l"],
        Kwargs::new().action(ActionName::StoreTrue).help("List all available tests without running them"),
    )?;
    // Python reference: cpact/main.py:264-269
    parser.add_argument(
        &["--run_scenario_creator", "-rsc"],
        Kwargs::new().action(ActionName::StoreTrue).help("Open scenario creator window"),
    )?;
    // Python reference: cpact/main.py:271-276
    parser.add_argument(
        &["--discover_connections", "-dc"],
        Kwargs::new().action(ActionName::StoreTrue).help("List all available connections without running tests"),
    )?;
    // Python reference: cpact/main.py:277-282
    parser.add_argument(
        &["--list_scenarios_with_connections", "-lsc"],
        Kwargs::new().action(ActionName::StoreTrue).help("List all scenarios with connections without running tests"),
    )?;
    // Python reference: cpact/main.py:283-288
    parser.add_argument(
        &["--list_scenarios", "-ls"],
        Kwargs::new().action(ActionName::StoreTrue).help("List all scenarios without running tests"),
    )?;
    // Python reference: cpact/main.py:289-295
    parser.add_argument(
        &["--run_with_discover_connections", "-rdc"],
        Kwargs::new()
            .default(ArgValue::Bool(false))
            .action(ActionName::StoreTrue)
            .help("Discover and test all connections before running tests"),
    )?;
    // Python reference: cpact/main.py:296-305
    parser.add_argument(
        &["--schema_check"],
        Kwargs::new().nargs(Nargs::OneOrMore).help(concat!(
            "Arguments: SCHEMA_TYPE FILE_OR_DIR [SCHEMA_FILE]\n",
            "SCHEMA_TYPE: config or scenario\n",
            "FILE_OR_DIR: Path to file or directory\n",
            "SCHEMA_FILE: Optional path to schema file (uses default if omitted)"
        )),
    )?;
    // Python reference: cpact/main.py:306-311
    parser.add_argument(
        &["--run_with_schema_check"],
        Kwargs::new().dest("run_with_schema_check").action(ActionName::StoreTrue).help("Enable schema check"),
    )?;
    // Python reference: cpact/main.py:312-317
    parser.add_argument(
        &["--no-schema-check"],
        Kwargs::new().dest("run_with_schema_check").action(ActionName::StoreFalse).help("Disable schema check"),
    )?;
    // Python reference: cpact/main.py:318-322
    parser.add_argument(
        &["--historical_data"],
        Kwargs::new().nargs(Nargs::OneOrMore).help("List of previously ran output files for calculating result."),
    )?;
    // Python reference: cpact/main.py:323-328
    parser.add_argument(
        &["--run_all_scenarios", "-ras"],
        Kwargs::new().action(ActionName::StoreTrue).help("Run all scenarios without filtering"),
    )?;
    // Python reference: cpact/main.py:329
    parser.set_defaults("run_with_schema_check", ArgValue::Bool(true));
    Ok(parser)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_namespace() {
        let parser = build_parser().unwrap();
        let ns = parser.parse_args(&[]).unwrap();
        assert!(ns.flag("run_with_schema_check"));
        assert_eq!(ns.list("allowed_path"), Some(&[][..]));
        assert_eq!(ns.str_opt("test_dir"), None);
        let ns = parser.parse_args(&["-cc".to_owned(), "c.json".to_owned(), "--no-schema-check".to_owned()]).unwrap();
        assert_eq!(ns.str_opt("conn_config"), Some("c.json"));
        assert!(!ns.flag("run_with_schema_check"));
    }
}
