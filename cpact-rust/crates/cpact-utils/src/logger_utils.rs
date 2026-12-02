// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/utils/logger_utils.py` (`TestLogger`, `JsonWriter`,
//! `OCPTVFileWriter`).
//!
//! **API contract** (wave B; other crates compile against it — do not change signatures):
//! `TestLogger::new(log_dir, use_exact_dir)` is `TestLogger(log_dir=..., use_exact_dir=...)`
//! and `TestLogger::instance()` is `TestLogger()`: both return the process-wide singleton,
//! initializing it on first use exactly as Python's `__new__`/`__init__` do (including the
//! default `logs/test_run_<ts>` folder and the `print` calls). Then `get_logger()`,
//! `get_log_dir()`, `get_log_file()`, `get_timestamp()`, `cleanup()`.
//!
//! Port notes:
//! * [`import`] is `import cpact.utils.logger_utils` (colorlog's import-time
//!   `colorama.init(strip=False)` on Windows). `TestLogger::new` calls it; `cpact` must call
//!   it where Python imports the module (before `cpact.result_builder`'s
//!   `colorama.init(autoreset=True)`), so the stream wrapping happens in Python's order.
//! * The console handler captures `sys.stderr` as it is when the singleton is initialized
//!   (`StreamHandler()`), after both colorama `init` calls in `cpact`.
//! * Python's instance attributes that can be unset or `None` (`log_dir` after a failed
//!   `__init__`, `log_file`/`timestamp` before the first successful one) read as `""`
//!   through the contract getters (Python would return `None` or raise `AttributeError`).
//! * Initialization holds the singleton's lock; Python's `__init__` is not synchronised
//!   (two threads could both initialize). CPACT initializes from the main thread only.
//! * `os.makedirs`, `os.mkdir`, `os.path.isdir`, `Path.touch` and `Path.mkdir` are
//!   `cpact_pyshim::{py_os, py_os_path, py_pathlib}`.

use crate::path_guard::{SAFE_FILENAME_MAX_LENGTH, safe_filename};
use crate::redaction::{RedactableRecord, RedactingFilter, redact, redact_data};
use cpact_pylibs::colorlog::{self, ColoredFormatter};
use cpact_pylibs::ocptv::{WriteError, Writer};
use cpact_pyshim::py_datetime::{datetime_now, datetime_strftime};
use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_io::Encoding;
use cpact_pyshim::py_json::{self, DecodeError, DumpOptions};
use cpact_pyshim::py_logging::{
    self, DEBUG, FileHandler, Filter, Formatter, Handler as _, INFO, LogRecord, Logger, StreamHandler, get_logger,
};
use cpact_pyshim::py_os;
use cpact_pyshim::py_os_path;
use cpact_pyshim::py_pathlib::{self, path_str};
use cpact_pyshim::py_str;
use cpact_pyshim::py_sys::{self, TextIoWrapper, TextStream as _, WriteMode};
use cpact_pyshim::value::{PyValue, StrKey};
use std::any::Any;
use std::borrow::Cow;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Python reference: cpact/utils/logger_utils.py:114
pub const LOGGER_NAME: &str = "test_logger";
/// Python reference: cpact/utils/logger_utils.py:121
const TIMESTAMP_FORMAT: &str = "%Y%m%d_%H%M%S";
/// Python reference: cpact/utils/logger_utils.py:137
const LOG_FILE_NAME: &str = "test_run.log";
/// Python reference: cpact/utils/logger_utils.py:160
const FILE_FORMAT: &str = "%(asctime)s [%(levelname)s] %(message)s";
/// `OCPTVFileWriter(test_logger, test_name="ocptv_test")` and `safe_filename`'s default
/// there. Python reference: cpact/utils/logger_utils.py:260, :275
pub const DEFAULT_OCPTV_TEST_NAME: &str = "ocptv_test";
/// Python reference: cpact/utils/logger_utils.py:243
const JSON_WRITER_MISUSE: &str = "JsonWriter must be used within a 'with' statement.";

/// `import cpact.utils.logger_utils`: the import-time effects in Python's order
/// (`logging`, then `colorlog`, whose `escape_codes` runs `colorama.init(strip=False)` on
/// Windows; `os`, `json`, `pathlib`, `datetime`, `ocptv.output`, `redaction` and
/// `path_guard` have none that are visible). Idempotent, like an import.
pub fn import() {
    colorlog::import();
}

