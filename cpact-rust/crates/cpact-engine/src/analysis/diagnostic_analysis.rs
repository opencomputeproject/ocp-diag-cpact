// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/analysis/diagnostic_analysis.py` (`DiagnosticAnalysis`).
//!
//! `analyze` returns the last rule's `defaultdict(list)` (Python rebinds
//! `diagnostics_map` per rule and returns it after the loop): its repr is
//! `defaultdict(<class 'list'>, {...})` ([`AnalysisOutput::DefaultDictList`]). With no
//! rules at all Python raises `UnboundLocalError` at the `return`.

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_json;
use cpact_pyshim::py_re::Flags;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use cpact_results::result_builder::{ResultCollector, lock as rc_lock};
use cpact_utils::json_validator::JsonValidator;
use cpact_utils::regex_guard::{RegexGuardError, check_input_size_value, compile_recipe_regex_value, timed_match};

use super::base_analysis::{Analysis, AnalysisOutput, BaseAnalysis};
use crate::core::context::Context;
use crate::pyobj::{PyResultExt as _, eq_str, fstr, get, iterate, key_of, s};

/// `class DiagnosticAnalysis(BaseAnalysis)`. Python reference: cpact/analysis/diagnostic_analysis.py:46
#[derive(Debug, Clone)]
pub struct DiagnosticAnalysis {
    pub base: BaseAnalysis,
}

/// `json.loads(x)` for any value.
fn json_loads(v: &PyValue) -> Result<PyValue, PyException> {
    match v {
        PyValue::Str(text) => py_json::loads(text).py(),
        // CATCH-ALL: json.loads accepts only str/bytes/bytearray.
        other => Err(PyException::builtin(
            "TypeError",
            format!("the JSON object must be str, bytes or bytearray, not {}", other.tp_name()),
        )),
    }
}

/// `x in d` on a dict (hashes `x`).
fn dict_contains(d: &PyDict, x: &PyValue) -> Result<bool, PyException> {
    Ok(d.contains_key(&key_of(x)?))
}

impl DiagnosticAnalysis {
    /// `DiagnosticAnalysis(rules, step_id)`. Python reference: cpact/analysis/diagnostic_analysis.py:47
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(rules: PyValue, step_id: PyValue) -> Result<Self, PyException> {
        Ok(Self { base: BaseAnalysis::new(rules, step_id)? })
    }

