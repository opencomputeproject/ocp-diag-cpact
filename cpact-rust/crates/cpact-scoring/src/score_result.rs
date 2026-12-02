// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of `cpact/scoring/score_result.py`: the presentation layer of the scoring
//! framework — [`ScorePrinter`] (console summary/detailed reports through the CPACT
//! logger, and a `rich` score card), [`TreeRenderer`] (box-drawing execution trees) and
//! [`ReportGenerator`] (JSON / Markdown / HTML snapshots).
//!
//! CPACT calls `ScorePrinter(logger=logger).print_framework_report()` once, at the end of
//! `cpact/main.py`; the logger is `TestLogger().get_logger()` (a stdlib `logging.Logger`,
//! here a [`Logger`]). Everything else has no caller in CPACT but is translated whole.
//!
//! Python's `_private` helpers are `pub` here (Python does not enforce privacy, and the
//! differential test calls them directly); their names drop the leading underscore.
//!
//! Exceptions: [`ScoreResultError`] carries the `ScoreManager` errors as
//! [`ScoringError`] and every other Python exception (`AttributeError` of a `None`
//! logger, `KeyError` of an unknown execution, `tabulate`/`rich`/`json` errors,
//! `datetime.fromtimestamp` errors, stream errors) as a [`PyException`].
//!
//! Recursion: `TreeRenderer._render_children` and `ReportGenerator.build_snapshot`
//! recurse once per tree level and raise `RecursionError` on a cyclic tree (a context
//! that is its own ancestor). The Rust versions stop at a fixed depth with the same
//! exception; for an acyclic tree deeper than that the exact level at which Python raises
//! differs (its limit counts every frame).
//!
//! Console: `rich.Console` reads `sys.stdout`'s encoding, `isatty()` and size whenever
//! it prints; `cpact_pylibs::rich::Console` holds them as detected at construction. The
//! two agree unless `sys.stdout` is replaced by a stream with other properties between
//! `ScorePrinter()` and `pretty_print` (CPACT never does; colorama's wrapper proxies them).

use crate::error::ScoringError;
use crate::score_manager::ScoreManager;
use crate::score_models::{CategoryScore, Event, EventType, ScoreContext, ScoreResult};
use crate::utils::score_utils::ReportColor;
use cpact_pylibs::rich::{
    BoxKind, ColumnOptions, Console, ConsoleEnvironment, ENCODE_ERROR_HINT, Justify, Output, RichError, Table,
};
use cpact_pylibs::tabulate::{self, Align, Headers, Options as TabulateOptions, TableFmt, TabulateError};
use cpact_pyshim::py_builtins::count_to_float;
use cpact_pyshim::py_datetime::datetime_fromtimestamp;
use cpact_pyshim::py_env::{EnvSource, OsEnv};
use cpact_pyshim::py_exception::{PyException, ToPyException};
use cpact_pyshim::py_fmt::{format_fixed, repr, round, str as py_str, str_repr};
use cpact_pyshim::py_json::{self, DumpOptions, EncodeError};
use cpact_pyshim::py_logging::{Level, Logger};
use cpact_pyshim::py_sys::{self, StreamError};
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use indexmap::IndexMap;
use std::io::IsTerminal as _;
use std::sync::Arc;

/// The `RecursionError` text the oracle raises for a cyclic tree (both recursions).
const RECURSION_MESSAGE: &str = "maximum recursion depth exceeded while calling a Python object";

/// Depth at which `_render_children` raises `RecursionError` (one Python frame per level
/// plus transient calls; `sys.getrecursionlimit()` is 1000).
const RENDER_DEPTH_LIMIT: usize = 990;

/// Depth at which `build_snapshot` raises `RecursionError` (two Python frames per level:
/// `build_snapshot` and its list comprehension).
const SNAPSHOT_DEPTH_LIMIT: usize = 495;

