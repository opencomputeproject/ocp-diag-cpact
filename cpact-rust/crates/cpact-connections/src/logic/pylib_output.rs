// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Routing of library-originated output ([`crate::libevents`]) through `py_logging`,
//! the way the oracle's libraries and Python's `logging`/`warnings` modules do it.
//!
//! * [`LibraryEvent::Log`]: `logging.getLogger(name).log(level, message)`; with no
//!   handler on the logger chain the record reaches `logging.lastResort` (stderr,
//!   `%(message)s`, WARNING and above), as in Python.
//! * [`LibraryEvent::SshtunnelLoggerInstalled`]: `sshtunnel.create_logger()` (sshtunnel
//!   0.4.0+, oracle 0.5.1):
//!   ```python
//!   logger = logging.getLogger('sshtunnel.SSHTunnelForwarder')
//!   if not any(isinstance(x, logging.Handler) for x in logger.handlers):
//!       logger.setLevel(logging.ERROR)
//!       _add_handler(logger, handler=logging.StreamHandler(), loglevel=logging.ERROR)
//!   _check_paramiko_handlers(logger=logger)  # paramiko.transport.handlers = logger.handlers
//!   logging.captureWarnings(True)
//!   logging.getLogger('py.warnings').handlers.extend(logger.handlers)
//!   ```
//!   The `extend` runs on every `SSHTunnelForwarder(...)`, so `py.warnings` collects one
//!   more reference to the same handler each time (a warning is then printed once per
//!   tunnel created); reproduced with alias handlers ([`AliasHandler`]).
//! * [`LibraryEvent::Warning`]: `warnings.warn(message, category)` with urllib3's
//!   "always" filter for `SecurityWarning`s. Before `captureWarnings(True)`:
//!   `warnings.showwarning` writes `formatwarning(...)` to `sys.stderr`; after it:
//!   `logging._showwarning` logs `"%s"` with that text on `py.warnings` (adding a
//!   `NullHandler` first when it has none). The source line is urllib3's
//!   `warnings.warn(`; the `filename:lineno:` prefix carries the event's
//!   site-packages-relative path where Python prints the absolute one (accepted
//!   difference, decision D12).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::{self, ERROR, Formatter, Handler, HandlerCore, Level, LogRecord, NOTSET, StreamHandler};
use cpact_pyshim::py_sys;
use cpact_pyshim::value::PyValue;

use crate::libevents::{LibraryEvent, LibrarySink, LogLevel, PARAMIKO_TRANSPORT_LOGGER, SSHTUNNEL_LOG_FORMAT, SSHTUNNEL_LOGGER};

/// `logging._warnings_showwarning is not None` (`captureWarnings(True)` ran).
static CAPTURE_WARNINGS: AtomicBool = AtomicBool::new(false);

/// `py.warnings` logger name.
const PY_WARNINGS_LOGGER: &str = "py.warnings";
/// The source line `linecache` finds for urllib3's warning call.
const WARN_SOURCE_LINE: &str = "warnings.warn(";

/// The [`LibrarySink`] the real boundaries report to.
#[derive(Debug, Default, Clone, Copy)]
pub struct PyLoggingSink;

impl PyLoggingSink {
    /// The process-wide sink.
    #[must_use]
    pub fn shared() -> Arc<dyn LibrarySink> {
        static SINK: OnceLock<Arc<dyn LibrarySink>> = OnceLock::new();
        Arc::clone(SINK.get_or_init(|| Arc::new(Self)))
    }
}

impl LibrarySink for PyLoggingSink {
    fn emit(&self, event: LibraryEvent) {
        route(event);
    }
}

/// Route one library event (see the module docs).
pub fn route(event: LibraryEvent) {
    match event {
        LibraryEvent::Log { logger, level, message } => {
            py_logging::get_logger(&logger).log(level_of(level), &message);
        }
        LibraryEvent::SshtunnelLoggerInstalled => create_logger(),
        LibraryEvent::Warning { category, message, filename, lineno } => {
            show_warning(&category, &message, &filename, lineno);
        }
    }
}