// ---------------------------------------------------------------------------------------
// RedactingFilter on the logging port's records
// ---------------------------------------------------------------------------------------

impl RedactableRecord for LogRecord {
    fn get_message(&self) -> Option<String> {
        LogRecord::get_message(self).ok()
    }

    fn set_msg_clear_args(&mut self, msg: String) {
        self.msg = msg;
        self.args = PyValue::None;
    }

    fn has_exc_info(&self) -> bool {
        // The logging port's records carry no `exc_info` (CPACT never logs with it).
        false
    }

    fn exc_text(&self) -> Option<&str> {
        self.exc_text.as_deref()
    }

    fn format_exc_info(&self) -> String {
        String::new()
    }

    fn set_exc_text(&mut self, text: String) {
        self.exc_text = Some(text);
    }
}

impl Filter for RedactingFilter {
    fn filter(&self, record: &mut LogRecord) -> bool {
        let record: &mut dyn RedactableRecord = record;
        RedactingFilter::filter(self, record)
    }
}

// ---------------------------------------------------------------------------------------
// file helpers (os / pathlib calls are cpact_pyshim::{py_os, py_os_path, py_pathlib})
// ---------------------------------------------------------------------------------------

/// `with open(path, "a", encoding="utf-8") as f: f.write(piece) ...`.
fn append_utf8(path: &str, pieces: &[&str]) -> Result<(), PyException> {
    let f = TextIoWrapper::open(Path::new(path), WriteMode::Append, Some(Encoding::Utf8))?;
    let written = pieces.iter().try_for_each(|p| f.write(p)).map_err(PyException::from);
    let closed = f.close().map_err(PyException::from);
    match (written, closed) {
        (Ok(()), closed) => closed,
        (Err(w), Ok(())) => Err(w),
        (Err(w), Err(c)) => Err(c.with_context(w)),
    }
}

/// `str(x)` for an f-string field.
fn fstr(v: &PyValue) -> String {
    py_fmt::str(v)
}

fn s(v: &str) -> PyValue {
    PyValue::Str(v.to_owned())
}

// ---------------------------------------------------------------------------------------
// TestLogger
// ---------------------------------------------------------------------------------------

/// The singleton's instance attributes.
#[derive(Debug)]
struct State {
    /// `_initialized`.
    initialized: bool,
    /// `_closed_log_dir` (`getattr(self, "_closed_log_dir", None)`).
    closed_log_dir: Option<String>,
    /// `log_dir` (`None` until set, or the `log_dir=None` argument).
    log_dir: Option<String>,
    /// `log_file`.
    log_file: Option<String>,
    /// `timestamp`.
    timestamp: Option<String>,
}

