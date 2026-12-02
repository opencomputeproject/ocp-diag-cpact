// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/executor/log_analyzer.py` (`LogAnalyzer`).
//!
//! Port notes:
//! * `mimetypes.types_map` is read without `mimetypes.init()` having run in a CPACT
//!   process (checked against the oracle after `import cpact.main`), so it is CPython
//!   3.11's built-in table ([`KNOWN_EXTENSIONS`]). A library that calls
//!   `mimetypes.guess_type()` earlier would add the Windows registry's entries
//!   (UNVERIFIED, none does in the offline cases).
//! * `while not os.path.isdir(search_dir) and search_dir: search_dir =
//!   os.path.dirname(search_dir)` never ends in Python for a missing drive root
//!   (`dirname("Q:\\") == "Q:\\"`); the port loops the same way.
//! * `os.walk` is `cpact_pyshim::py_os::walk` (lazy, listing order).

use std::sync::Arc;

use cpact_pylibs::ocptv::LogSeverity;
use cpact_pyshim::py_datetime::{datetime_fromtimestamp, datetime_strftime};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_index::py_str_slice;
use cpact_pyshim::py_io::{self, Encoding};
use cpact_pyshim::py_os;
use cpact_pyshim::py_os_path;
use cpact_pyshim::py_re::{self, Flags};
use cpact_pyshim::py_str;
use cpact_pyshim::value::PyValue;
use cpact_utils::logger_utils::TestLogger;
use cpact_utils::path_guard::{SAFE_FILENAME_DEFAULT, SAFE_FILENAME_MAX_LENGTH, resolve_allowed_path, safe_filename};
use cpact_utils::regex_guard::{check_file_size, compile_recipe_regex};

use super::base_executor::{BaseExecutor, Executor, StepOutcome};
use super::common::{add_log, get_connection};
use crate::analysis::analysis_factory::AnalysisFactory;
use crate::core::context::Context;
use crate::core::thread_pool::ThreadPoolExecutor;
use crate::pyobj::{PyResultExt as _, ScenarioStep, fstr, get, get_or, s, sleep};

/// `mimetypes.types_map` keys (CPython 3.11.9 defaults, `mimetypes.inited` is false).
pub const KNOWN_EXTENSIONS: [&str; 149] = [
    ".3g2", ".3gp", ".3gpp", ".3gpp2", ".a", ".aac", ".adts", ".ai", ".aif", ".aifc", ".aiff", ".ass", ".au", ".avi",
    ".avif", ".bat", ".bcpio", ".bin", ".bmp", ".c", ".cdf", ".cpio", ".csh", ".css", ".csv", ".dll", ".doc", ".dot",
    ".dvi", ".eml", ".eps", ".etx", ".exe", ".gif", ".gtar", ".h", ".h5", ".hdf", ".heic", ".heif", ".htm", ".html",
    ".ico", ".ief", ".jpe", ".jpeg", ".jpg", ".js", ".json", ".ksh", ".latex", ".loas", ".m1v", ".m3u", ".m3u8",
    ".man", ".me", ".mht", ".mhtml", ".mif", ".mjs", ".mov", ".movie", ".mp2", ".mp3", ".mp4", ".mpa", ".mpe",
    ".mpeg", ".mpg", ".ms", ".n3", ".nc", ".nq", ".nt", ".nws", ".o", ".obj", ".oda", ".opus", ".p12", ".p7c", ".pbm",
    ".pdf", ".pfx", ".pgm", ".pl", ".png", ".pnm", ".pot", ".ppa", ".ppm", ".pps", ".ppt", ".ps", ".pwz", ".py",
    ".pyc", ".pyo", ".qt", ".ra", ".ram", ".ras", ".rdf", ".rgb", ".roff", ".rtx", ".sgm", ".sgml", ".sh", ".shar",
    ".snd", ".so", ".src", ".srt", ".sv4cpio", ".sv4crc", ".svg", ".swf", ".t", ".tar", ".tcl", ".tex", ".texi",
    ".texinfo", ".tif", ".tiff", ".tr", ".trig", ".tsv", ".txt", ".ustar", ".vcf", ".vtt", ".wasm", ".wav", ".webm",
    ".webmanifest", ".wiz", ".wsdl", ".xbm", ".xlb", ".xls", ".xml", ".xpdl", ".xpm", ".xsl", ".xwd", ".zip",
];