/// The exceptions `score_result.py` raises or lets escape. `Display` is `str(exc)`.
#[derive(Debug, thiserror::Error)]
pub enum ScoreResultError {
    /// An exception raised by `ScoreManager` (`KeyError`, `TypeError`, config errors).
    #[error(transparent)]
    Scoring(#[from] ScoringError),
    /// Any other Python exception.
    #[error(transparent)]
    Py(#[from] PyException),
}

impl ScoreResultError {
    /// The exception type as Python's traceback prints it.
    #[must_use]
    pub fn python_type(&self) -> String {
        match self {
            Self::Scoring(e) => e.python_type().to_owned(),
            Self::Py(e) => e.python_type(),
        }
    }
}

impl ToPyException for ScoreResultError {
    fn to_py_exception(&self) -> PyException {
        match self {
            Self::Scoring(e) => e.to_py_exception(),
            Self::Py(e) => e.clone(),
        }
    }
}

impl From<TabulateError> for ScoreResultError {
    fn from(e: TabulateError) -> Self {
        Self::Py(PyException::builtin(e.python_type, e.message))
    }
}

impl From<RichError> for ScoreResultError {
    fn from(e: RichError) -> Self {
        Self::Py(PyException::new(e.module.unwrap_or("builtins"), e.python_type, e.message))
    }
}

impl From<StreamError> for ScoreResultError {
    fn from(e: StreamError) -> Self {
        Self::Py(PyException::from(e))
    }
}

impl From<EncodeError> for ScoreResultError {
    fn from(e: EncodeError) -> Self {
        let ty = match e {
            EncodeError::Type(_) => "TypeError",
            EncodeError::Value(_) => "ValueError",
            EncodeError::Recursion => "RecursionError",
        };
        Self::Py(PyException::builtin(ty, e.to_string()))
    }
}

/// `AttributeError: 'NoneType' object has no attribute '<attr>'`.
fn none_attribute(attr: &str) -> ScoreResultError {
    ScoreResultError::Py(PyException::builtin("AttributeError", format!("'NoneType' object has no attribute '{attr}'")))
}

/// `KeyError(f"Unknown execution_id: {execution_id!r}")`; `str(KeyError(msg))` is
/// `repr(msg)`.
fn unknown_execution(execution_id: &PyValue) -> ScoreResultError {
    // Python reference: cpact/scoring/score_result.py:612, :684
    ScoreResultError::Py(PyException::builtin(
        "KeyError",
        str_repr(&format!("Unknown execution_id: {}", repr(execution_id))),
    ))
}

fn recursion_error() -> ScoreResultError {
    ScoreResultError::Py(PyException::builtin("RecursionError", RECURSION_MESSAGE))
}

/// `bool(x)` of a float (NaN is true).
fn float_truthy(x: f64) -> bool {
    x != 0.0
}

/// `enumerate(..., start=1)` index as a Python `int`.
fn one_based(index: usize) -> PyValue {
    PyValue::Int(i64::try_from(index).unwrap_or(i64::MAX).saturating_add(1))
}

fn s(text: impl Into<String>) -> PyValue {
    PyValue::Str(text.into())
}

/// `tabulate(rows, headers=headers, tablefmt="fancy_grid", ...)`.
fn fancy_grid(rows: &[PyValue], headers: &[&str], stralign: Align, numalign: Align) -> Result<String, ScoreResultError> {
    let mut options = TabulateOptions::new(TableFmt::FancyGrid);
    options.stralign = stralign;
    options.numalign = numalign;
    Ok(tabulate::tabulate(rows, &Headers::strs(headers), &options)?)
}

/// `html.escape(s)` (`quote=True`) of a value Python passes unchecked: a non-`str`
/// fails in its `s.replace("&", "&amp;")` call.
fn html_escape(v: &PyValue) -> Result<String, ScoreResultError> {
    match v {
        PyValue::Str(text) => Ok(html_escape_str(text)),
        // `date.replace("&", "&amp;")` / `datetime.replace(...)`: the year argument.
        PyValue::Date(_) | PyValue::DateTime(_) => Err(ScoreResultError::Py(PyException::builtin(
            "TypeError",
            "'str' object cannot be interpreted as an integer",
        ))),
        // CATCH-ALL: every other type has no `replace` attribute.
        _ => Err(ScoreResultError::Py(PyException::builtin(
            "AttributeError",
            format!("'{}' object has no attribute 'replace'", v.tp_name()),
        ))),
    }
}

/// `html.escape(s)` for a `str`.
fn html_escape_str(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}

// ===========================================================================
// ScorePrinter
// ===========================================================================

/// `Console()` with every argument at its default: the environment and the probes of
/// `sys.stdout` rich makes at construction.
///
/// UNVERIFIED: `os.get_terminal_size` and `GetConsoleMode` need OS calls this crate
/// cannot make; like `cpact_pylibs::colorama::StdConsole`, a Windows console is assumed
/// to support VT processing (Windows 10+) and the terminal size is reported unknown
/// (width 80 unless `COLUMNS` is set). Output on a pipe or file is exact.
fn default_console() -> Console {
    let env = OsEnv;
    let vars = ["COLUMNS", "LINES", "FORCE_COLOR", "NO_COLOR", "TERM", "COLORTERM"]
        .iter()
        .filter_map(|k| env.get(k).map(|v| ((*k).to_owned(), v)))
        .collect();
    let windows = cfg!(windows);
    let vt = windows && std::io::stdout().is_terminal();
    Console::from_environment(&ConsoleEnvironment {
        windows,
        env: vars,
        stdout_isatty: py_sys::stdout().isatty(),
        terminal_size: None,
        windows_vt: vt,
        windows_truecolor: vt,
        stdout_encoding: py_sys::dunder_stdout().encoding().to_owned(),
    })
}

/// `class ScorePrinter`: renders scoring results and category breakdowns.
// Python reference: cpact/scoring/score_result.py:81
#[derive(Debug, Clone)]
pub struct ScorePrinter {
    /// `self.manager`: the `ScoreManager` singleton.
    pub manager: Arc<ScoreManager>,
    /// `self.console`; it writes to `sys.stdout` at print time.
    pub console: Console,
    /// `self.logger` (`None` makes every logging method raise `AttributeError`).
    pub logger: Option<Logger>,
}

impl ScorePrinter {
    /// `_build_event_table`'s default `item_key`.
    pub const DEFAULT_ITEM_KEY: &'static str = "name";
    /// `_build_event_table`'s default `empty_message`.
    pub const DEFAULT_EMPTY_MESSAGE: &'static str = "No data available";

    /// `ScorePrinter(console=None, logger=None)`.
    ///
    /// # Errors
    /// What `ScoreManager()` raises when it loads the configuration.
    pub fn new(console: Option<Console>, logger: Option<Logger>) -> Result<Self, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:99
        let manager = ScoreManager::new(None)?;
        let console = match console {
            Some(c) => c,
            None => default_console(),
        };
        Ok(Self { manager, console, logger })
    }

    /// `self.logger` for a `self.logger.info(...)` call.
    fn logger(&self) -> Result<&Logger, ScoreResultError> {
        self.logger.as_ref().ok_or_else(|| none_attribute("info"))
    }

    /// `_colored_status(status)`.
    #[must_use]
    pub fn colored_status(&self, status: &str) -> String {
        // Python reference: cpact/scoring/score_result.py:105
        match status {
            "PASS" => "\x1b[92mPASS\x1b[0m".to_owned(),
            "FAIL" => "\x1b[91mFAIL\x1b[0m".to_owned(),
            "PARTIAL" => "\x1b[93mPARTIAL\x1b[0m".to_owned(),
            other => other.to_owned(),
        }
    }

    /// `print_summary(include_nested=True)`: the per-recipe table and the statistics
    /// table, each logged at INFO as `"\n%s"`.
    ///
    /// # Errors
    /// `ScoreManager` errors; `AttributeError` when the logger is `None` (after the first
    /// table is built) or a context vanished; `tabulate` errors.
    pub fn print_summary(&self, include_nested: bool) -> Result<(), ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:118
        let results = if include_nested { self.manager.get_all_results()? } else { self.manager.get_root_results()? };

        let mut rows: Vec<PyValue> = Vec::new();

        let mut total_score = 0.0_f64;
        let mut total_duration = 0.0_f64;

        let mut highest = 0.0_f64;
        let mut lowest = 100.0_f64;

        let mut passed: i64 = 0;
        let mut failed: i64 = 0;
        let mut partial: i64 = 0;
        let mut not_executed: i64 = 0;

        for (index, result) in results.iter().enumerate() {
            let ctx = self.manager.get_context(&result.execution_id)?;

            let mut schema = "N/A";
            let mut map_status = "N/A";

            for cat in &result.categories {
                if cat.name == "Schema" {
                    schema = &cat.status;
                } else if cat.name == "Map" {
                    map_status = &cat.status;
                }
            }

            let score = result.final_score;

            // `ctx.schema_exists` on `None`.
            let ctx = ctx.ok_or_else(|| none_attribute("schema_exists"))?;
            let st = ctx.lock();

            // Determine recipe status (branch order as in Python).
            #[expect(clippy::if_same_then_else, reason = "Python's elif chain kept branch for branch")]
            let status = if st.schema_exists && !st.schema_passed.is_truthy() {
                "FAIL"
            } else if st.map_exists && !st.map_passed.is_truthy() {
                "FAIL"
            } else if st.total_steps == 0 {
                "NOT EXECUTED"
            } else if st.failed_steps > 0 {
                "FAIL"
            } else if st.passed_steps == st.total_steps {
                "PASS"
            } else {
                "PARTIAL"
            };

            match status {
                "PASS" => passed = passed.saturating_add(1),
                "FAIL" => failed = failed.saturating_add(1),
                "PARTIAL" => partial = partial.saturating_add(1),
                "NOT EXECUTED" => not_executed = not_executed.saturating_add(1),
                // CATCH-ALL: `status` is one of the four literals above.
                _ => {}
            }

            let mut duration = 0.0_f64;

            if let (Some(start), Some(end)) = (st.start_time, st.end_time)
                && float_truthy(start)
                && float_truthy(end)
            {
                duration = end - start;
            }

            total_duration += duration;
            total_score += score;

            // `max(highest, score)` / `min(lowest, score)` keep the first argument unless
            // the second compares greater / less. Only the commented-out rows used them.
            if score > highest {
                highest = score;
            }
            if score < lowest {
                lowest = score;
            }

            rows.push(PyValue::List(vec![
                one_based(index),
                result.recipe_name.clone(),
                result.execution_id.clone(),
                s(ReportColor::status(schema)),
                s(ReportColor::status(map_status)),
                s(format!("{}/{}", st.passed_steps, st.total_steps)),
                s(ReportColor::score(score)),
                s(ReportColor::status(status)),
                s(format!("{}s", format_fixed(duration, 2))),
            ]));
        }
        let _ = (highest, lowest);

        // Python reference: cpact/scoring/score_result.py:214
        let table = fancy_grid(
            &rows,
            &["#", "Recipe", "Execution ID", "Schema", "Map", "Steps", "Score", "Status", "Duration"],
            Align::Left,
            Align::Center,
        )?;

        self.logger()?.log_args(Level::Info, "\n%s", &[s(table)]);

        // `total_score / len(results) if results else 0`: the int `0` prints as `0.00`.
        let avg = if results.is_empty() { 0.0 } else { total_score / count_to_float(results.len()) };

        // Python reference: cpact/scoring/score_result.py:235
        let stats_rows = vec![
            PyValue::List(vec![s("Recipes Executed"), PyValue::Int(i64::try_from(results.len()).unwrap_or(i64::MAX))]),
            PyValue::List(vec![s("Passed"), s(ReportColor::status(&format!("PASS ({passed})")))]),
            PyValue::List(vec![s("Failed"), s(ReportColor::status(&format!("FAIL ({failed})")))]),
            PyValue::List(vec![s("Partial"), s(ReportColor::status(&format!("PARTIAL ({partial})")))]),
            PyValue::List(vec![s("Not Executed"), s(ReportColor::status(&format!("NOT EXECUTED ({not_executed})")))]),
            PyValue::List(vec![s("Average Score"), s(ReportColor::score(avg))]),
            // ["Highest Score", ReportColor.score(highest)],
            // ["Lowest Score", ReportColor.score(lowest)],
            PyValue::List(vec![s("Total Duration"), s(format!("{}s", format_fixed(total_duration, 2)))]),
        ];

        let stats_table = fancy_grid(&stats_rows, &["Metric", "Value"], Align::Left, Align::Default)?;

        self.logger()?.log_args(Level::Info, "\n%s", &[s(stats_table)]);
        Ok(())
    }

