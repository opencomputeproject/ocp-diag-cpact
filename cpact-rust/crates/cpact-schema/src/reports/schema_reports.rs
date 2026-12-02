// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/reports/schema_reports.py`.

use std::sync::LazyLock;

use cpact_pylibs::tabulate::{self, Headers, Options, TableFmt, textwrap};
use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::py_io::{self, Encoding};
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_re::{self, Flags, ReError, Regex, re_exception};
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_pyshim::{py_fmt, py_json, py_os_path, py_str};
use cpact_utils::logger_utils::TestLogger;

use crate::models::validation_result::{ValidationEntry, ValidationResult};

/// `SchemaReporter.ANSI_ESCAPE`'s pattern.
// Python reference: cpact/schema_checker/reports/schema_reports.py:77
pub const ANSI_ESCAPE: &str = r"\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])";

static ANSI_ESCAPE_RE: LazyLock<Result<Regex, ReError>> = LazyLock::new(|| py_re::compile(ANSI_ESCAPE, Flags::NONE));

/// `save()`'s default file name.
pub const DEFAULT_TXT_FILENAME: &str = "schema_validation_report.txt";
/// `save_json()`'s default file name.
pub const DEFAULT_JSON_FILENAME: &str = "schema_validation_report.json";
/// `_wrap_text`'s default width.
pub const DEFAULT_WRAP_WIDTH: i64 = 40;

/// `"SCHEMA VALIDATION REPORT"`.
// Python reference: cpact/schema_checker/reports/schema_reports.py:107, :146
const TITLE: &str = "SCHEMA VALIDATION REPORT";

/// `open(path, "w", encoding="utf-8")` (creates/truncates the file).
pub(crate) fn open_for_write(path: &str) -> Result<(), PyException> {
    write_utf8(path, "")
}

/// Writes `text` (text mode, UTF-8) to `path`, replacing it.
pub(crate) fn write_utf8(path: &str, text: &str) -> Result<(), PyException> {
    py_io::write_text(path, text, Some(Encoding::Utf8), false).map_err(|e| e.to_py_exception())
}

/// The body of a `with open(path, "w") as fp:` block: `body` appends what it writes to
/// the buffer; whatever was written before an exception stays in the file (Python closes
/// and flushes the file on the way out).
pub(crate) fn with_file(
    path: &str,
    body: impl FnOnce(&mut String) -> Result<(), PyException>,
) -> Result<(), PyException> {
    open_for_write(path)?;
    let mut out = String::new();
    let result = body(&mut out);
    if !out.is_empty() {
        write_utf8(path, &out)?;
    }
    result
}

/// `SchemaReporter`: presents validation results on the console (log) and in files.
#[derive(Debug, Clone)]
pub struct SchemaReporter {
    /// `self.logger`
    pub logger: Logger,
}

impl SchemaReporter {
    /// `SchemaReporter(logger=None)`: `logger or TestLogger().get_logger()`.
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(logger: Option<Logger>) -> Result<Self, PyException> {
        let logger = match logger {
            Some(l) => l,
            None => TestLogger::instance()?.get_logger(),
        };
        Ok(Self { logger })
    }

    /// `publish(result)`: `print`, `save`, `save_json`.
    ///
    /// # Errors
    /// What those raise.
    pub fn publish(&self, result: &ValidationResult) -> Result<(), PyException> {
        self.print(result)?;

        self.save(result, DEFAULT_TXT_FILENAME)?;

        self.save_json(result, DEFAULT_JSON_FILENAME)
    }

    /// `print(result)`: the report through the logger.
    ///
    /// # Errors
    /// A table-building failure (`tabulate`/`textwrap`), after the lines logged so far.
    pub fn print(&self, result: &ValidationResult) -> Result<(), PyException> {
        if result.results.is_empty() {
            self.logger.info("No validation results.");
            return Ok(());
        }

        let rule = "=".repeat(80);
        self.logger.info(format!("\n{rule}\n{}\n{rule}", py_str::center(TITLE, 80)));

        for validation in &result.results {
            self.logger.info(format!("\nRecipe         : {}", py_fmt::str(&validation.recipe_name)));
            self.logger.info(format!("Config         : {}", py_fmt::str(&validation.config_name)));
            self.logger.info(format!("Map File       : {}", py_fmt::str(&validation.map_file)));
            self.logger.info(format!("Schema Version : {}", py_fmt::str(&validation.schema_version)));
            self.logger.info(format!("Passed         : {}", py_bool(validation.passed())));

            let table = self.build_table(&validation.entries)?;

            self.logger.info(table);
        }

        self.logger.info(rule);
        Ok(())
    }