/// `os.sep`.
const OS_SEP: &str = if cfg!(windows) { "\\" } else { "/" };

/// `re.search(r"Regex\((.*?)\)", path)`.
const REGEX_IN_PATH: &str = r"Regex\((.*?)\)";

/// `class LogAnalyzer(BaseExecutor)`. Python reference: cpact/executor/log_analyzer.py:50
#[derive(Debug, Clone)]
pub struct LogAnalyzer {
    pub base: BaseExecutor,
}

/// `TypeError` of `os.path` functions for a non-path argument.
fn not_a_path(v: &PyValue) -> PyException {
    PyException::builtin("TypeError", format!("expected str, bytes or os.PathLike object, not {}", v.tp_name()))
}

impl LogAnalyzer {
    /// `LogAnalyzer(scenario_step, context, executor=None, validate_continue=False)`.
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(
        scenario_step: &ScenarioStep,
        context: &Arc<Context>,
        executor: Option<&Arc<ThreadPoolExecutor>>,
        validate_continue: bool,
    ) -> Result<Self, PyException> {
        Ok(Self { base: BaseExecutor::new("LogAnalyzer", scenario_step, context, executor, validate_continue)? })
    }

    fn step(&self) -> &PyValue {
        &self.base.step
    }

    fn scenario_step(&self) -> &ScenarioStep {
        &self.base.scenario_step
    }

    fn info_both(&self, message: &str) -> Result<(), PyException> {
        self.base.logger.info(message);
        add_log(self.scenario_step(), LogSeverity::Info, message)
    }

    /// `get_log_path()`: `<log dir>/step_logs`. Python reference: cpact/executor/log_analyzer.py:142
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn get_log_path(&self) -> Result<String, PyException> {
        let log_dir = TestLogger::instance()?.get_log_dir();
        Ok(py_os_path::join(&log_dir, &["step_logs"]))
    }

    /// `get_log_data()`. Python reference: cpact/executor/log_analyzer.py:151
    ///
    /// # Errors
    /// `OSError`/`UnicodeDecodeError` from reading the file.
    pub fn get_log_data(&self) -> Result<String, PyException> {
        let log_path = self.get_log_path()?;
        if py_os_path::exists(&log_path) && py_os_path::isfile(&log_path) {
            return py_io::read_text(&log_path, Some(Encoding::Utf8)).py();
        }
        Ok(String::new())
    }