    /// `build_table(execution_id)`: the category score table (not printed).
    ///
    /// # Errors
    /// `KeyError`/`TypeError` from `ScoreManager.calculate`.
    pub fn build_table(&self, execution_id: &PyValue) -> Result<Table, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:257
        let result = self.manager.calculate(execution_id)?;
        let mut table = Table::new();
        table.box_kind = Some(BoxKind::HeavyHead);
        table.show_lines = false;
        table.add_column(
            "Category",
            ColumnOptions { style: Some("bold cyan".to_owned()), no_wrap: true, ..ColumnOptions::default() },
        );
        table.add_column("Score", ColumnOptions { justify: Justify::Right, ..ColumnOptions::default() });
        table.add_column("Max", ColumnOptions { justify: Justify::Right, ..ColumnOptions::default() });
        table.add_column("Status", ColumnOptions { justify: Justify::Center, ..ColumnOptions::default() });

        for category in &result.categories {
            if !category.present {
                continue;
            }
            let status_style = Self::status_style(&category.status);
            table.add_row(&[
                Some(category.name.clone()),
                Some(format_fixed(category.earned, 2)),
                Some(format_fixed(category.maximum, 2)),
                Some(format!("[{status_style}]{}[/{status_style}]", category.status)),
            ]);
        }
        Ok(table)
    }

    /// `_status_style(status)`: a colour for a status string.
    #[must_use]
    pub fn status_style(status: &str) -> &'static str {
        // Python reference: cpact/scoring/score_result.py:279
        if status == "PASS" {
            return "green";
        }
        if status == "FAIL" {
            return "red";
        }
        "yellow"
    }

    /// Write one `console.print(...)` to `sys.stdout` (rich's `_write_buffer`): the
    /// pieces, then `file.flush()`. A render error leaves the buffer empty; the flush
    /// still happens.
    fn console_write(&self, output: Result<Output, RichError>) -> Result<(), ScoreResultError> {
        let file = py_sys::stdout();
        let output = match output {
            Ok(o) => o,
            Err(e) => {
                file.flush()?;
                return Err(e.into());
            }
        };
        for piece in &output.pieces {
            if let Err(e) = file.write(piece) {
                return Err(match e {
                    // Python reference: rich/console.py:2083 (`error.reason += ...`)
                    StreamError::Encode(enc) if output.adds_encode_hint => ScoreResultError::Py(
                        PyException::builtin("UnicodeEncodeError", format!("{enc}{ENCODE_ERROR_HINT}")),
                    ),
                    other => other.into(),
                });
            }
        }
        file.flush()?;
        Ok(())
    }

    /// `pretty_print(execution_id)`: a framed score report on the console.
    ///
    /// # Errors
    /// `ScoreManager` errors, `rich` markup errors, stream errors (`UnicodeEncodeError` on
    /// a redirected stdout, D1).
    pub fn pretty_print(&self, execution_id: &PyValue) -> Result<(), ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:287
        let result = self.manager.calculate(execution_id)?;
        let rule = "=".repeat(52);
        let c = &self.console;
        self.console_write(c.print_str(&rule))?;
        self.console_write(Ok(c.print_newline()))?;
        self.console_write(c.print_str("[bold]Recipe Execution Score[/bold]"))?;
        self.console_write(Ok(c.print_newline()))?;
        self.console_write(c.print_str(&format!("Recipe Name : {}", py_str(&result.recipe_name))))?;
        self.console_write(c.print_str(&format!("Execution ID: {}", py_str(&result.execution_id))))?;
        self.console_write(Ok(c.print_newline()))?;
        let table = self.build_table(execution_id)?;
        self.console_write(c.print_table(&table))?;
        self.console_write(Ok(c.print_newline()))?;
        self.console_write(c.print_str(&format!("[bold]Final Score : {}[/bold]", format_fixed(result.final_score, 2))))?;
        if float_truthy(result.profile_score) {
            self.console_write(c.print_str(&format!("Profile Bonus: {}", format_fixed(result.profile_score, 2))))?;
        }
        self.console_write(Ok(c.print_newline()))?;
        self.console_write(c.print_str(&rule))?;
        Ok(())
    }

    /// `print_all_detailed_reports()`.
    ///
    /// # Errors
    /// As [`ScorePrinter::print_detailed_report`].
    pub fn print_all_detailed_reports(&self) -> Result<(), ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:306
        let results = self.manager.get_all_results()?;

        for result in &results {
            self.print_detailed_report(&result.execution_id)?;
        }
        Ok(())
    }

    /// `_build_event_table(events, headers, item_key="name", empty_message="No data
    /// available")`: a tabulated report of events.
    ///
    /// # Errors
    /// `tabulate` errors.
    pub fn build_event_table(
        &self,
        events: &[Arc<Event>],
        headers: &[&str],
        item_key: &str,
        empty_message: &str,
    ) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:313
        let mut rows: Vec<PyValue> = Vec::new();

        for (index, event) in events.iter().enumerate() {
            // `event.metadata or {}`
            let md = &event.metadata;
            let get = |k: &str| md.get(&StrKey(k));

            let item = [item_key, "file", "step", "rule", "name"]
                .iter()
                .filter_map(|k| get(k))
                .find(|v| v.is_truthy())
                .cloned()
                .unwrap_or_else(|| s("-"));

            let message = get("message").cloned().unwrap_or_else(|| s(""));
            rows.push(PyValue::List(vec![
                one_based(index),
                item,
                s(if event.passed.is_truthy() { "PASS" } else { "FAIL" }),
                get("score").cloned().unwrap_or_else(|| s("-")),
                get("max_score").cloned().unwrap_or_else(|| s("-")),
                message,
            ]));
        }

        if rows.is_empty() {
            rows.push(PyValue::List(vec![s("-"), s("-"), s("-"), s("-"), s("-"), s(empty_message)]));
        }

        fancy_grid(&rows, headers, Align::Default, Align::Default)
    }

    /// `_build_schema_table(events)`.
    ///
    /// # Errors
    /// `tabulate` errors.
    pub fn build_schema_table(&self, events: &[Arc<Event>]) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:375
        self.build_event_table(
            events,
            &["#", "Schema File", "Status", "Score", "Max", "Remarks"],
            "file",
            "No schema validation",
        )
    }

    /// `_group_events(ctx)`: the context's events by type (every type present, in
    /// `EventType` order).
    #[must_use]
    pub fn group_events(&self, ctx: &ScoreContext) -> IndexMap<EventType, Vec<Arc<Event>>> {
        // Python reference: cpact/scoring/score_result.py:391
        let mut grouped: IndexMap<EventType, Vec<Arc<Event>>> = IndexMap::new();
        for t in [
            EventType::SchemaValidation,
            EventType::MapValidation,
            EventType::ExecutionStep,
            EventType::ProfileScore,
            EventType::NestedRecipe,
        ] {
            grouped.insert(t, Vec::new());
        }
        let events: Vec<Arc<Event>> = ctx.lock().events.clone();
        for event in events {
            grouped.entry(event.event_type).or_default().push(event);
        }
        grouped
    }

    /// `_build_map_table(events)`.
    ///
    /// # Errors
    /// `tabulate` errors.
    pub fn build_map_table(&self, events: &[Arc<Event>]) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:403
        self.build_event_table(events, &["#", "Map File", "Status", "Score", "Max", "Remarks"], "file", "No map validation")
    }

    /// `_build_step_table(events)` (its only caller is commented out in Python).
    ///
    /// # Errors
    /// `tabulate` errors.
    pub fn build_step_table(&self, events: &[Arc<Event>]) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:419
        self.build_event_table(events, &["#", "Step", "Status", "Score", "Max", "Remarks"], "step", "No execution steps")
    }

    /// `_print_section(title, table)`.
    ///
    /// # Errors
    /// `AttributeError` when the logger is `None`.
    pub fn print_section(&self, title: &str, table: &str) -> Result<(), ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:435
        let logger = self.logger()?;
        logger.info("");
        logger.info("=".repeat(80));
        logger.info(title);
        logger.info("=".repeat(80));
        logger.log_args(Level::Info, "\n%s", &[s(table)]);
        Ok(())
    }

    /// `_build_summary_table(result, ctx)`.
    ///
    /// # Errors
    /// `tabulate` errors.
    pub fn build_summary_table(&self, result: &ScoreResult, ctx: &ScoreContext) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:443
        let mut schema = "-".to_owned();
        let mut map_score = "-".to_owned();
        let mut execution = "-".to_owned();

        let fraction = |c: &CategoryScore| format!("{}/{}", format_fixed(c.earned, 0), format_fixed(c.maximum, 0));
        for category in &result.categories {
            if category.name == "Schema" {
                schema = fraction(category);
            } else if category.name == "Map" {
                map_score = fraction(category);
            } else if category.name == "Execution" {
                execution = fraction(category);
            }
        }

        let (passed_steps, total_steps) = {
            let st = ctx.lock();
            (st.passed_steps, st.total_steps)
        };
        let rows = vec![
            PyValue::List(vec![s("Schema Score"), s(schema)]),
            PyValue::List(vec![s("Map Score"), s(map_score)]),
            PyValue::List(vec![s("Execution Score"), s(execution)]),
            PyValue::List(vec![s("Passed Steps"), s(format!("{passed_steps}/{total_steps}"))]),
            PyValue::List(vec![s("Profile Bonus"), s(format_fixed(result.profile_score, 2))]),
            PyValue::List(vec![s("Final Score"), s(format_fixed(result.final_score, 2))]),
        ];

        fancy_grid(&rows, &["Metric", "Value"], Align::Default, Align::Default)
    }

    /// `print_detailed_report(execution_id)`.
    ///
    /// # Errors
    /// `ScoreManager` errors, `AttributeError` (logger `None`), `datetime.fromtimestamp`
    /// errors for out-of-range times, `tabulate` errors.
    pub fn print_detailed_report(&self, execution_id: &PyValue) -> Result<(), ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:475
        let result = self.manager.calculate(execution_id)?;
        let ctx = self.manager.get_context(execution_id)?;

        // `_group_events(None)` reads `ctx.events`.
        let ctx = ctx.ok_or_else(|| none_attribute("events"))?;
        let grouped = self.group_events(&ctx);

        let logger = self.logger()?;
        logger.info("\n");
        logger.info("=".repeat(120));
        logger.info("DETAILED RECIPE REPORT");
        logger.info("=".repeat(120));

        logger.log_args(Level::Info, "Recipe Name : %s", std::slice::from_ref(&result.recipe_name));
        logger.log_args(Level::Info, "Execution ID: %s", std::slice::from_ref(execution_id));

        let (start_time, end_time) = {
            let st = ctx.lock();
            (st.start_time, st.end_time)
        };

        if let Some(start) = start_time.filter(|t| float_truthy(*t)) {
            let started = datetime_fromtimestamp(start)?;
            logger.log_args(Level::Info, "Started     : %s", &[PyValue::DateTime(started)]);
        }

        if let Some(end) = end_time.filter(|t| float_truthy(*t)) {
            let finished = datetime_fromtimestamp(end)?;
            logger.log_args(Level::Info, "Finished    : %s", &[PyValue::DateTime(finished)]);
        }

        if let (Some(start), Some(end)) = (start_time, end_time)
            && float_truthy(start)
            && float_truthy(end)
        {
            logger.log_args(Level::Info, "Duration    : %.2f seconds", &[PyValue::Float(end - start)]);
        }

        let empty: Vec<Arc<Event>> = Vec::new();
        let group = |t: EventType| grouped.get(&t).unwrap_or(&empty);

        self.print_section("1. SCHEMA VALIDATION", &self.build_schema_table(group(EventType::SchemaValidation))?)?;

        self.print_section("2. MAP VALIDATION", &self.build_map_table(group(EventType::MapValidation))?)?;

        // self._print_section(
        //     "3. EXECUTION STEPS",
        //     self._build_step_table(
        //         grouped[EventType.EXECUTION_STEP]
        //     ),
        // )

        self.print_section("4. RECIPE SUMMARY", &self.build_summary_table(&result, &ctx)?)?;
        Ok(())
    }

    /// `print_framework_report()`: the overall summary and one execution tree per root
    /// execution. The one `score_result` call CPACT makes (`cpact/main.py`).
    ///
    /// # Errors
    /// As [`ScorePrinter::print_summary`] and [`TreeRenderer::render_tree`].
    pub fn print_framework_report(&self) -> Result<(), ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:529
        let results = self.manager.get_root_results()?;

        let logger = self.logger()?;
        logger.info("\n");
        // self.logger.info("=" * 120)
        // self.logger.info("FRAMEWORK EXECUTION REPORT")
        // self.logger.info("=" * 120)

        // for result in results:

        //     self.print_detailed_report(result.execution_id)

        logger.info("\n");
        logger.info("=".repeat(120));
        logger.info("OVERALL SUMMARY");
        logger.info("=".repeat(120));

        self.print_summary(true)?;

        let renderer = TreeRenderer::new(Some(Arc::clone(&self.manager)))?;

        logger.info("\n");
        logger.info("=".repeat(120));
        logger.info("RECIPE EXECUTION TREE");
        logger.info("=".repeat(120));

        for result in &results {
            let tree = renderer.render_tree(&result.execution_id, false)?;
            logger.log_args(Level::Info, "\n%s", &[s(tree)]);
        }
        Ok(())
    }
}