    /// `search_and_manage(regex_key, log_data, entry, diagnostics_map)`: returns
    /// `dict(diagnostics_map)` (the caller's `defaultdict` is updated in place).
    /// Python reference: cpact/analysis/diagnostic_analysis.py:158
    ///
    /// # Errors
    /// `RegexLimitError`/`re` errors, `TypeError` for unhashable codes, `KeyError`.
    pub fn search_and_manage(
        &self,
        regex_key: &PyValue,
        log_data: &PyValue,
        entry: &PyValue,
        diagnostics_map: &mut PyDict,
    ) -> Result<PyDict, PyException> {
        let pattern = compile_recipe_regex_value(regex_key, Some(Flags::DOTALL | Flags::MULTILINE)).py()?;
        let PyValue::Str(text) = log_data else {
            return Err(PyException::builtin(
                "TypeError",
                format!("expected string or bytes-like object, got '{}'", log_data.tp_name()),
            ));
        };
        // with timed_match(...): matches = list(pattern.finditer(log_data))
        let matches = timed_match(&format!("diagnostic rule {}", py_fmt::repr(regex_key)), || {
            pattern.finditer(text).collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| RegexGuardError::from_match_error(&e))
        .py()?;
        let entry_dict = entry.as_dict();
        let entry_code = entry_dict.and_then(|d| d.get(&StrKey("diagnostic_result_code")).cloned());
        for m in &matches {
            let matched_groups: PyDict = m
                .groupdict()
                .into_iter()
                .map(|(k, v)| (PyKey::str(k), v.map_or(PyValue::None, s)))
                .collect();
            let all_groups: Vec<PyValue> = m.groups().into_iter().map(|g| g.map_or(PyValue::None, s)).collect();
            let mut diagnostic_result_code = PyValue::None;
            // "diagnostic_result_code" in entry (entry is a dict in every caller)
            if let Some(code) = &entry_code {
                if dict_contains(&matched_groups, code)? {
                    // CASE 1: diagnostic_result_code refers to a named regex group
                    diagnostic_result_code = matched_groups.get(&key_of(code)?).cloned().unwrap_or(PyValue::None);
                } else {
                    // CASE 2: diagnostic_result_code is a fixed value
                    diagnostic_result_code = code.clone();
                }
            } else if !matched_groups.is_empty() {
                // CASE 3: no explicit code, try to infer from first group
                diagnostic_result_code = s(&fstr(matched_groups.values().next().unwrap_or(&PyValue::None)));
            } else if !all_groups.is_empty() {
                let diag_tuple: Vec<PyValue> = all_groups.iter().filter(|g| g.is_truthy()).cloned().collect();
                diagnostic_result_code = if diag_tuple.len() >= 2 {
                    s(&fstr(&PyValue::Tuple(diag_tuple)))
                } else {
                    s(&fstr(all_groups.first().unwrap_or(&PyValue::None)))
                };
            }
            if !diagnostic_result_code.is_truthy() {
                continue;
            }
            // Include all named or unnamed groups dynamically
            let mut group_data = PyDict::new();
            if !matched_groups.is_empty() {
                group_data = matched_groups;
            } else {
                let mut d = PyDict::new();
                if let [only] = all_groups.as_slice() {
                    group_data = PyDict::new();
                    group_data.insert(key_of(only)?, only.clone());
                    d.insert(key_of(only)?, only.clone());
                } else {
                    for group in all_groups.iter().filter(|g| g.is_truthy()) {
                        d.insert(key_of(group)?, group.clone());
                    }
                }
                if !d.is_empty() {
                    group_data = d;
                }
            }
            let code_key = key_of(&diagnostic_result_code)?;
            let slot = diagnostics_map.entry(code_key).or_insert_with(|| PyValue::List(Vec::new()));
            if !group_data.is_empty()
                && let PyValue::List(items) = slot
            {
                let candidate = PyValue::Dict(group_data);
                if !items.contains(&candidate) {
                    items.push(candidate);
                }
            }
        }
        Ok(diagnostics_map.clone())
    }

    /// `format_json(output, entry)`: group the JSON matches by their code.
    /// Python reference: cpact/analysis/diagnostic_analysis.py:225
    ///
    /// # Errors
    /// `TypeError` (unhashable codes), `AttributeError` (non-dict entries).
    pub fn format_json(&self, output: &[PyDict], entry: &PyValue) -> Result<PyDict, PyException> {
        // try: ... except json.JSONDecodeError (nothing in the body raises it)
        let mut diagnostic_result_codes_dict = PyDict::new();
        for res in output {
            // Get the diagnostic_result_code key name from entry
            let diag_key = get(entry, "diagnostic_result_code")?;
            if !diag_key.is_truthy() {
                continue;
            }
            // Get actual diagnostic code value
            let code = res.get(&key_of(&diag_key)?).cloned().unwrap_or_else(|| diag_key.clone());
            let slot = diagnostic_result_codes_dict.entry(key_of(&code)?).or_insert_with(|| PyValue::List(Vec::new()));
            if let PyValue::List(items) = slot {
                items.push(PyValue::Dict(res.clone()));
            }
        }
        Ok(diagnostic_result_codes_dict)
    }
}

impl Analysis for DiagnosticAnalysis {
    /// `analyze(output, context, validator_type)`.
    /// Python reference: cpact/analysis/diagnostic_analysis.py:58
    fn analyze(&self, output: &PyValue, context: &Context, validator_type: &PyValue) -> Result<AnalysisOutput, PyException> {
        let logger = &self.base.logger;
        check_input_size_value(output, "diagnostic analysis input").py()?;
        let mut last_map: Option<PyDict> = None;
        for rule in iterate(&self.base.rules)? {
            let mut diagnostics_map = PyDict::new();
            last_map = Some(PyDict::new());
            logger.info("---------------- Applying Rule ----------------");
            let search_string = get(&rule, "search_string")?;
            let diagnostic_result_code = get(&rule, "diagnostic_result_code")?;
            let diagnostic_search_string = get(&rule, "diagnostic_search_string")?;
            if search_string.is_truthy() && diagnostic_search_string.is_truthy() {
                // Python reference: cpact/analysis/diagnostic_analysis.py:78
                logger.warning(
                    "Invalid diagnostic rule: search_string and diagnostic_search_string cannot be combined. \
                     Skipping this rule.",
                );
                continue;
            }
            if search_string.is_truthy() && !diagnostic_result_code.is_truthy() {
                logger.warning("search_string provided without diagnostic_result_code. Skipping this rule.");
                continue;
            }
            if diagnostic_search_string.is_truthy() && diagnostic_result_code.is_truthy() {
                logger.warning(
                    "Invalid diagnostic rule: diagnostic_search_string cannot be combined with \
                     diagnostic_result_code. Skipping this rule.",
                );
                continue;
            }
            // pattern = search_string or diagnostic_search_string
            let pattern = if search_string.is_truthy() { search_string.clone() } else { diagnostic_search_string.clone() };
            let parameter_to_set = get(&rule, "parameter_to_set")?;
            let diagnostic_result_codes: PyValue;
            if eq_str(validator_type, "json_regex") {
                // Python reference: cpact/analysis/diagnostic_analysis.py:97
                logger.info(format!("\u{1f50d} Validating output as JSON with pattern: {}", fstr(&pattern)));
                let json_data = json_loads(output)?;
                let json_pattern = json_loads(&pattern)?;
                let matches =
                    JsonValidator::instance().match_pattern(&json_pattern, &json_data, Some(&PyDict::new()), true)?;
                diagnostic_result_codes = PyValue::Dict(self.format_json(&matches, &rule)?);
                logger.info(format!("\u{1f50d} Extracted diagnostic codes from JSON: {}", fstr(&diagnostic_result_codes)));
            } else {
                logger.info(format!("\u{1f50d} Applying regex pattern: {}", fstr(&pattern)));
                let result = self.search_and_manage(&pattern, output, &rule, &mut diagnostics_map);
                last_map = Some(diagnostics_map.clone());
                diagnostic_result_codes = PyValue::Dict(result?);
                logger.info(format!("\u{1f50d} Extracted diagnostic codes: {}", fstr(&diagnostic_result_codes)));
            }
            let found = PyValue::Bool(diagnostic_result_codes.is_truthy());
            if parameter_to_set.is_truthy() {
                // Python reference: cpact/analysis/diagnostic_analysis.py:118
                logger.info(format!(
                    "\u{1f50d} Matched '{}' \u{2192} {} \u{2192} set {}",
                    fstr(&pattern),
                    fstr(&found),
                    fstr(&parameter_to_set)
                ));
                let test_id = context.get_py("test_id");
                context.update_diagnostic_context(&test_id, &self.base.step_id, &parameter_to_set, &found)?;
                rc_lock(&ResultCollector::get_instance()?).add_diagnostic_keys(
                    &context.get_py("test_id"),
                    &self.base.step_id,
                    &parameter_to_set,
                    &found,
                )?;
            }
            if search_string.is_truthy() && diagnostic_result_codes.is_truthy() {
                logger.info(format!(
                    "\u{1f50d} Updated diagnostic context: {}",
                    py_fmt::str(&PyValue::Dict(context.get_diagnostic_context()))
                ));
                context.add_diagnostic_code(&context.get_py("test_id"), &self.base.step_id, &diagnostic_result_codes)?;
            }
            if diagnostic_search_string.is_truthy() && diagnostic_result_codes.is_truthy() {
                logger.info(format!(
                    "\u{1f50d} Updated diagnostic context: {}",
                    py_fmt::str(&PyValue::Dict(context.get_diagnostic_context()))
                ));
                context.add_diagnostic_code(&context.get_py("test_id"), &self.base.step_id, &diagnostic_result_codes)?;
            }
            let parent = context.get_py_or("scenario_parent", context.get_py("test_name"));
            rc_lock(&ResultCollector::get_instance()?).add_diagnostic(
                &context.get_py("test_id"),
                &self.base.step_id,
                &diagnostic_result_codes,
                &s("Found codes: "),
                &parent,
            )?;
            let scenario_name = context.get_py_or("scenario_parent", context.get_py("test_name"));
            rc_lock(&ResultCollector::get_instance()?).add_scenario_output(
                &scenario_name,
                None,
                None,
                Some(&diagnostic_result_codes),
                None,
                false,
            )?;
        }
        logger.info("---------------- Diagnostic Keys ----------------");
        match last_map {
            Some(map) => Ok(AnalysisOutput::DefaultDictList(map)),
            // `return diagnostics_map` with no rule: the name was never bound.
            None => Err(PyException::builtin(
                "UnboundLocalError",
                "cannot access local variable 'diagnostics_map' where it is not associated with a value",
            )),
        }
    }
}
