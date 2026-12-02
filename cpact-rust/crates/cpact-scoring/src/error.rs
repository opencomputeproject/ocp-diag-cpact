// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The exceptions `cpact/scoring/{score_manager,score_models}.py` raise or let escape.
//!
//! `Display` equals Python's `str(exc)`; [`ScoringError::python_type`] is the type name a
//! traceback prints on its last line (`ValueError`, `json.decoder.JSONDecodeError`, ...).

use cpact_pyshim::py_exception::{PyException, ToPyException};
use cpact_pyshim::py_fmt::str_repr;
use cpact_pyshim::py_io::TextIoError;
use cpact_pyshim::py_json::JsonDecodeError;

/// A Python exception raised by the scoring modules.
#[derive(Debug, thiserror::Error)]
pub enum ScoringError {
    /// `ValueError(msg)`.
    #[error("{0}")]
    Value(String),
    /// `raise ValueError(msg) from exc` for a `json.JSONDecodeError` (`load_config`): the
    /// traceback prints the decode error first, then "The above exception was the direct
    /// cause of the following exception:".
    #[error("{message}")]
    ValueFromJson { message: String, cause: JsonDecodeError },
    /// `KeyError(msg)`: `str(KeyError("x"))` is `repr("x")`.
    #[error("{}", str_repr(.0))]
    Key(String),
    /// `TypeError(msg)` (`float(None)`, `unhashable type`, `not iterable`).
    #[error("{0}")]
    Type(String),
    /// `AttributeError(msg)` (`.get` on a non-dict config value).
    #[error("{0}")]
    Attribute(String),
    /// `OverflowError("int too large to convert to float")`.
    #[error("{0}")]
    Overflow(String),
    /// `FileNotFoundError(msg)` raised by `ProfileEngine._load_rules`.
    #[error("{0}")]
    FileNotFound(String),
    /// `json.JSONDecodeError` escaping `ProfileEngine._load_rules` (not caught there).
    #[error(transparent)]
    JsonDecode(#[from] JsonDecodeError),
    /// `RecursionError(msg)`.
    #[error("{0}")]
    Recursion(String),
    /// `OSError` / `UnicodeDecodeError` from `Path.exists()` (`os.stat`, Win32 form) /
    /// `Path.read_text()` (`open()`, C runtime form); `str(e)` names the file.
    #[error(transparent)]
    Io(#[from] TextIoError),
}

impl ScoringError {
    /// The exception type as Python's traceback prints it (`module.QualName` unless the
    /// module is `builtins`).
    #[must_use]
    pub fn python_type(&self) -> &'static str {
        match self {
            Self::Value(_) | Self::ValueFromJson { .. } => "ValueError",
            Self::Key(_) => "KeyError",
            Self::Type(_) => "TypeError",
            Self::Attribute(_) => "AttributeError",
            Self::Overflow(_) => "OverflowError",
            Self::FileNotFound(_) => "FileNotFoundError",
            Self::JsonDecode(_) => "json.decoder.JSONDecodeError",
            Self::Recursion(_) => "RecursionError",
            Self::Io(e) => e.python_type(),
        }
    }
}

impl ToPyException for ScoringError {
    fn to_py_exception(&self) -> PyException {
        if let Self::Io(e) = self {
            return e.to_py_exception();
        }
        if let Self::ValueFromJson { message, cause } = self {
            let cause = Self::JsonDecode(cause.clone()).to_py_exception();
            return PyException::builtin("ValueError", message.clone()).with_cause(cause);
        }
        let ty = self.python_type();
        let (module, qualname) = ty.rsplit_once('.').unwrap_or(("builtins", ty));
        PyException::new(module, qualname, self.to_string())
    }
}