/// `TestLogger._instance`.
static STATE: Mutex<State> =
    Mutex::new(State { initialized: false, closed_log_dir: None, log_dir: None, log_file: None, timestamp: None });

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Handle to the `TestLogger` singleton (`TestLogger._instance`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestLogger {
    _private: (),
}

impl TestLogger {
    /// `TestLogger(log_dir=log_dir, use_exact_dir=use_exact_dir)`: the singleton, initialized
    /// unless it already is (then the arguments are ignored, as in Python).
    ///
    /// # Errors
    /// What Python's `__init__` raises: `print` (`UnicodeEncodeError` on a redirected
    /// stdout, D1), `os.makedirs` and `logging.FileHandler` `OSError`s. The attributes set
    /// before the failure stay set and the singleton stays uninitialized.
    pub fn new(log_dir: Option<&str>, use_exact_dir: bool) -> Result<Self, PyException> {
        import();
        let mut st = state();
        if !st.initialized {
            init(&mut st, log_dir, use_exact_dir)?;
        }
        Ok(Self { _private: () })
    }

    /// `TestLogger()`.
    ///
    /// # Errors
    /// As [`TestLogger::new`] when the singleton is not initialized.
    pub fn instance() -> Result<Self, PyException> {
        Self::new(None, false)
    }

    /// `get_logger()`: the `"test_logger"` logger.
    #[must_use]
    pub fn get_logger(&self) -> Logger {
        get_logger(LOGGER_NAME)
    }

    /// `get_log_dir()`.
    #[must_use]
    pub fn get_log_dir(&self) -> String {
        state().log_dir.clone().unwrap_or_default()
    }

    /// `get_log_file()`.
    #[must_use]
    pub fn get_log_file(&self) -> String {
        state().log_file.clone().unwrap_or_default()
    }

    /// `get_timestamp()`.
    #[must_use]
    pub fn get_timestamp(&self) -> String {
        state().timestamp.clone().unwrap_or_default()
    }

    /// `cleanup()`: flush, close and remove every handler, `logging.shutdown()`, then allow
    /// a later `TestLogger()` to re-initialize into the same folder.
    ///
    /// # Errors
    /// A handler's flush/close error or what `logging.shutdown()` lets escape (the state
    /// is then left as it was, as in Python).
    pub fn cleanup(&self) -> Result<(), PyException> {
        let logger = self.get_logger();
        for handler in logger.handlers() {
            handler.flush()?;
            handler.close()?;
            logger.remove_handler(&handler);
        }
        py_logging::shutdown()?;
        // Allow a later TestLogger() to rebuild handlers instead of returning
        // a logger that silently drops every record.
        let mut st = state();
        st.closed_log_dir = st.log_dir.clone();
        st.initialized = false;
        Ok(())
    }
}

/// `TestLogger.__init__` body after the `_initialized` check.
fn init(st: &mut State, log_dir: Option<&str>, use_exact_dir: bool) -> Result<(), PyException> {
    let mut log_dir: Option<String> = log_dir.map(str::to_owned);
    let mut use_exact_dir = use_exact_dir;
    if let Some(previous_dir) = st.closed_log_dir.as_deref().filter(|d| !d.is_empty())
        && log_dir.as_deref().is_none_or(str::is_empty)
    {
        // Re-initialised after cleanup(): keep writing to the same folder.
        log_dir = Some(previous_dir.to_owned());
        use_exact_dir = true;
    }
    st.log_dir.clone_from(&log_dir);
    // Python reference: cpact/utils/logger_utils.py:113
    py_sys::print(&["log_dir", log_dir.as_deref().unwrap_or("None")])?;
    let logger = get_logger(LOGGER_NAME);
    logger.set_level(DEBUG);
    logger.set_propagate(false); // Prevent duplicate output via root logger
    // Mask passwords/tokens in every record, whichever handler emits it.
    if !logger.filters().iter().any(|f| (&**f as &dyn Any).is::<RedactingFilter>()) {
        logger.add_filter(Arc::new(RedactingFilter));
    }
    // Determine log directory
    let timestamp = datetime_strftime(&datetime_now()?, TIMESTAMP_FORMAT)?;
    let dir = match log_dir.as_deref().filter(|d| !d.is_empty()) {
        Some(given) if use_exact_dir => {
            let abs = py_os_path::abspath(given)?;
            let reused = py_os_path::isdir(&abs);
            // Python reference: cpact/utils/logger_utils.py:125
            let kind = if reused { "existing" } else { "new" };
            py_sys::print(&[&format!("Using log override directory ({kind}): {abs}")])?;
            abs
        }
        None => {
            // Python reference: cpact/utils/logger_utils.py:129
            py_sys::print(&["No log directory provided. Using default."])?;
            py_os_path::join("logs", &[&format!("test_run_{timestamp}")])
        }
        Some(given) => {
            // Python reference: cpact/utils/logger_utils.py:132
            py_sys::print(&[&format!("Using provided log directory: {given}")])?;
            py_os_path::join(given, &[&format!("test_run_{timestamp}")])
        }
    };
    py_os::makedirs(&dir, true)?;

    let log_file = py_os_path::join(&dir, &[LOG_FILE_NAME]);
    st.timestamp = Some(timestamp);
    st.log_dir = Some(dir.clone());
    st.log_file = Some(log_file.clone());

    // Console handler
    let console_handler = StreamHandler::new(None);
    console_handler.core().set_level(INFO);
    console_handler.core().set_formatter(Some(Arc::new(ColoredFormatter::cpact_console()?)));
    logger.add_handler(console_handler);

    // File handler
    let file_handler = FileHandler::new(Path::new(&log_file), WriteMode::Append, Some(Encoding::Utf8), false)?;
    file_handler.core().set_level(DEBUG);
    file_handler.core().set_formatter(Some(Arc::new(Formatter::new(Some(FILE_FORMAT), None)?)));
    logger.add_handler(file_handler);

    // Python reference: cpact/utils/logger_utils.py:164-165
    logger.info(format!("\u{1f4c1} Log directory: {dir}"));
    logger.info(format!("\u{1f4dd} Logging to file: {log_file}"));

    st.initialized = true;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// JsonWriter
// ---------------------------------------------------------------------------------------

/// `JsonWriter(file_path)`: writes Python values as indented JSON inside a `with` block.
///
/// `with JsonWriter(p) as w: ...` is [`JsonWriter::new`] + [`JsonWriter::scope`] (or the
/// explicit [`JsonWriter::enter`] / [`JsonWriter::exit`] pair). Dropping a writer whose
/// file is still open closes it (Python's file finalizer), ignoring errors.
#[derive(Debug)]
pub struct JsonWriter {
    /// `self.file_path` as `str(Path(file_path))`.
    file_path: String,
    /// `self._file_handle`.
    file_handle: Option<TextIoWrapper>,
}

impl JsonWriter {
    /// `JsonWriter(file_path)`.
    #[must_use]
    pub fn new(file_path: &str) -> Self {
        Self { file_path: path_str(file_path), file_handle: None }
    }

    /// `str(writer.file_path)`.
    #[must_use]
    pub fn file_path(&self) -> &str {
        &self.file_path
    }

    /// `__enter__`: create the parent folders, open the file for writing (UTF-8).
    ///
    /// # Errors
    /// The `OSError` of `Path.mkdir` or `open()`.
    pub fn enter(&mut self) -> Result<&mut Self, PyException> {
        // Ensure the parent directory exists
        py_pathlib::mkdir(&py_pathlib::parent(&self.file_path), true, true)?;
        // Open the file and store the handle
        self.file_handle = Some(TextIoWrapper::open(Path::new(&self.file_path), WriteMode::Write, Some(Encoding::Utf8))?);
        Ok(self)
    }

    /// `__exit__`: close the file (the handle stays, closed).
    ///
    /// # Errors
    /// The close (flush) error.
    pub fn exit(&mut self) -> Result<(), PyException> {
        if let Some(handle) = &self.file_handle {
            handle.close()?;
        }
        Ok(())
    }

    /// `with self as w: body(w)`: `__enter__`, the body, then `__exit__` whether or not
    /// the body failed (an error from `__exit__` while the body's error propagates has it
    /// as context).
    ///
    /// # Errors
    /// The `__enter__` error, the body's error or the `__exit__` error.
    pub fn scope<T>(&mut self, body: impl FnOnce(&mut Self) -> Result<T, PyException>) -> Result<T, PyException> {
        let writer = self.enter()?;
        let result = body(writer);
        match (result, self.exit()) {
            (Ok(v), Ok(())) => Ok(v),
            (Ok(_), Err(e)) | (Err(e), Ok(())) => Err(e),
            (Err(body_err), Err(exit_err)) => Err(exit_err.with_context(body_err)),
        }
    }

    /// `write(data)`: `json.dump(data, fh, indent=4)` and a newline.
    ///
    /// Python's `json.dump` writes chunk by chunk, so a value that fails to serialize
    /// leaves the chunks before it in the file; here nothing of that call is written.
    ///
    /// # Errors
    /// `OSError: JsonWriter must be used within a 'with' statement.` outside a `with`
    /// block; `TypeError`/`ValueError`/`RecursionError` from the encoder; write errors.
    pub fn write(&self, data: &PyValue) -> Result<(), PyException> {
        let handle = match &self.file_handle {
            Some(h) if !h.closed() => h,
            // Python reference: cpact/utils/logger_utils.py:243
            _ => return Err(PyException::builtin("OSError", JSON_WRITER_MISUSE)),
        };
        // Use json.dump() to write the data to the file handle.
        // `indent=4` makes the JSON output human-readable.
        let text = py_json::dumps(data, &DumpOptions::indent(4)).map_err(|e| e.to_py_exception())?;
        handle.write(&text)?;
        // Add a newline for clean separation if writing multiple objects (optional)
        handle.write("\n")?;
        Ok(())
    }
}

impl Drop for JsonWriter {
    fn drop(&mut self) {
        if let Some(handle) = &self.file_handle {
            // The file object's finalizer closes it; errors are ignored there.
            let _ = handle.close();
        }
    }
}

// ---------------------------------------------------------------------------------------
// OCPTVFileWriter
// ---------------------------------------------------------------------------------------

/// `OCPTVFileWriter(test_logger, test_name)`: an `ocptv` writer appending each artifact
/// as one JSON line to `ocptv_<name>_<timestamp>.json` in the log folder (secrets
/// redacted) and logging key events to the `TestLogger` logger.
#[derive(Debug)]
pub struct OCPTVFileWriter {
    test_logger: TestLogger,
    test_name: PyValue,
    ocptv_file: String,
    logger: Logger,
}

impl OCPTVFileWriter {
    /// `OCPTVFileWriter(test_logger, test_name)` (`test_name` is whatever the scenario
    /// holds, e.g. `test_scenario.get("test_name")`).
    ///
    /// # Errors
    /// The `OSError` of `Path(ocptv_file).touch()`.
    pub fn new(test_logger: TestLogger, test_name: PyValue) -> Result<Self, PyException> {
        // Create OCP TV specific log file path
        let timestamp = test_logger.get_timestamp();
        // Python reference: cpact/utils/logger_utils.py:273-276
        let name = safe_filename(&test_name, DEFAULT_OCPTV_TEST_NAME, SAFE_FILENAME_MAX_LENGTH);
        let ocptv_file = py_os_path::join(&test_logger.get_log_dir(), &[&format!("ocptv_{name}_{timestamp}.json")]);
        let logger = test_logger.get_logger();
        // Ensure the file exists and is ready for writing
        py_pathlib::touch(&path_str(&ocptv_file))?;
        // Python reference: cpact/utils/logger_utils.py:284
        logger.info(format!("\u{1f527} OCP TV output file: {ocptv_file}"));
        Ok(Self { test_logger, test_name, ocptv_file, logger })
    }

    /// `OCPTVFileWriter(test_logger)` (`test_name="ocptv_test"`).
    ///
    /// # Errors
    /// As [`OCPTVFileWriter::new`].
    pub fn with_default_name(test_logger: TestLogger) -> Result<Self, PyException> {
        Self::new(test_logger, s(DEFAULT_OCPTV_TEST_NAME))
    }

    /// `writer.test_logger`.
    #[must_use]
    pub fn test_logger(&self) -> TestLogger {
        self.test_logger
    }

    /// `writer.test_name`.
    #[must_use]
    pub fn test_name(&self) -> &PyValue {
        &self.test_name
    }

    /// `writer.ocptv_file`.
    #[must_use]
    pub fn ocptv_file(&self) -> &str {
        &self.ocptv_file
    }

    /// `writer.logger`.
    #[must_use]
    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    /// The `try` body of `write`: `Err(Ok(e))` is the `json.JSONDecodeError` branch,
    /// `Err(Err(e))` the `except Exception` one.
    fn try_write(&self, buffer: &str) -> Result<(), Result<py_json::JsonDecodeError, PyException>> {
        // Parse JSON to validate and pretty-print if needed
        let mut json_data = match py_json::loads(buffer) {
            Ok(v) => v,
            Err(DecodeError::Json(e)) => return Err(Ok(e)),
            Err(e @ DecodeError::Recursion(_)) => return Err(Err(PyException::builtin("RecursionError", e.to_string()))),
        };
        let mut buffer = Cow::Borrowed(buffer);
        let redacted_data = redact_data(&json_data);
        if !json_values_equal(&redacted_data, &json_data) {
            buffer = Cow::Owned(py_json::dumps(&redacted_data, &DumpOptions::default()).map_err(|e| Err(e.to_py_exception()))?);
            json_data = redacted_data;
        }
        // Write to JSONL format (one JSON object per line)
        append_utf8(&self.ocptv_file, &[py_str::rstrip(&buffer), "\n"]).map_err(Err)?;
        // Also log key information to the main logger
        self.log_ocptv_event(&json_data);
        Ok(())
    }

    /// `_log_ocptv_event(json_data)`: log key OCP TV events; any exception is logged at
    /// DEBUG and swallowed.
    fn log_ocptv_event(&self, json_data: &PyValue) {
        if let Err(e) = self.try_log_ocptv_event(json_data) {
            // Python reference: cpact/utils/logger_utils.py:377
            self.logger.debug(format!("Error parsing OCP TV event for logging: {e}"));
        }
    }

    /// The `try` body of `_log_ocptv_event` (Python reference: logger_utils.py:325-374).
    fn try_log_ocptv_event(&self, json_data: &PyValue) -> Result<(), PyException> {
        // Log test run events
        if py_contains(json_data, "testRunArtifact")? {
            let artifact = py_getitem(json_data, "testRunArtifact")?;
            if py_contains(artifact, "testRunStart")? {
                let start_info = py_getitem(artifact, "testRunStart")?;
                let name = py_dict_get(start_info, "name", s("Unknown"))?;
                self.logger.info(format!("\u{1f680} Test Run Started: {}", fstr(&name)));
            } else if py_contains(artifact, "testRunEnd")? {
                let end_info = py_getitem(artifact, "testRunEnd")?;
                let status = py_dict_get(end_info, "status", s("Unknown"))?;
                let result = py_dict_get(end_info, "result", s("Unknown"))?;
                self.logger.info(format!("\u{2705} Test Run Ended: Status={}, Result={}", fstr(&status), fstr(&result)));
            }
        }
        // Log test step events
        else if py_contains(json_data, "testStepArtifact")? {
            let artifact = py_getitem(json_data, "testStepArtifact")?;
            let step_id = py_dict_get(artifact, "testStepId", s("Unknown"))?;

            if py_contains(artifact, "testStepStart")? {
                let start_info = py_getitem(artifact, "testStepStart")?;
                let name = py_dict_get(start_info, "name", PyValue::Str(format!("Step {}", fstr(&step_id))))?;
                self.logger.info(format!("\u{1f504} Test Step Started: {}", fstr(&name)));
            } else if py_contains(artifact, "testStepEnd")? {
                let end_info = py_getitem(artifact, "testStepEnd")?;
                let status = py_dict_get(end_info, "status", s("Unknown"))?;
                self.logger.info(format!(
                    "\u{23f9}\u{fe0f}  Test Step Ended: Step {}, Status={}",
                    fstr(&step_id),
                    fstr(&status)
                ));
            } else if py_contains(artifact, "diagnosis")? {
                let diagnosis = py_getitem(artifact, "diagnosis")?;
                let verdict = py_dict_get(diagnosis, "verdict", s("Unknown"))?;
                let diag_type = py_dict_get(diagnosis, "type", s("Unknown"))?;
                if diag_type == s("PASS") {
                    self.logger.info(format!("\u{2705} Diagnosis PASS: {}", fstr(&verdict)));
                } else {
                    self.logger.error(format!("\u{274c} Diagnosis FAIL: {}", fstr(&verdict)));
                }
            } else if py_contains(artifact, "measurement")? {
                let measurement = py_getitem(artifact, "measurement")?;
                let name = py_dict_get(measurement, "name", s("Unknown"))?;
                let value = py_dict_get(measurement, "value", s("Unknown"))?;
                let unit = py_dict_get(measurement, "unit", s(""))?;
                self.logger.debug(format!(
                    "\u{1f4ca} Measurement: {} = {} {}",
                    fstr(&name),
                    fstr(&value),
                    fstr(&unit)
                ));
            } else if py_contains(artifact, "error")? {
                let error = py_getitem(artifact, "error")?;
                let msg = py_dict_get(error, "message", s("Unknown error"))?;
                self.logger.error(format!("\u{1f6a8} Test Error: {}", fstr(&msg)));
            }
        }
        Ok(())
    }
}

impl Writer for OCPTVFileWriter {
    /// `write(buffer)`: every exception of the `try` body is logged and swallowed; only an
    /// `OSError` while writing the `# INVALID JSON:` line escapes (it is raised inside the
    /// `except json.JSONDecodeError` handler, which the sibling `except Exception` does not
    /// cover).
    fn write(&self, buffer: &str) -> Result<(), WriteError> {
        match self.try_write(buffer) {
            Ok(()) => Ok(()),
            Err(Ok(e)) => {
                // Python reference: cpact/utils/logger_utils.py:310
                self.logger.error(format!("Invalid JSON in OCP TV output: {e}"));
                // Still write the raw buffer for debugging
                // Python reference: cpact/utils/logger_utils.py:313
                append_utf8(&self.ocptv_file, &[&format!("# INVALID JSON: {}\n", redact(buffer))])
                    .map_err(|exc| WriteError { type_name: exc.python_type(), message: exc.message })
            }
            Err(Err(e)) => {
                // Python reference: cpact/utils/logger_utils.py:315
                self.logger.error(format!("Error writing OCP TV output: {e}"));
                Ok(())
            }
        }
    }
}

/// `a == b` for two values decoded by `json.loads`, where `b` came from `a` through
/// `redact_data` (unchanged parts are the same objects, so containers compare their
/// `NaN`s by identity: `json` returns one shared `NaN` object).
fn json_values_equal(a: &PyValue, b: &PyValue) -> bool {
    match (a, b) {
        (PyValue::Float(x), PyValue::Float(y)) if x.is_nan() && y.is_nan() => true,
        (PyValue::List(x), PyValue::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_values_equal(p, q))
        }
        (PyValue::Dict(x), PyValue::Dict(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| json_values_equal(v, w)))
        }
        // CATCH-ALL: scalars and mixed types use Python's `==`.
        _ => a == b,
    }
}

