// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Output the Python *libraries* produce on their own (not CPACT code): `logging`
//! records from library loggers and `warnings.warn` calls.
//!
//! These reach stderr in the oracle and are therefore part of the output contract, but
//! their final form depends on process-wide Python logging state (handlers installed by
//! `sshtunnel.create_logger`, `logging.lastResort`, `logging.captureWarnings`). The
//! boundary impls only *report* them through a [`LibrarySink`]; the formatting and
//! routing state machine belongs to the logging port (Phase 3/4). Facts the sink needs:
//!
//! - Loggers `paramiko.transport` and `sshtunnel.SSHTunnelForwarder` have no handlers
//!   until the first `SSHTunnelForwarder(...)` (CPACT never passes `logger=`), so their
//!   WARNING+ records go to `logging.lastResort` (stderr, format `%(message)s`).
//! - `SSHTunnelForwarder.__init__` → `create_logger()` installs one stderr
//!   `StreamHandler` (level ERROR, format [`SSHTUNNEL_LOG_FORMAT`]) on
//!   `sshtunnel.SSHTunnelForwarder`, shares it with `paramiko.transport` when that
//!   logger has no handlers, and calls `logging.captureWarnings(True)` (from then on
//!   warnings go to logger `py.warnings`, which also gets the handler) — reported as
//!   [`LibraryEvent::SshtunnelLoggerInstalled`].
//! - urllib3 makes `InsecureRequestWarning` "always" shown (`SecurityWarning` filter);
//!   before `captureWarnings(True)` it prints as `{filename}:{lineno}: {category}:
//!   {message}\n  warnings.warn(\n` (Python `warnings.formatwarning`).
//!
//! Verified against the oracle (`requests` 2.33.0 / `urllib3` 2.8.0 / `sshtunnel`
//! 0.5.1 / `paramiko` 4.0.0) for the messages listed at each emitting site.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// `sshtunnel._add_handler` format for a handler above DEBUG.
pub const SSHTUNNEL_LOG_FORMAT: &str = "%(asctime)s| %(levelname)-8s| %(message)s";

/// Logger name sshtunnel creates.
pub const SSHTUNNEL_LOGGER: &str = "sshtunnel.SSHTunnelForwarder";
/// paramiko's transport logger.
pub const PARAMIKO_TRANSPORT_LOGGER: &str = "paramiko.transport";

/// Python `logging` level (numeric values as in Python).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum LogLevel {
    Debug = 10,
    Info = 20,
    Warning = 30,
    Error = 40,
}

impl LogLevel {
    /// `record.levelname`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warning => "WARNING",
            Self::Error => "ERROR",
        }
    }
}

/// One library-originated output event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LibraryEvent {
    /// `logging.getLogger(logger).log(level, message)` inside the library.
    Log { logger: String, level: LogLevel, message: String },
    /// `warnings.warn(message, category)` inside the library; `filename` is relative
    /// to `site-packages` (Python prints the absolute path), `lineno` is the oracle's.
    Warning { category: String, message: String, filename: String, lineno: u32 },
    /// `sshtunnel.create_logger()` side effects ran (see module docs).
    SshtunnelLoggerInstalled,
}

impl LibraryEvent {
    /// A library log record.
    #[must_use]
    pub fn log(logger: &str, level: LogLevel, message: impl Into<String>) -> Self {
        Self::Log { logger: logger.to_owned(), level, message: message.into() }
    }
}

/// Receives library events (real impls emit; replay impls re-emit recorded ones).
pub trait LibrarySink: Send + Sync {
    fn emit(&self, event: LibraryEvent);
}

/// A sink that keeps every event (default for tests and for record mode).
#[derive(Debug, Default)]
pub struct CollectingSink {
    events: Mutex<Vec<LibraryEvent>>,
}

impl CollectingSink {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything emitted so far (drained).
    pub fn take(&self) -> Vec<LibraryEvent> {
        std::mem::take(&mut *self.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

impl LibrarySink for CollectingSink {
    fn emit(&self, event: LibraryEvent) {
        self.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(event);
    }
}

/// Emit to an optional sink.
pub(crate) fn emit(sink: Option<&std::sync::Arc<dyn LibrarySink>>, event: LibraryEvent) {
    if let Some(s) = sink {
        s.emit(event);
    }
}

/// Forwards to `downstream` and keeps a copy, so a recording wrapper can attribute
/// the events a real impl emitted during one call (`drain` before and after).
#[derive(Default)]
pub struct TeeSink {
    downstream: Option<std::sync::Arc<dyn LibrarySink>>,
    buffer: Mutex<Vec<LibraryEvent>>,
}

impl TeeSink {
    #[must_use]
    pub fn new(downstream: Option<std::sync::Arc<dyn LibrarySink>>) -> Self {
        Self { downstream, buffer: Mutex::new(Vec::new()) }
    }

    /// Events since the last drain.
    pub fn drain(&self) -> Vec<LibraryEvent> {
        std::mem::take(&mut *self.buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

impl LibrarySink for TeeSink {
    fn emit(&self, event: LibraryEvent) {
        self.buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(event.clone());
        emit(self.downstream.as_ref(), event);
    }
}
