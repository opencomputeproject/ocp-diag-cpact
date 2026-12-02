// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/analysis/analysis_factory.py` (`AnalysisFactory`).

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::value::PyValue;

use super::base_analysis::Analysis;
use super::diagnostic_analysis::DiagnosticAnalysis;
use super::output_analysis::OutputAnalysis;

/// The class `AnalysisFactory.get_analyzer` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalyzerClass {
    /// `OutputAnalysis`.
    OutputAnalysis,
    /// `DiagnosticAnalysis`.
    DiagnosticAnalysis,
}

impl AnalyzerClass {
    /// `analyzer_cls(rules, step_id=step_id)`.
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn instantiate(self, rules: PyValue, step_id: PyValue) -> Result<Box<dyn Analysis>, PyException> {
        Ok(match self {
            Self::OutputAnalysis => Box::new(OutputAnalysis::new(rules, step_id)?),
            Self::DiagnosticAnalysis => Box::new(DiagnosticAnalysis::new(rules, step_id)?),
        })
    }

    /// `cls.__name__`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::OutputAnalysis => "OutputAnalysis",
            Self::DiagnosticAnalysis => "DiagnosticAnalysis",
        }
    }
}

/// `class AnalysisFactory`. Python reference: cpact/analysis/analysis_factory.py:38
#[derive(Debug, Clone, Copy, Default)]
pub struct AnalysisFactory;

impl AnalysisFactory {
    /// `AnalysisFactory.get_analyzer(analysis_type)`.
    /// Python reference: cpact/analysis/analysis_factory.py:39
    ///
    /// # Errors
    /// `ValueError: Unknown analysis type: <type>`.
    pub fn get_analyzer(analysis_type: &str) -> Result<AnalyzerClass, PyException> {
        match analysis_type {
            "output_analysis" => Ok(AnalyzerClass::OutputAnalysis),
            "diagnostic_analysis" => Ok(AnalyzerClass::DiagnosticAnalysis),
            // Python reference: cpact/analysis/analysis_factory.py:58
            other => Err(PyException::builtin("ValueError", format!("Unknown analysis type: {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_names_and_errors() {
        assert_eq!(AnalysisFactory::get_analyzer("output_analysis").unwrap().name(), "OutputAnalysis");
        assert_eq!(AnalysisFactory::get_analyzer("diagnostic_analysis").unwrap().name(), "DiagnosticAnalysis");
        assert_eq!(
            AnalysisFactory::get_analyzer("x").unwrap_err().final_line(),
            "ValueError: Unknown analysis type: x"
        );
    }
}
