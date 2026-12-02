// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/utils/schema_report.py`.
//!
//! `ValidationReportFormatter` has no caller in CPACT (`SchemaReporter` replaced it); it
//! is translated for completeness.

use cpact_pylibs::tabulate::{self, Headers, Options, TableFmt, textwrap};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_pyshim::{py_fmt, py_os_path};
use cpact_results::result_builder::{self, ResultCollector};
use cpact_utils::logger_utils::TestLogger;

use cpact_pyshim::py_exception::ToPyException as _;
use crate::reports::schema_reports::with_file;

/// `wrap_text`'s default width.
pub const DEFAULT_WRAP_WIDTH: i64 = 30;

/// `ValidationReportFormatter` (static/class methods only).
#[derive(Debug, Clone, Copy, Default)]
pub struct ValidationReportFormatter;

impl ValidationReportFormatter {
    /// `wrap_text(text, width=30)`: `""` for `None`, else `textwrap.wrap(str(text),
    /// width)` joined with newlines.
    ///
    /// # Errors
    /// `ValueError` from `textwrap` for a width below 1 with text to wrap.
    pub fn wrap_text(text: &PyValue, width: i64) -> Result<String, PyException> {
        if matches!(text, PyValue::None) {
            return Ok(String::new());
        }

        Ok(textwrap::wrap(&py_fmt::str(text), width).map_err(|e| e.to_py_exception())?.join("\n"))
    }

    /// `print_validation_report(report, logger)`: the report rows as one `grid` table in
    /// the log and, without ANSI codes, in `schema_validation_report.txt`.
    ///
    /// # Errors
    /// `textwrap`/`tabulate` failures, `OSError` writing the file (the text written
    /// before a failure stays in it), and what `TestLogger()`/`ResultCollector()` raise on
    /// first use.
    pub fn print_validation_report(report: &[Vec<PyDict>], logger: &Logger) -> Result<(), PyException> {
        if report.is_empty() {
            logger.info("No issues found.");
            return Ok(());
        }

        let mut all_rows: Vec<PyValue> = Vec::new();

        for section in report {
            let mut first = true;

            for row in section {
                let mut r = row.clone();

                for value in r.values_mut() {
                    *value = PyValue::Str(Self::wrap_text(value, DEFAULT_WRAP_WIDTH)?);
                }

                if let Some(status) = r.get(&PyKey::str("Status")).cloned() {
                    let rc = ResultCollector::get_instance()?;
                    let colored = result_builder::lock(&rc).color_severity(&status);
                    r.insert(PyKey::str("Status"), colored);
                }

                if !first {
                    r.insert(PyKey::str("Category"), PyValue::Str(String::new()));
                    // Python reference: cpact/schema_checker/utils/schema_report.py:150 ("Colateral" as spelled)
                    r.insert(PyKey::str("Colateral"), PyValue::Str(String::new()));
                }

                first = false;
                all_rows.push(PyValue::Dict(r));
            }
        }

        let table_lines = tabulate::tabulate(&all_rows, &Headers::Keys, &Options::new(TableFmt::Grid))
            .map_err(|e| e.to_py_exception())?;

        let banner = "=".repeat(64);
        // Python reference: cpact/schema_checker/utils/schema_report.py:160
        logger.info(format!("\n{banner}\n                    VALIDATION REPORT\n{banner}\n{table_lines}\n{banner}\n"));

        let log_path = py_os_path::join(&TestLogger::instance()?.get_log_dir(), &["schema_validation_report.txt"]);

        with_file(&log_path, |f| {
            f.push_str("VALIDATION REPORT\n");
            f.push_str(&format!("{}\n", "=".repeat(80)));
            let cleaned = ResultCollector::new()?.clean_ansi(&PyValue::Str(table_lines))?;
            f.push_str(&py_fmt::str(&cleaned));
            f.push_str(&format!("\n{}", "=".repeat(80)));
            Ok(())
        })
    }
}