    /// `get_log_file(path_pattern)`: the latest file matching the pattern, `""` when none.
    /// Python reference: cpact/executor/log_analyzer.py:163
    ///
    /// # Errors
    /// `TypeError`/`AttributeError` for a non-`str` pattern; `PathNotAllowedError`;
    /// `RegexLimitError`; `OSError` from `os.path.getmtime`.
    pub fn get_log_file(&self, path_pattern: &PyValue) -> Result<String, PyException> {
        if !path_pattern.is_truthy() {
            return Ok(String::new());
        }
        let has_placeholder = cpact_pyshim::py_ops::py_contains(path_pattern, &s("current_log_dir"))?;
        let PyValue::Str(pattern) = path_pattern else {
            return Err(if has_placeholder {
                cpact_pyshim::py_ops::attribute_error(path_pattern, "split")
            } else {
                not_a_path(path_pattern)
            });
        };
        let mut path_pattern = pattern.clone();

        // 🧩 1. Handle "current_log_dir" placeholder
        if has_placeholder {
            let log_dir = TestLogger::instance()?.get_log_dir();
            let after = path_pattern.split_once("current_log_dir").map_or("", |(_, rest)| rest);
            let file_part = after.trim_start_matches(['/', '\\']);
            path_pattern = py_os_path::join(&log_dir, &["command_outputs", file_part]);
            self.info_both(&format!("Resolved log path: {path_pattern}"))?;
        }

        // 🧩 2. Resolve relative paths
        if !py_os_path::isabs(&path_pattern) {
            path_pattern = py_os_path::abspath(&path_pattern)?;
            self.info_both(&format!("Resolved relative path to absolute: {path_pattern}"))?;
        }

        // 🧩 3. Detect Regex(...) in path
        let finder = py_re::compile(REGEX_IN_PATH, Flags::NONE).map_err(|e| py_re::re_exception(&e))?;
        let found = finder.search(&path_pattern).map_err(|e| py_re::re_exception(&e))?;
        let Some(m) = found else {
            // No regex → treat as a normal file
            if py_os_path::exists(&path_pattern) {
                return py_os_path::abspath(&path_pattern);
            }
            let msg = format!("\u{26a0}\u{fe0f} File not found: {path_pattern}");
            self.base.logger.error(&msg);
            add_log(self.scenario_step(), LogSeverity::Error, msg)?;
            return Ok(String::new());
        };

        // Extract regex inside parentheses
        let regex_expr = m.group(1).unwrap_or("").to_owned();
        let whole = m.byte_range(0).unwrap_or(0..0);
        let pre_regex = path_pattern.get(..whole.start).unwrap_or("").to_owned();
        let post_regex = path_pattern.get(whole.end..).unwrap_or("").to_owned();

        // Find the directory to start searching
        let mut search_dir = pre_regex.clone();
        while !py_os_path::isdir(&search_dir) && !search_dir.is_empty() {
            search_dir = py_os_path::dirname(&search_dir);
        }
        if search_dir.is_empty() {
            let msg = format!("\u{26a0}\u{fe0f} Base directory not found for pattern: {path_pattern}");
            self.info_both(&msg)?;
            return Ok(String::new());
        }
        // Never walk a directory tree outside the allowed roots.
        let scenario_path = self.base.context.get_py("scenario_path");
        let search_dir = resolve_allowed_path(&s(&search_dir), "log_analysis_path", scenario_path.as_str(), None).py()?;

        self.info_both(&format!("Searching under base directory: {search_dir}"))?;

        // 🧩 4. Build regex for relative path
        let skip = i64::try_from(py_str::len(&search_dir)).unwrap_or(i64::MAX).saturating_add(1);
        let sep = OS_SEP;
        let regex_path = format!(
            "{}{}{}{}{}",
            py_str_slice(&pre_regex, Some(skip), None),
            regex_expr,
            if Self::is_known_file_extension(&post_regex) { sep } else { "" },
            sep,
            post_regex
        );
        let regex_path = py_re::sub("//+", "/", &regex_path, 0, Flags::NONE).map_err(|e| py_re::re_exception(&e))?;
        let path_regex = compile_recipe_regex(&regex_path, None).py()?;
        let mut matched_files: Vec<String> = Vec::new();
        for entry in py_os::walk(&search_dir) {
            for filename in &entry.filenames {
                let full_path = py_os_path::join(&entry.dirpath, &[filename.as_str()]);
                let rel_path = py_os_path::relpath(&full_path, &search_dir)?;
                let hit = path_regex
                    .fullmatch(&rel_path)
                    .map_err(|e| cpact_utils::regex_guard::RegexGuardError::from_match_error(&e))
                    .py()?;
                if hit.is_some() {
                    matched_files.push(full_path);
                }
            }
        }

        // 🧩 5. Handle matches
        if matched_files.is_empty() {
            let msg = format!("\u{26a0}\u{fe0f} No files matched regex pattern: {path_pattern}");
            self.info_both(&msg)?;
            return Ok(String::new());
        }

        // matched_files.sort(key=lambda f: os.path.getmtime(f), reverse=True)
        let mut keyed: Vec<(f64, String)> = Vec::with_capacity(matched_files.len());
        for f in matched_files {
            keyed.push((py_os_path::getmtime(&f)?, f));
        }
        keyed.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let first = keyed.first().map(|(_, f)| f.clone()).unwrap_or_default();
        let latest = py_os_path::abspath(&first)?;
        let ts = datetime_strftime(&datetime_fromtimestamp(py_os_path::getmtime(&latest)?)?, "%Y-%m-%d %H:%M:%S")?;

        let msg = format!("\u{2705} Latest matching file: {latest} (Modified: {ts})");
        self.info_both(&msg)?;
        Ok(latest)
    }

    /// `is_regex_path(path)`. Python reference: cpact/executor/log_analyzer.py:300
    #[must_use]
    pub fn is_regex_path(path: &str) -> bool {
        path.chars().any(|c| "*+?[](){}|^$".contains(c))
    }