// ===========================================================================
// TreeRenderer
// ===========================================================================

/// `class TreeRenderer`: execution hierarchies as annotated text trees.
// Python reference: cpact/scoring/score_result.py:564
#[derive(Debug, Clone)]
pub struct TreeRenderer {
    /// `self.manager`.
    pub manager: Arc<ScoreManager>,
}

impl TreeRenderer {
    /// `TreeRenderer(manager=None)` (`None`: the singleton).
    ///
    /// # Errors
    /// What `ScoreManager()` raises when `manager` is `None`.
    pub fn new(manager: Option<Arc<ScoreManager>>) -> Result<Self, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:582
        let manager = match manager {
            Some(m) => m,
            None => ScoreManager::new(None)?,
        };
        Ok(Self { manager })
    }

    /// `_score_for(execution_id, use_tree_score)`.
    ///
    /// # Errors
    /// `ScoreManager` errors.
    pub fn score_for(&self, execution_id: &PyValue, use_tree_score: bool) -> Result<f64, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:586
        if use_tree_score {
            return Ok(self.manager.calculate_tree_score(execution_id)?);
        }
        Ok(self.manager.calculate(execution_id)?.final_score)
    }

    /// `render_tree(execution_id, use_tree_score=False)`: the subtree as text.
    ///
    /// # Errors
    /// `KeyError` for an unknown id; `ScoreManager` errors; `RecursionError` for a cycle.
    pub fn render_tree(&self, execution_id: &PyValue, use_tree_score: bool) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:592
        let Some(context) = self.manager.get_context(execution_id)? else {
            return Err(unknown_execution(execution_id));
        };

        let score = self.score_for(execution_id, use_tree_score)?;
        let mut lines: Vec<String> = vec![format!("{} ({})", py_str(&context.recipe_name), format_fixed(score, 1))];
        self.render_children(execution_id, "", use_tree_score, &mut lines)?;
        Ok(lines.join("\n"))
    }

    /// `_render_children(execution_id, prefix, use_tree_score, lines)`: child lines with
    /// box-drawing connectors, depth first (an explicit stack of Python's frames).
    ///
    /// # Errors
    /// `ScoreManager` errors; `RecursionError` for a cycle.
    pub fn render_children(
        &self,
        execution_id: &PyValue,
        prefix: &str,
        use_tree_score: bool,
        lines: &mut Vec<String>,
    ) -> Result<(), ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:617
        struct Frame {
            children: Vec<PyValue>,
            next: usize,
            prefix: String,
        }
        // The body of one `_render_children` call up to its loop.
        let enter = |execution_id: &PyValue, prefix: String| -> Result<Option<Frame>, ScoreResultError> {
            let Some(context) = self.manager.get_context(execution_id)? else {
                return Ok(None);
            };
            let children = context.lock().child_execution_ids.clone();
            Ok(Some(Frame { children, next: 0, prefix }))
        };

        let mut stack: Vec<Frame> = Vec::new();
        if let Some(frame) = enter(execution_id, prefix.to_owned())? {
            stack.push(frame);
        }
        while let Some(top) = stack.last_mut() {
            let index = top.next;
            let Some(child_id) = top.children.get(index).cloned() else {
                stack.pop();
                continue;
            };
            top.next = index.saturating_add(1);
            let Some(child) = self.manager.get_context(&child_id)? else {
                continue;
            };
            let is_last = index.saturating_add(1) == top.children.len();
            let connector = if is_last { "└── " } else { "├── " };
            let score = self.score_for(&child_id, use_tree_score)?;
            lines.push(format!("{}{connector}{} ({})", top.prefix, py_str(&child.recipe_name), format_fixed(score, 1)));
            let child_prefix = format!("{}{}", top.prefix, if is_last { "    " } else { "│   " });
            if stack.len() >= RENDER_DEPTH_LIMIT {
                return Err(recursion_error());
            }
            if let Some(frame) = enter(&child_id, child_prefix)? {
                stack.push(frame);
            }
        }
        Ok(())
    }

    /// `print_tree(execution_id, use_tree_score=False)`: `print()` the rendered tree.
    ///
    /// # Errors
    /// As [`TreeRenderer::render_tree`], and stream errors (`UnicodeEncodeError` for the
    /// box-drawing characters on a redirected stdout, D1).
    pub fn print_tree(&self, execution_id: &PyValue, use_tree_score: bool) -> Result<(), ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:640
        let text = self.render_tree(execution_id, use_tree_score)?;
        py_sys::print(&[&text])?;
        Ok(())
    }
}

