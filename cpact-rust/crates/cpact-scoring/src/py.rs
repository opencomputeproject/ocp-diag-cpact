// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Scoring-specific glue over `cpact_pyshim` builtins: the `AttributeError` of `x.get`
//! and the conversion of `cpact_pyshim::py_builtins::BuiltinError` into [`ScoringError`].
//! `float()`, int → float, `hash()`, `time.time()`, `str(Path(s))` and `Path.exists()`
//! come from `cpact_pyshim::{py_builtins, py_datetime, py_pathlib}`.

use crate::error::ScoringError;
use cpact_pyshim::py_builtins::BuiltinError;
use cpact_pyshim::value::PyValue;

/// `AttributeError` for `x.get` on a value without that attribute.
pub(crate) fn no_get_attribute(v: &PyValue) -> ScoringError {
    ScoringError::Attribute(format!("'{}' object has no attribute 'get'", v.tp_name()))
}

impl From<BuiltinError> for ScoringError {
    fn from(e: BuiltinError) -> Self {
        match e {
            BuiltinError::Type(m) => Self::Type(m),
            BuiltinError::Value(m) => Self::Value(m),
            BuiltinError::Overflow(m) => Self::Overflow(m),
        }
    }
}