    /// `is_known_file_extension(ext)`. Python reference: cpact/executor/log_analyzer.py:322
    #[must_use]
    pub fn is_known_file_extension(ext: &str) -> bool {
        if !ext.starts_with('.') {
            return false;
        }
        let lower = cpact_pyshim::py_str::lower(ext);
        KNOWN_EXTENSIONS.contains(&lower.as_str())
    }
}

impl Executor for LogAnalyzer {
    /// `execute()`. Python reference: cpact/executor/log_analyzer.py:51
    fn execute(&self) -> Result<StepOutcome, PyException> {
        let logger = &self.base.logger;
        let conn_type = get(self.step(), "connection_type")?;
        let connection_name = get(self.step(), "connection")?;
        let connection = get_connection(&connection_name, &conn_type)?;
        // `if not connection:` — connection objects are always truthy.

        add_log(
            self.scenario_step(),
            LogSeverity::Info,
            format!("Using connection: {} of type: {}", fstr(&connection_name), fstr(&conn_type)),
        )?;

        let log_path = get(self.step(), "log_analysis_path")?;
        let mut log_file_path = self.get_log_file(&log_path)?;
        if !log_file_path.is_empty() {
            let scenario_path = self.base.context.get_py("scenario_path");
            log_file_path =
                resolve_allowed_path(&s(&log_file_path), "log_analysis_path", scenario_path.as_str(), None).py()?;
        }
        let log_dir = TestLogger::instance()?.get_log_dir();
        let step_id_name =
            safe_filename(&get_or(self.step(), "step_id", s("default"))?, SAFE_FILENAME_DEFAULT, SAFE_FILENAME_MAX_LENGTH);
        let log_path = py_os_path::join(&log_dir, &["AnalyzedLogFiles", &format!("analyzed_{step_id_name}.log")]);

        if !py_os_path::exists(&log_file_path) || log_file_path.is_empty() {
            // Python reference: cpact/executor/log_analyzer.py:98
            logger.error("Log path is required for LogAnalyzer step.");
            add_log(self.scenario_step(), LogSeverity::Error, "Log path is required for LogAnalyzer step.")?;
            return Ok(StepOutcome::new(PyValue::None, false, "Log path is required for LogAnalyzer step."));
        }

        check_file_size(&log_file_path, "log_analysis_path").py()?;
        let log_content = py_io::read_text(&log_file_path, Some(Encoding::Utf8)).py()?;

        let _check = connection.download_file(&log_file_path, &log_path)?;

        sleep(3.0)?;

        logger.info(format!("Log path: {log_path}"));
        add_log(self.scenario_step(), LogSeverity::Info, format!("Log path: {log_path}"))?;
        logger.info(format!("Analyzing log: {log_file_path}"));
        let head = py_str::prefix(&log_content, 100);
        logger.info(format!("Log content: {head}...")); // Log first 100 characters for brevity
        add_log(self.scenario_step(), LogSeverity::Info, format!("Analyzing log: {log_file_path}"))?;
        add_log(self.scenario_step(), LogSeverity::Info, format!("Log content: {head}..."))?;

        let diagnostic_analysis = get(self.step(), "diagnostic_analysis")?;
        let validator_type = get_or(self.step(), "validator_type", s("regex"))?;
        if diagnostic_analysis.is_truthy() {
            let analyzer_cls = AnalysisFactory::get_analyzer("diagnostic_analysis")?;
            let analyzer = analyzer_cls.instantiate(diagnostic_analysis, get(self.step(), "step_id")?)?;
            let diag_result = analyzer.analyze(&s(&log_content), &self.base.context, &validator_type)?;
            let text = format!("[LogAnalyzer] Diagnostic Analysis: {}", diag_result.py_str());
            logger.info(&text);
            add_log(self.scenario_step(), LogSeverity::Info, text)?;
        }

        Ok(StepOutcome::new(s(&log_content), true, "Log analyzed successfully."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_and_regex_helpers() {
        assert!(LogAnalyzer::is_known_file_extension(".TXT"));
        assert!(LogAnalyzer::is_known_file_extension(".json"));
        assert!(!LogAnalyzer::is_known_file_extension(".log"));
        assert!(!LogAnalyzer::is_known_file_extension("txt"));
        assert!(!LogAnalyzer::is_known_file_extension("/x.txt"));
        assert!(LogAnalyzer::is_regex_path("/logs/test_run_.*.log"));
        assert!(!LogAnalyzer::is_regex_path("../sample_workspace/logs/"));
    }
}