// ===========================================================================
// ReportGenerator
// ===========================================================================

/// The nested dict `ReportGenerator.build_snapshot` returns, typed. Scores are already
/// `round(..., 4)`; `categories` keep the unrounded [`CategoryScore`]s (their dict form,
/// `CategoryScore.to_dict()`, rounds `earned`/`maximum` to 4 places).
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub execution_id: PyValue,
    pub recipe_name: PyValue,
    pub local_score: f64,
    pub tree_score: f64,
    pub profile_score: f64,
    pub total_steps: i64,
    pub passed_steps: i64,
    pub categories: Vec<CategoryScore>,
    pub children: Vec<Snapshot>,
}

impl Snapshot {
    /// The dict `build_snapshot` returns (key order as in Python).
    #[must_use]
    pub fn to_dict(&self) -> PyDict {
        // Python reference: cpact/scoring/score_result.py:688
        let mut d = PyDict::new();
        d.insert(PyKey::str("execution_id"), self.execution_id.clone());
        d.insert(PyKey::str("recipe_name"), self.recipe_name.clone());
        d.insert(PyKey::str("local_score"), PyValue::Float(self.local_score));
        d.insert(PyKey::str("tree_score"), PyValue::Float(self.tree_score));
        d.insert(PyKey::str("profile_score"), PyValue::Float(self.profile_score));
        d.insert(PyKey::str("total_steps"), PyValue::Int(self.total_steps));
        d.insert(PyKey::str("passed_steps"), PyValue::Int(self.passed_steps));
        d.insert(
            PyKey::str("categories"),
            PyValue::List(self.categories.iter().map(|c| PyValue::Dict(c.to_dict())).collect()),
        );
        d.insert(PyKey::str("children"), PyValue::List(self.children.iter().map(|c| PyValue::Dict(c.to_dict())).collect()));
        d
    }
}

