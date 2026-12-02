// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Expected-output validation.
//!
//! Python reference: `cpact/utils/validator.py`.
//!
//! `Validator.search()` is the generic entry point; `command_executor` calls
//! `Validator._search_recursive` directly (both exposed here). Supports substring,
//! token, regex, dict/JSON sub-structure, list/tuple element and fuzzy matching. Python
//! sets are not part of [`PyValue`]; list/tuple cover the `(list, tuple, set)` checks.

use std::collections::HashSet;

use cpact_pyshim::py_fmt::{format_fixed, str_repr};
use cpact_pyshim::py_str;
use cpact_pyshim::value::{PyDict, PyValue};

use cpact_pyshim::py_difflib;
use crate::regex_guard::{RegexGuardError, check_input_size, compile_recipe_regex, timed_match};

/// `(match_found, reason_message)`.
pub type SearchResult = Result<(bool, String), RegexGuardError>;

/// `Validator` (static methods only).
#[derive(Debug, Clone, Copy, Default)]
pub struct Validator;

impl Validator {
    /// `Validator.search(expected, actual, use_regex=True, use_fuzzy=False,
    /// fuzzy_threshold=0.8)`.
    ///
    /// # Errors
    /// `RegexLimitError` for oversized inputs (not caught in Python either) and the
    /// limit's own errors.
    pub fn search(
        expected: &PyValue,
        actual: &PyValue,
        use_regex: bool,
        use_fuzzy: bool,
        fuzzy_threshold: f64,
    ) -> SearchResult {
        Self::search_recursive(expected, actual, use_regex, use_fuzzy, fuzzy_threshold)
    }

    /// `Validator._search_recursive(...)`: recursively search for `expected` inside `actual`.
    ///
    /// # Errors
    /// See [`Self::search`].
    pub fn search_recursive(
        expected: &PyValue,
        actual: &PyValue,
        use_regex: bool,
        use_fuzzy: bool,
        fuzzy_threshold: f64,
    ) -> SearchResult {
        let rec = |e: &PyValue, a: &PyValue| Self::search_recursive(e, a, use_regex, use_fuzzy, fuzzy_threshold);
        match (expected, actual) {
            (PyValue::Str(e), PyValue::Str(a)) => {
                return Self::match_text(e, a, use_regex, use_fuzzy, fuzzy_threshold);
            }
            (PyValue::Str(_), PyValue::List(items) | PyValue::Tuple(items)) => {
                for item in items {
                    let (m, reason) = rec(expected, item)?;
                    if m {
                        return Ok((true, format!("Matched in iterable: {reason}")));
                    }
                }
                return Ok((false, "No match in iterable".to_owned()));
            }
            (PyValue::Str(_), PyValue::Dict(d)) => {
                for (key, val) in d {
                    if matches!(key.0, PyValue::Str(_)) {
                        let (m, reason) = rec(expected, &key.0)?;
                        if m {
                            return Ok((true, format!("Matched in dict key: {reason}")));
                        }
                    }
                    let (m, reason) = rec(expected, val)?;
                    if m {
                        return Ok((true, format!("Matched in dict value: {reason}")));
                    }
                }
                return Ok((false, "No match in dict".to_owned()));
            }
            (PyValue::Dict(e), PyValue::Dict(a)) => {
                return Self::match_dict(e, a, use_regex, use_fuzzy, fuzzy_threshold);
            }
            (PyValue::Dict(e), PyValue::List(items)) => {
                for item in items {
                    if let PyValue::Dict(d) = item {
                        let (m, reason) = Self::match_dict(e, d, use_regex, use_fuzzy, fuzzy_threshold)?;
                        if m {
                            return Ok((true, format!("Matched sub-dict in list: {reason}")));
                        }
                    }
                }
                return Ok((false, "No sub-dict match in list".to_owned()));
            }
            // CATCH-ALL: the remaining checks below.
            _ => {}
        }
        if let PyValue::List(items) | PyValue::Tuple(items) = expected {
            for item in items {
                let (m, reason) = rec(item, actual)?;
                if m {
                    return Ok((true, format!("Matched item from expected iterable: {reason}")));
                }
            }
            return Ok((false, "No match from expected iterable".to_owned()));
        }
        if expected == actual {
            return Ok((true, "Exact match".to_owned()));
        }
        Ok((false, "Expected and actual values do not match".to_owned()))
    }

    /// `Validator._match_text(...)`: regex, substring, word tokens, or fuzzy matching.
    ///
    /// # Errors
    /// See [`Self::search`].
    pub fn match_text(
        expected: &str,
        actual: &str,
        use_regex: bool,
        use_fuzzy: bool,
        fuzzy_threshold: f64,
    ) -> SearchResult {
        let expected = py_str::strip(expected);
        let actual = py_str::strip(actual);

        // Regex match (too-long or invalid patterns fall back to literal matching)
        if use_regex {
            let regex = match compile_recipe_regex(expected, None) {
                Ok(r) => Some(r),
                Err(RegexGuardError::RegexLimit { .. }) => None,
                Err(e @ RegexGuardError::Other(_)) => return Err(e),
            };
            if let Some(regex) = regex {
                check_input_size(actual, "output under validation")?;
                let found = timed_match(&format!("expected_output {}", str_repr(expected)), || regex.search(actual));
                match found {
                    Ok(Some(_)) => return Ok((true, format!("Regex matched: `{expected}`"))),
                    Ok(None) => {}
                    Err(e) => return Err(RegexGuardError::from_match_error(&e)),
                }
            }
        }

        // Substring match
        if actual.contains(expected) {
            return Ok((true, "Substring matched".to_owned()));
        }

        // Word/token match
        let expected_lower = py_str::lower(expected);
        let actual_lower = py_str::lower(actual);
        let expected_tokens: HashSet<&str> = py_str::split_whitespace(&expected_lower).into_iter().collect();
        let actual_tokens: HashSet<&str> = py_str::split_whitespace(&actual_lower).into_iter().collect();
        if expected_tokens.is_subset(&actual_tokens) {
            return Ok((true, "Token match".to_owned()));
        }

        // Fuzzy match
        if use_fuzzy {
            let score = py_difflib::ratio(&expected_lower, &actual_lower);
            if score >= fuzzy_threshold {
                return Ok((true, format!("Fuzzy match with score {}", format_fixed(score, 2))));
            }
        }

        Ok((false, "Expected and actual strings do not match".to_owned()))
    }

    /// `Validator._match_dict(...)`: whether `expected` is a sub-dict of `actual`.
    ///
    /// # Errors
    /// See [`Self::search`].
    pub fn match_dict(
        expected: &PyDict,
        actual: &PyDict,
        use_regex: bool,
        use_fuzzy: bool,
        fuzzy_threshold: f64,
    ) -> SearchResult {
        for (key, val) in expected {
            let key_text = cpact_pyshim::py_fmt::str(&key.0);
            let Some(actual_val) = actual.get(key) else {
                return Ok((false, format!("Key '{key_text}' not found in actual")));
            };
            let (m, reason) = Self::search_recursive(val, actual_val, use_regex, use_fuzzy, fuzzy_threshold)?;
            if !m {
                return Ok((false, format!("Value mismatch for key '{key_text}': {reason}")));
            }
        }
        Ok((true, "Sub-dict matched".to_owned()))
    }
}
