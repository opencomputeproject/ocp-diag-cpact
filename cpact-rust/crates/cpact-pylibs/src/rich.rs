// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of the `rich` 13.9.4 subset CPACT uses: `Console()` and `console.print(...)` of
//! markup strings, blank lines and a `Table(box=HEAVY_HEAD)` with string cells
//! (`cpact/scoring/score_result.py`: `ScorePrinter.__init__`, `build_table`,
//! `pretty_print`).
//!
//! Output text is exact for every console configuration; styles become SGR escape codes
//! only when the console has a color system (a terminal). The legacy Windows console
//! path (`LegacyWindowsTerm`) writes the same text without escape codes; its console
//! attribute calls are not reproduced (colors only).
//!
//! Data tables (cell widths, emoji codes, color names, palettes, default theme) are
//! generated from the oracle's rich by `tools/oracle/capture_table_cases.py
//! --emit-rich-tables`.

mod cells;
mod console;
mod segment;
mod style;
mod table;
#[rustfmt::skip]
pub mod tables;
mod text;

use std::fmt;

pub use console::{Console, ConsoleEnvironment, ConsoleState, ENCODE_ERROR_HINT, Output, detect};
pub use segment::VerticalAlign;
pub use style::ColorSystem;
pub use table::{BoxKind, ColumnOptions, Table};
pub use text::{Justify, Overflow};

/// A Python exception raised inside rich, e.g. `rich.errors.MarkupError` or a builtin
/// `ValueError`. `Display` is the traceback's last line (`"rich.errors.MarkupError: ..."`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RichError {
    /// `type(exc).__module__` for non-builtin exceptions (`"rich.errors"`).
    pub module: Option<&'static str>,
    /// `type(exc).__name__`
    pub python_type: &'static str,
    /// `str(exc)`
    pub message: String,
}

impl RichError {
    pub(crate) fn rich(python_type: &'static str, message: impl Into<String>) -> Self {
        Self { module: Some("rich.errors"), python_type, message: message.into() }
    }

    pub(crate) fn builtin(python_type: &'static str, message: impl Into<String>) -> Self {
        Self { module: None, python_type, message: message.into() }
    }

    pub(crate) fn from_re(err: cpact_pyshim::py_re::ReError) -> Self {
        Self { module: None, python_type: err.python_type().unwrap_or("RegexLimitError"), message: err.to_string() }
    }
}

impl fmt::Display for RichError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.module {
            Some(m) => write!(f, "{m}.{}: {}", self.python_type, self.message),
            None => write!(f, "{}: {}", self.python_type, self.message),
        }
    }
}

impl std::error::Error for RichError {}

#[cfg(test)]
mod tests {
    use super::RichError;
    use cpact_pyshim::py_re::ReError;

    /// `from_re` has no Python counterpart: rich's own regexes cannot fail in CPython; the
    /// port's engine can run out of budget (`ReError::Limit`), reported as CPACT's
    /// `RegexLimitError`, without a module (Display = `"Type: message"`).
    #[test]
    fn from_re_maps_engine_limits_and_re_errors() {
        let e = RichError::from_re(ReError::Limit("backtrack limit".to_owned()));
        assert_eq!(e, RichError {
            module: None,
            python_type: "RegexLimitError",
            message: "regex evaluation limit exceeded: backtrack limit".to_owned(),
        });
        assert_eq!(e.to_string(), "RegexLimitError: regex evaluation limit exceeded: backtrack limit");
        let e = RichError::from_re(ReError::Index("no such group".to_owned()));
        assert_eq!((e.module, e.python_type), (None, "IndexError"));
        assert_eq!(e.to_string(), "IndexError: no such group");
    }
}