/// `class ReportGenerator`: JSON, Markdown and HTML score reports.
// Python reference: cpact/scoring/score_result.py:648
#[derive(Debug, Clone)]
pub struct ReportGenerator {
    /// `self.manager`.
    pub manager: Arc<ScoreManager>,
}

impl ReportGenerator {
    /// `export_json`'s default `indent`.
    pub const DEFAULT_JSON_INDENT: usize = 2;

    /// `ReportGenerator(manager=None)` (`None`: the singleton).
    ///
    /// # Errors
    /// What `ScoreManager()` raises when `manager` is `None`.
    pub fn new(manager: Option<Arc<ScoreManager>>) -> Result<Self, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:671
        let manager = match manager {
            Some(m) => m,
            None => ScoreManager::new(None)?,
        };
        Ok(Self { manager })
    }

    /// `build_snapshot(execution_id)`: the subtree as a nested dict.
    ///
    /// # Errors
    /// `KeyError` for an unknown id; `ScoreManager` errors; `RecursionError` for a cycle.
    pub fn build_snapshot(&self, execution_id: &PyValue) -> Result<PyDict, ScoreResultError> {
        Ok(self.snapshot(execution_id)?.to_dict())
    }

    /// [`ReportGenerator::build_snapshot`] in typed form.
    ///
    /// # Errors
    /// As [`ReportGenerator::build_snapshot`].
    pub fn snapshot(&self, execution_id: &PyValue) -> Result<Snapshot, ScoreResultError> {
        self.snapshot_at(execution_id, 0)
    }

    fn snapshot_at(&self, execution_id: &PyValue, depth: usize) -> Result<Snapshot, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:676
        if depth >= SNAPSHOT_DEPTH_LIMIT {
            return Err(recursion_error());
        }
        let Some(context) = self.manager.get_context(execution_id)? else {
            return Err(unknown_execution(execution_id));
        };

        let result = self.manager.calculate(execution_id)?;
        let tree_score = self.manager.calculate_tree_score(execution_id)?;
        let child_ids = context.lock().child_execution_ids.clone();
        let mut children = Vec::new();
        for child_id in &child_ids {
            if self.manager.get_context(child_id)?.is_some() {
                children.push(self.snapshot_at(child_id, depth.saturating_add(1))?);
            }
        }
        Ok(Snapshot {
            execution_id: context.execution_id.clone(),
            recipe_name: context.recipe_name.clone(),
            local_score: round(result.final_score, 4),
            tree_score: round(tree_score, 4),
            profile_score: round(result.profile_score, 4),
            total_steps: result.total_steps,
            passed_steps: result.passed_steps,
            categories: result.categories,
            children,
        })
    }

    /// `export_json(execution_id, *, indent=2)`: `json.dumps(snapshot, indent=indent)`.
    /// (`" " * indent` is empty for a negative Python indent, as for `0`.)
    ///
    /// # Errors
    /// As [`ReportGenerator::build_snapshot`]; `TypeError` for an id or name `json`
    /// cannot serialise (a `date`).
    pub fn export_json(&self, execution_id: &PyValue, indent: usize) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:705
        let snapshot = PyValue::Dict(self.build_snapshot(execution_id)?);
        Ok(py_json::dumps(&snapshot, &DumpOptions::indent(indent))?)
    }

    /// `export_markdown(execution_id)`.
    ///
    /// # Errors
    /// As [`ReportGenerator::build_snapshot`].
    pub fn export_markdown(&self, execution_id: &PyValue) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:710
        let snapshot = self.snapshot(execution_id)?;
        let mut lines: Vec<String> = vec!["# Recipe Execution Report".to_owned(), String::new()];
        Self::markdown_node(&snapshot, 0, &mut lines);
        Ok(lines.join("\n"))
    }

    /// `_markdown_node(node, depth, lines)`.
    pub fn markdown_node(node: &Snapshot, depth: usize, lines: &mut Vec<String>) {
        // Python reference: cpact/scoring/score_result.py:717
        let heading = "#".repeat(depth.saturating_add(2).min(6));
        lines.push(format!(
            "{heading} {} (`{}`) — {}",
            py_str(&node.recipe_name),
            py_str(&node.execution_id),
            format_fixed(node.local_score, 2)
        ));
        lines.push(String::new());
        lines.push("| Category | Score | Max | Status |".to_owned());
        lines.push("| --- | ---: | ---: | :---: |".to_owned());
        for cat in &node.categories {
            if !cat.present {
                continue;
            }
            lines.push(format!(
                "| {} | {} | {} | {} |",
                cat.name,
                format_fixed(round(cat.earned, 4), 2),
                format_fixed(round(cat.maximum, 4), 2),
                cat.status
            ));
        }
        lines.push(String::new());
        lines.push(format!("- **Local score:** {}", format_fixed(node.local_score, 2)));
        lines.push(format!("- **Tree score:** {}", format_fixed(node.tree_score, 2)));
        if float_truthy(node.profile_score) {
            lines.push(format!("- **Profile bonus:** {}", format_fixed(node.profile_score, 2)));
        }
        lines.push(String::new());
        for child in &node.children {
            Self::markdown_node(child, depth.saturating_add(1), lines);
        }
    }

    /// `export_html(execution_id)`: a self-contained HTML dashboard.
    ///
    /// # Errors
    /// As [`ReportGenerator::build_snapshot`]; `html.escape` errors for a non-`str`
    /// recipe name or execution id.
    pub fn export_html(&self, execution_id: &PyValue) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:746
        let snapshot = self.snapshot(execution_id)?;
        let body = Self::html_node(&snapshot)?;
        let title = html_escape(&snapshot.recipe_name)?;
        // `_HTML_TEMPLATE.format(title=..., body=...)`
        Ok(format!("{HTML_TEMPLATE_HEAD}{title}{HTML_TEMPLATE_MIDDLE}{body}{HTML_TEMPLATE_TAIL}"))
    }

    /// `_html_node(node)`: one node (and its children) as an HTML card.
    ///
    /// # Errors
    /// `html.escape` errors for a non-`str` recipe name or execution id.
    pub fn html_node(node: &Snapshot) -> Result<String, ScoreResultError> {
        // Python reference: cpact/scoring/score_result.py:754
        let mut rows: Vec<String> = Vec::new();
        for cat in &node.categories {
            if !cat.present {
                continue;
            }
            let status_class = match cat.status.as_str() {
                "PASS" => "pass",
                "FAIL" => "fail",
                // CATCH-ALL: `.get(cat["status"], "info")`.
                _ => "info",
            };
            rows.push(format!(
                "<tr><td>{}</td><td class='num'>{}</td><td class='num'>{}</td><td class='status {status_class}'>{}</td></tr>",
                html_escape_str(&cat.name),
                format_fixed(round(cat.earned, 4), 2),
                format_fixed(round(cat.maximum, 4), 2),
                html_escape_str(&cat.status),
            ));
        }
        let score = node.local_score;
        let score_class = if score >= 90.0 {
            "good"
        } else if score >= 70.0 {
            "warn"
        } else {
            "bad"
        };
        let mut children_html = String::new();
        for c in &node.children {
            children_html.push_str(&Self::html_node(c)?);
        }
        let recipe_name = html_escape(&node.recipe_name)?;
        let score_text = format_fixed(score, 1);
        let execution_id = html_escape(&node.execution_id)?;
        let tree_score = format_fixed(node.tree_score, 1);
        Ok(format!(
            "
        <div class=\"card\">
          <div class=\"card-head\">
            <h2>{recipe_name}</h2>
            <span class=\"badge {score_class}\">{score_text}</span>
          </div>
          <div class=\"meta\">
            <code>{execution_id}</code>
            &middot; tree {tree_score}
            &middot; steps {}/{}
          </div>
          <table>
            <thead><tr><th>Category</th><th>Score</th>
            <th>Max</th><th>Status</th></tr></thead>
            <tbody>{}</tbody>
          </table>
          <div class=\"children\">{children_html}</div>
        </div>
        ",
            node.passed_steps,
            node.total_steps,
            rows.concat(),
        ))
    }
}