    /// `save(result, filename="schema_validation_report.txt")`: the report without ANSI
    /// codes in the log folder (nothing for an empty result).
    ///
    /// # Errors
    /// `OSError` opening the file; a table-building failure (the text written before it
    /// stays in the file).
    pub fn save(&self, result: &ValidationResult, filename: &str) -> Result<(), PyException> {
        if result.results.is_empty() {
            return Ok(());
        }

        let path = py_os_path::join(&TestLogger::instance()?.get_log_dir(), &[filename]);

        with_file(&path, |fp| {
            let rule = "=".repeat(80);
            fp.push_str(&format!("{rule}\n"));
            fp.push_str(&format!("{TITLE}\n"));
            fp.push_str(&format!("{rule}\n\n"));

            for validation in &result.results {
                fp.push_str(&format!("Recipe         : {}\n", py_fmt::str(&validation.recipe_name)));
                fp.push_str(&format!("Config         : {}\n", py_fmt::str(&validation.config_name)));
                fp.push_str(&format!("Map File       : {}\n", py_fmt::str(&validation.map_file)));
                fp.push_str(&format!("Schema Version : {}\n", py_fmt::str(&validation.schema_version)));
                fp.push_str(&format!("Passed         : {}\n\n", py_bool(validation.passed())));

                let table = self.build_table(&validation.entries)?;

                fp.push_str(&Self::strip_ansi(&table)?);

                fp.push('\n');
                fp.push_str(&"-".repeat(80));
                fp.push_str("\n\n");
            }
            Ok(())
        })
    }

    /// `save_json(result, filename="schema_validation_report.json")`:
    /// `json.dump(asdict(result), fp, indent=4)` in the log folder.
    ///
    /// # Errors
    /// `OSError` opening the file; `TypeError` for a value JSON cannot encode (a date
    /// read from the recipe), after the text encoded before it.
    pub fn save_json(&self, result: &ValidationResult, filename: &str) -> Result<(), PyException> {
        let path = py_os_path::join(&TestLogger::instance()?.get_log_dir(), &[filename]);

        with_file(&path, |fp| {
            let (text, err) = py_json::dump_indent_partial(&result.to_py_value(), 4);
            fp.push_str(&text);
            err.map_or(Ok(()), |e| Err(e.to_py_exception()))
        })
    }

    /// `_build_table(entries)`: a `grid` table of the entries (status colored, message
    /// and path wrapped at 40 columns).
    ///
    /// # Errors
    /// What `textwrap`/`tabulate` raise.
    pub fn build_table(&self, entries: &[ValidationEntry]) -> Result<String, PyException> {
        if entries.is_empty() {
            return Ok("No validation messages.".to_owned());
        }

        let mut rows = Vec::with_capacity(entries.len());

        for entry in entries {
            let s = |x: String| PyValue::Str(x);
            let mut row = PyDict::new();
            row.insert(PyKey::str("Category"), s(entry.category.clone()));
            row.insert(PyKey::str("Collateral"), s(entry.collateral.clone()));
            row.insert(PyKey::str("Status"), s(Self::color_status(&entry.status)));
            row.insert(PyKey::str("Message"), s(Self::wrap_text(&s(entry.message.clone()), DEFAULT_WRAP_WIDTH)?));
            row.insert(PyKey::str("Path"), s(Self::wrap_text(&s(entry.path.clone()), DEFAULT_WRAP_WIDTH)?));
            row.insert(PyKey::str("Line"), s(entry.line.clone()));
            rows.push(PyValue::Dict(row));
        }

        tabulate::tabulate(&rows, &Headers::Keys, &Options::new(TableFmt::Grid)).map_err(|e| e.to_py_exception())
    }

    /// `_wrap_text(text, width=40)`: `""` for `None`, else `textwrap.wrap(str(text),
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

    /// `_strip_ansi(text)`: `ANSI_ESCAPE.sub("", text)`.
    ///
    /// # Errors
    /// Only a regex engine limit.
    pub fn strip_ansi(text: &str) -> Result<String, PyException> {
        let re = ANSI_ESCAPE_RE.as_ref().map_err(re_exception)?;
        re.sub("", text, 0).map_err(|e| re_exception(&e))
    }

    /// `_color_status(status)`: the status wrapped in an ANSI color (none for unknown
    /// statuses) and a reset code.
    #[must_use]
    pub fn color_status(status: &str) -> String {
        // Python reference: cpact/schema_checker/reports/schema_reports.py:237
        let color = match status {
            "SUCCESS" => "\x1b[92m",
            "WARNING" => "\x1b[93m",
            "ERROR" | "FAIL" => "\x1b[91m",
            // CATCH-ALL: colors.get(status, '')
            _ => "",
        };

        let reset = "\x1b[0m";

        format!("{color}{status}{reset}")
    }
}

/// `str(bool)`.
fn py_bool(b: bool) -> &'static str {
    if b { "True" } else { "False" }
}