/// `item in container` for a `str` item and a value from `json.loads`.
fn py_contains(container: &PyValue, item: &str) -> Result<bool, PyException> {
    cpact_pyshim::py_ops::py_contains(container, &PyValue::Str(item.to_owned()))
}

/// `container[key]` for a `str` key.
fn py_getitem<'a>(container: &'a PyValue, key: &str) -> Result<&'a PyValue, PyException> {
    match container {
        PyValue::Dict(d) => {
            d.get(&StrKey(key)).ok_or_else(|| PyException::builtin("KeyError", py_fmt::str_repr(key)))
        }
        PyValue::Str(_) => Err(PyException::builtin("TypeError", "string indices must be integers, not 'str'")),
        PyValue::List(_) | PyValue::Tuple(_) => Err(PyException::builtin(
            "TypeError",
            format!("{} indices must be integers or slices, not str", container.type_name()),
        )),
        // CATCH-ALL: not subscriptable (unreachable after a successful `in`).
        other => {
            Err(PyException::builtin("TypeError", format!("'{}' object is not subscriptable", other.type_name())))
        }
    }
}

/// `obj.get(key, default)`.
fn py_dict_get(obj: &PyValue, key: &str, default: PyValue) -> Result<PyValue, PyException> {
    match obj {
        PyValue::Dict(d) => Ok(d.get(&StrKey(key)).cloned().unwrap_or(default)),
        // CATCH-ALL: only dicts have `.get`.
        other => Err(PyException::builtin(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", other.type_name()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(t: &str) -> PyValue {
        py_json::loads(t).unwrap()
    }

    #[test]
    fn python_container_ops() {
        assert!(py_contains(&parse("[\"a\", 1]"), "a").unwrap());
        assert!(py_contains(&parse("\"xab\""), "ab").unwrap());
        assert_eq!(
            py_contains(&PyValue::None, "a").unwrap_err().message,
            "argument of type 'NoneType' is not iterable"
        );
        assert_eq!(
            py_getitem(&parse("[1]"), "a").unwrap_err().message,
            "list indices must be integers or slices, not str"
        );
        assert_eq!(py_dict_get(&parse("1.5"), "a", PyValue::None).unwrap_err().message, "'float' object has no attribute 'get'");
    }

    #[test]
    fn nan_from_json_is_identical() {
        let a = parse("{\"v\": [NaN]}");
        assert!(json_values_equal(&redact_data(&a), &a));
        assert!(!json_values_equal(&parse("{\"password\": \"x\"}"), &redact_data(&parse("{\"password\": \"x\"}"))));
    }
}