/// `_HTML_TEMPLATE` up to `{title}` (braces un-doubled, as `str.format` prints them).
// Python reference: cpact/scoring/score_result.py:792
pub const HTML_TEMPLATE_HEAD: &str = "<!DOCTYPE html>
<html lang=\"en\">
<head>
<meta charset=\"utf-8\">
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">
<title>";

/// `_HTML_TEMPLATE` between `{title}` and `{body}`.
pub const HTML_TEMPLATE_MIDDLE: &str = " — Scoring Dashboard</title>
<style>
  :root { color-scheme: light dark; }
  body { font-family: ui-sans-serif, system-ui, -apple-system, sans-serif;
          margin: 0; padding: 2rem; background: #0f1419; color: #e6e6e6; }
  h1 { font-size: 1.5rem; margin: 0 0 1.5rem; }
  .card { background: #1b212b; border: 1px solid #2b3240; border-radius: 12px;
           padding: 1rem 1.25rem; margin: 0 0 1rem; }
  .card .card { background: #222a36; margin-top: 1rem; }
  .card-head { display: flex; align-items: center; justify-content: space-between; }
  .card-head h2 { font-size: 1.1rem; margin: 0; }
  .badge { font-weight: 700; padding: 0.15rem 0.6rem; border-radius: 999px;
            font-size: 0.95rem; }
  .badge.good { background: #14532d; color: #86efac; }
  .badge.warn { background: #713f12; color: #fde047; }
  .badge.bad  { background: #7f1d1d; color: #fca5a5; }
  .meta { color: #94a3b8; font-size: 0.8rem; margin: 0.35rem 0 0.75rem; }
  table { width: 100%; border-collapse: collapse; font-size: 0.9rem; }
  th, td { text-align: left; padding: 0.4rem 0.5rem;
            border-bottom: 1px solid #2b3240; }
  td.num, th:nth-child(2), th:nth-child(3) { text-align: right; }
  .status { text-align: center; font-weight: 600; }
  .status.pass { color: #86efac; }
  .status.fail { color: #fca5a5; }
  .status.info { color: #fde047; }
  .children { margin-left: 1rem; }
  code { background: #0f1419; padding: 0.1rem 0.35rem; border-radius: 5px; }
</style>
</head>
<body>
  <h1>Recipe Execution Dashboard</h1>
  ";

/// `_HTML_TEMPLATE` after `{body}`.
pub const HTML_TEMPLATE_TAIL: &str = "
</body>
</html>
";
