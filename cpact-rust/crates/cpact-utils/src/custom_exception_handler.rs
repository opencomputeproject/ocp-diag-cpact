// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python reference: `cpact/utils/custom_exception_handler.py`.
//!
//! Decision D11: Python's frames (file paths, line numbers, source lines) cannot be
//! reproduced. The banner, the `Type`/`Message` lines, every `Traceback (most recent
//! call last):` header, the chaining messages and each final `Type: message` line are
//! printed exactly; the frame lines (in "Stack Trace" and in the full traceback) are
//! printed only for frames the [`PyException`] carries (none in Rust code).
//!
//! `datetime.datetime.now()` is the host's local time (`cpact_pyshim::py_datetime`); the
//! value is masked by the golden `log-timestamp` rule.

use cpact_pyshim::py_datetime::{datetime_now, datetime_strftime};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_sys;

use crate::redaction::redact;

/// `CustomExceptionHandler` (static methods only).
#[derive(Debug, Clone, Copy, Default)]
pub struct CustomExceptionHandler;

impl CustomExceptionHandler {
    /// `CustomExceptionHandler.format_exception(exc)`.
    ///
    /// # Errors
    /// What `datetime.datetime.now().strftime(...)` raises (unreachable for a sane clock).
    pub fn format_exception(exc: &PyException) -> Result<String, PyException> {
        // Python reference: cpact/utils/custom_exception_handler.py:13
        let timestamp = datetime_strftime(&datetime_now()?, "%Y-%m-%d %H:%M:%S")?;
        Ok(Self::format_exception_at(exc, &timestamp))
    }

    /// [`Self::format_exception`] with a given `Time` value.
    #[must_use]
    pub fn format_exception_at(exc: &PyException, timestamp: &str) -> String {
        let rule = "\u{2550}".repeat(100);
        let mut lines: Vec<String> = vec![
            rule.clone(),
            "\u{1f4a5}  APPLICATION CRASHED".to_owned(),
            format!("\u{1f552}  Time      : {timestamp}"),
            format!("\u{2757}  Type      : {}", exc.type_name()),
            format!("\u{1f4c4}  Message   : {}", exc.message),
            String::new(),
            "\u{1f4cc}  Stack Trace:".to_owned(),
            String::new(),
        ];
        for frame in &exc.frames {
            lines.push(format!("  \u{27a4} File: {}", frame.filename));
            lines.push(format!("    Line: {}", frame.lineno));
            lines.push(format!("    Func: {}", frame.name));
            if !frame.line.is_empty() {
                lines.push(format!("    Code: {}", frame.line));
            }
            lines.push(String::new());
        }
        lines.push("\u{1f9e8}  Full Traceback:".to_owned());
        lines.push(String::new());
        // "".join(traceback.format_exception(type(exc), exc, tb))
        lines.push(exc.format_traceback());
        lines.push(rule);
        lines.join("\n")
    }

    /// `CustomExceptionHandler.print_exception(exc)`:
    /// `print(redact(format_exception(exc)), file=sys.stderr)`.
    ///
    /// # Errors
    /// The exception formatting or writing to `sys.stderr` raised (Python lets it propagate).
    pub fn print_exception(exc: &PyException) -> Result<(), PyException> {
        let text = Self::format_exception(exc)?;
        py_sys::eprint(&[&redact(&text)]).map_err(PyException::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_and_banner() {
        let inner = PyException::new("yaml.scanner", "ScannerError", "bad");
        let outer = PyException::builtin("ValueError", "Invalid YAML format in x: bad").with_context(inner);
        assert_eq!(
            outer.format_traceback(),
            "Traceback (most recent call last):\nyaml.scanner.ScannerError: bad\n\nDuring handling of the above \
             exception, another exception occurred:\n\nTraceback (most recent call last):\nValueError: Invalid \
             YAML format in x: bad\n"
        );
        let text = CustomExceptionHandler::format_exception_at(&outer, "2026-01-01 00:00:00");
        assert!(text.starts_with(&"\u{2550}".repeat(100)));
        assert!(text.ends_with(&format!("bad\n\n{}", "\u{2550}".repeat(100))));
        let now = CustomExceptionHandler::format_exception(&outer).unwrap();
        assert_eq!(now.lines().nth(2).map(str::len), Some("\u{1f552}  Time      : 2026-01-01 00:00:00".len()));
    }
}