fn level_of(level: LogLevel) -> Level {
    match level {
        LogLevel::Debug => Level::Debug,
        LogLevel::Info => Level::Info,
        LogLevel::Warning => Level::Warning,
        LogLevel::Error => Level::Error,
    }
}

/// `sshtunnel.create_logger()` with its defaults (module docs).
pub fn create_logger() {
    let logger = py_logging::get_logger(SSHTUNNEL_LOGGER);
    if logger.handlers().is_empty() {
        logger.set_level(ERROR);
        let handler = StreamHandler::new(None);
        // _add_handler: level ERROR > DEBUG → the short format.
        handler.core().set_level(ERROR);
        if let Ok(fmt) = Formatter::new(Some(SSHTUNNEL_LOG_FORMAT), None) {
            handler.core().set_formatter(Some(Arc::new(fmt)));
        }
        logger.add_handler(handler);
    }
    // _check_paramiko_handlers(logger=logger)
    let paramiko = py_logging::get_logger(PARAMIKO_TRANSPORT_LOGGER);
    if paramiko.handlers().is_empty() {
        for h in logger.handlers() {
            paramiko.add_handler(h);
        }
    }
    // logging.captureWarnings(True); pywarnings.handlers.extend(logger.handlers)
    CAPTURE_WARNINGS.store(true, Ordering::SeqCst);
    let pywarnings = py_logging::get_logger(PY_WARNINGS_LOGGER);
    for h in logger.handlers() {
        pywarnings.add_handler(Arc::new(AliasHandler { inner: h }));
    }
}

/// `warnings.formatwarning(message, category, filename, lineno, line)`.
#[must_use]
pub fn format_warning(category: &str, message: &str, filename: &str, lineno: u32) -> String {
    format!("{filename}:{lineno}: {category}: {message}\n  {WARN_SOURCE_LINE}\n")
}

/// `warnings.showwarning` (or `logging._showwarning` once captured).
pub fn show_warning(category: &str, message: &str, filename: &str, lineno: u32) {
    let text = format_warning(category, message, filename, lineno);
    if CAPTURE_WARNINGS.load(Ordering::SeqCst) {
        let logger = py_logging::get_logger(PY_WARNINGS_LOGGER);
        if logger.handlers().is_empty() {
            logger.add_handler(Arc::new(NullHandler { core: HandlerCore::new(NOTSET) }));
        }
        logger.log_args(Level::Warning, "%s", &[PyValue::Str(text)]);
    } else {
        // warnings._showwarnmsg_impl: `file.write(text)`; OSError is ignored.
        let _ = py_sys::stderr().write(&text);
    }
}

/// A second reference to `inner` in a logger's handler list (Python's list `extend`
/// does not de-duplicate; `Logger::add_handler` does).
struct AliasHandler {
    inner: Arc<dyn Handler>,
}

impl Handler for AliasHandler {
    fn core(&self) -> &HandlerCore {
        self.inner.core()
    }

    fn emit(&self, record: &mut LogRecord) -> Result<(), PyException> {
        self.inner.emit(record)
    }

    fn flush(&self) -> Result<(), PyException> {
        self.inner.flush()
    }

    fn close(&self) -> Result<(), PyException> {
        self.inner.close()
    }

    fn repr(&self) -> String {
        self.inner.repr()
    }

    fn format(&self, record: &mut LogRecord) -> Result<String, PyException> {
        self.inner.format(record)
    }
}

/// `logging.NullHandler`.
struct NullHandler {
    core: HandlerCore,
}

impl Handler for NullHandler {
    fn core(&self) -> &HandlerCore {
        &self.core
    }

    fn emit(&self, _record: &mut LogRecord) -> Result<(), PyException> {
        Ok(())
    }

    fn handle(&self, _record: &mut LogRecord) -> Result<bool, PyException> {
        Ok(true)
    }

    /// `Handler.__repr__`: `'<%s (%s)>' % (self.__class__.__name__, level)`.
    fn repr(&self) -> String {
        format!("<NullHandler ({})>", py_logging::get_level_name(self.core.level()))
    }
}

/// Whether `captureWarnings(True)` has run (tests).
#[must_use]
pub fn warnings_captured() -> bool {
    CAPTURE_WARNINGS.load(Ordering::SeqCst)
}
