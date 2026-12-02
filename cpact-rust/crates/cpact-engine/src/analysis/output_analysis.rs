// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/analysis/output_analysis.py` (`OutputAnalysis`).
//!
//! Note: CPACT's only caller (`CommandExecutor.output_analysis`) calls
//! `analyzer.analyze(output, self.context)` without `validator_type`, which raises
//! `TypeError` before this method runs; the method is still translated in full.

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_ops::py_len;
use cpact_pyshim::value::{PyDict, PyValue};
use cpact_results::result_builder::{ResultCollector, lock as rc_lock};
use cpact_utils::regex_guard::{check_input_size_value, compile_recipe_regex_value, timed_match};

use super::base_analysis::{Analysis, AnalysisOutput, BaseAnalysis};
use crate::core::context::Context;
use crate::pyobj::{PyResultExt as _, fstr, getitem, iterate, key_of};

/// `class OutputAnalysis(BaseAnalysis)`. Python reference: cpact/analysis/output_analysis.py:39
#[derive(Debug, Clone)]
pub struct OutputAnalysis {
    pub base: BaseAnalysis,
}

impl OutputAnalysis {
    /// `OutputAnalysis(rules, step_id=None)`. Python reference: cpact/analysis/output_analysis.py:40
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(rules: PyValue, step_id: PyValue) -> Result<Self, PyException> {
        Ok(Self { base: BaseAnalysis::new(rules, step_id)? })
    }
}

/// `pattern.search(output)` (`TypeError` for a non-`str` subject).
fn search(re: &cpact_pyshim::py_re::Regex, output: &PyValue) -> Result<bool, PyException> {
    match output {
        PyValue::Str(text) => match re.search(text) {
            Ok(m) => Ok(m.is_some()),
            Err(e) => Err(cpact_utils::regex_guard::RegexGuardError::from_match_error(&e)).py(),
        },
        // CATCH-ALL: `re` only searches str (bytes do not occur in CPACT).
        other => Err(PyException::builtin(
            "TypeError",
            format!("expected string or bytes-like object, got '{}'", other.tp_name()),
        )),
    }
}

impl Analysis for OutputAnalysis {
    /// `analyze(output, context, validator_type)`.
    /// Python reference: cpact/analysis/output_analysis.py:54
    fn analyze(&self, output: &PyValue, context: &Context, _validator_type: &PyValue) -> Result<AnalysisOutput, PyException> {
        let logger = &self.base.logger;
        let mut results = Vec::new();
        // Python reference: cpact/analysis/output_analysis.py:67
        logger.info(format!("\u{1f50d} Analyzing output with {} rules", py_len(&self.base.rules)?));
        check_input_size_value(output, "output analysis input").py()?;
        for rule in iterate(&self.base.rules)? {
            logger.info("---------------- Applying Rule ----------------");
            logger.info(format!("\u{1f50d} Applying rule: {}", fstr(&rule)));
            let pattern = getitem(&rule, "regex")?;
            let key = getitem(&rule, "parameter_to_set")?;
            let matched = timed_match(&format!("output_analysis {}", py_fmt::repr(&pattern)), || {
                let re = compile_recipe_regex_value(&pattern, None).py()?;
                search(&re, output)
            })?;
            let value = PyValue::Bool(matched);
            // Python reference: cpact/analysis/output_analysis.py:78
            logger.info(format!("\u{1f50d} Matched '{}' \u{2192} {} \u{2192} set {}", fstr(&pattern), fstr(&value), fstr(&key)));
            let test_id = context.get_py("test_id");
            context.update_diagnostic_context(&test_id, &self.base.step_id, &key, &value)?;
            logger.debug(format!(
                "\u{1f50d} Updated diagnostic context: {}",
                py_fmt::str(&PyValue::Dict(context.get_diagnostic_context()))
            ));
            let rc = ResultCollector::get_instance()?;
            rc_lock(&rc).add_diagnostic_keys(&test_id, &self.base.step_id, &key, &value)?;
            logger.debug(format!("\u{1f50d} Added diagnostic key: {} = {}", fstr(&key), fstr(&value)));
            let keys = rc_lock(&ResultCollector::get_instance()?).get_diagnostic_keys(&context.get_py("test_id"))?;
            logger.info(format!("\u{1f50d} Diagnostic codes: {}", fstr(&keys)));
            logger.info("---------------- Diagnostic Keys ----------------");
            let mut entry = PyDict::new();
            entry.insert(key_of(&key)?, value);
            results.push(PyValue::Dict(entry));
        }
        Ok(AnalysisOutput::List(results))
    }
}
