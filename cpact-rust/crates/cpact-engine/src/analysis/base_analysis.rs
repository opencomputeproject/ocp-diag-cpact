// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/analysis/base_analysis.py` (`BaseAnalysis`).
//!
//! The abstract base class becomes the [`Analysis`] trait plus the shared
//! [`BaseAnalysis`] state (`rules`, `step_id`, `logger`).

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::value::{PyDict, PyValue};
use cpact_utils::logger_utils::TestLogger;

use crate::core::context::Context;

/// What `analyze` returns.
#[derive(Debug, Clone)]
pub enum AnalysisOutput {
    /// A list (`OutputAnalysis`: `[{key: value}, ...]`).
    List(Vec<PyValue>),
    /// A `collections.defaultdict(list)` (`DiagnosticAnalysis`).
    DefaultDictList(PyDict),
}

impl AnalysisOutput {
    /// `str(result)` (f-string field).
    #[must_use]
    pub fn py_str(&self) -> String {
        match self {
            Self::List(items) => py_fmt::repr(&PyValue::List(items.clone())),
            // repr(defaultdict(list, d)) == "defaultdict(<class 'list'>, " + repr(d) + ")"
            Self::DefaultDictList(d) => format!("defaultdict(<class 'list'>, {})", py_fmt::repr(&PyValue::Dict(d.clone()))),
        }
    }
}

/// `class BaseAnalysis(ABC)`: the attributes every analysis has.
/// Python reference: cpact/analysis/base_analysis.py:36
#[derive(Debug, Clone)]
pub struct BaseAnalysis {
    /// `self.rules`.
    pub rules: PyValue,
    /// `self.step_id`.
    pub step_id: PyValue,
    /// `self.logger`.
    pub logger: Logger,
}

impl BaseAnalysis {
    /// `BaseAnalysis.__init__(rules, step_id)`.
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(rules: PyValue, step_id: PyValue) -> Result<Self, PyException> {
        Ok(Self { rules, step_id, logger: TestLogger::instance()?.get_logger() })
    }
}

/// `BaseAnalysis.analyze` (abstract).
pub trait Analysis {
    /// `analyze(output, context, validator_type)`.
    ///
    /// # Errors
    /// The exceptions Python lets escape.
    fn analyze(&self, output: &PyValue, context: &Context, validator_type: &PyValue) -> Result<AnalysisOutput, PyException>;
}
