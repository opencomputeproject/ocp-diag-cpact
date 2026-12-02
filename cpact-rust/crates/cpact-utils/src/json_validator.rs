// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! JSON pattern matching for `json_regex` diagnostic rules.
//!
//! Python reference: `cpact/utils/json_validator.py`.
//!
//! `JSONValidator` is a singleton without state (`__new__` caches the instance and sets
//! an unused `_initialized = False`; `__init__` does nothing), so [`JsonValidator`] is a
//! unit struct and [`JsonValidator::instance`] returns the shared value.

use cpact_pyshim::py_fmt;
use cpact_pyshim::py_re::Flags;
use cpact_pyshim::value::{PyDict, PyKey, PyValue};

use cpact_pyshim::py_exception::{PyException, ToPyException};
use crate::regex_guard::{RegexGuardError, compile_recipe_regex};

/// `JSONValidator`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JsonValidator;

static INSTANCE: JsonValidator = JsonValidator;

fn is_word(c: char) -> bool {
    let cp = u32::from(c);
    cpact_pyshim::unicode_tables::RE_WORD.iter().any(|&(lo, hi)| lo <= cp && cp <= hi)
}

impl JsonValidator {
    /// `JSONValidator()` (the singleton).
    #[must_use]
    pub fn instance() -> &'static JsonValidator {
        &INSTANCE
    }

    /// `normalize_regex(pattern)`: `(?<name>...)` → `(?P<name>...)`
    /// (`re.sub(r"\(\?<(\w+)>", r"(?P<\1>", pattern)`).
    #[must_use]
    pub fn normalize_regex(&self, pattern: &str) -> String {
        let chars: Vec<char> = pattern.chars().collect();
        let mut out = String::with_capacity(pattern.len());
        let mut i = 0usize;
        while i < chars.len() {
            if chars.get(i) == Some(&'(') && chars.get(i.saturating_add(1)) == Some(&'?') {
                let name_start = i.saturating_add(3);
                if chars.get(i.saturating_add(2)) == Some(&'<') {
                    let mut j = name_start;
                    while chars.get(j).is_some_and(|&c| is_word(c)) {
                        j = j.saturating_add(1);
                    }
                    if j > name_start && chars.get(j) == Some(&'>') {
                        out.push_str("(?P<");
                        out.extend(chars.get(name_start..j).unwrap_or_default());
                        out.push('>');
                        i = j.saturating_add(1);
                        continue;
                    }
                }
            }
            if let Some(&c) = chars.get(i) {
                out.push(c);
            }
            i = i.saturating_add(1);
        }
        out
    }

    /// `match_regex(pattern, value, groups, ignore_case)`: full match of `str(value)`
    /// and the named groups merged into a copy of `groups`.
    ///
    /// # Errors
    /// Python exceptions other than `RegexLimitError` (e.g. `OverflowError` from `re`).
    pub fn match_regex(
        &self,
        pattern: &str,
        value: &PyValue,
        groups: &PyDict,
        ignore_case: bool,
    ) -> Result<(bool, PyDict), PyException> {
        let flags = if ignore_case { Flags::IGNORECASE } else { Flags::NONE };
        let pattern = self.normalize_regex(pattern);
        let subject = py_fmt::str(value);
        let limit_fallback = |pattern: &str| {
            let equal = matches!(value, PyValue::Str(v) if v == pattern);
            (equal, groups.clone())
        };
        let regex = match compile_recipe_regex(&pattern, Some(flags)) {
            Ok(r) => r,
            Err(RegexGuardError::RegexLimit { .. }) => return Ok(limit_fallback(&pattern)),
            Err(e @ RegexGuardError::Other(_)) => return Err(e.to_py_exception()),
        };
        let m = match regex.fullmatch(&subject) {
            Ok(m) => m,
            Err(e) => match RegexGuardError::from_match_error(&e) {
                RegexGuardError::RegexLimit { .. } => return Ok(limit_fallback(&pattern)),
                other @ RegexGuardError::Other(_) => return Err(other.to_py_exception()),
            },
        };
        let Some(m) = m else {
            return Ok((false, groups.clone()));
        };
        let mut new_groups = groups.clone();
        for (k, v) in m.groupdict() {
            if let Some(v) = v {
                new_groups.insert(PyKey::str(k), PyValue::Str(v.to_owned()));
            }
        }
        Ok((true, new_groups))
    }

    /// `match_pattern(pattern, data, groups=None, ignore_case=False)`: every way
    /// `pattern` matches `data` (dicts: all keys with backtracking, also searched in
    /// nested dict values; lists: each item against `pattern[0]`; values: regex for `str`
    /// patterns, `==` otherwise), as the group dicts of each match.
    ///
    /// # Errors
    /// `IndexError` for an empty list pattern against a non-empty list; errors of
    /// [`Self::match_regex`].
    pub fn match_pattern(
        &self,
        pattern: &PyValue,
        data: &PyValue,
        groups: Option<&PyDict>,
        ignore_case: bool,
    ) -> Result<Vec<PyDict>, PyException> {
        let empty = PyDict::new();
        let groups = groups.unwrap_or(&empty);
        match pattern {
            // ---- dict (AND + backtracking) ----
            PyValue::Dict(p) => {
                let PyValue::Dict(d) = data else {
                    return Ok(Vec::new());
                };
                let p_items: Vec<(&PyKey, &PyValue)> = p.iter().collect();
                let mut results = self.backtrack(&p_items, d, groups.clone(), ignore_case)?;
                // search deeper
                for v in d.values() {
                    results.extend(self.match_pattern(pattern, v, Some(groups), ignore_case)?);
                }
                Ok(results)
            }
            // ---- list ----
            PyValue::List(p) => {
                let PyValue::List(items) = data else {
                    return Ok(Vec::new());
                };
                let mut results = Vec::new();
                for item in items {
                    let Some(first) = p.first() else {
                        return Err(PyException::builtin("IndexError", "list index out of range"));
                    };
                    results.extend(self.match_pattern(first, item, Some(groups), ignore_case)?);
                }
                Ok(results)
            }
            // ---- value ----
            PyValue::Str(s) => {
                let (matched, new_groups) = self.match_regex(s, data, groups, ignore_case)?;
                Ok(if matched { vec![new_groups] } else { Vec::new() })
            }
            // CATCH-ALL: every other pattern compares with `==`.
            _ => Ok(if pattern == data { vec![groups.clone()] } else { Vec::new() }),
        }
    }

    /// The nested `backtrack(p_items, current_groups)` of `match_pattern`.
    fn backtrack(
        &self,
        p_items: &[(&PyKey, &PyValue)],
        data: &PyDict,
        current_groups: PyDict,
        ignore_case: bool,
    ) -> Result<Vec<PyDict>, PyException> {
        let Some(((p_key, p_val), rest)) = p_items.split_first() else {
            return Ok(vec![current_groups]);
        };
        let mut matches = Vec::new();
        for (d_key, d_val) in data {
            // JSON object keys are always `str`; `re.sub` rejects anything else.
            let PyValue::Str(p_key_text) = &p_key.0 else {
                return Err(PyException::builtin(
                    "TypeError",
                    format!("expected string or bytes-like object, got '{}'", p_key.0.type_name()),
                ));
            };
            let (key_match, new_groups) = self.match_regex(p_key_text, &d_key.0, &current_groups, ignore_case)?;
            if !key_match {
                continue;
            }
            let sub_matches = self.match_pattern(p_val, d_val, Some(&new_groups), ignore_case)?;
            for sm in sub_matches {
                matches.extend(self.backtrack(rest, data, sm, ignore_case)?);
            }
        }
        Ok(matches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize() {
        let v = JsonValidator::instance();
        assert_eq!(v.normalize_regex("(?<code>\\d+)-(?<=x)(?<a b>)"), "(?P<code>\\d+)-(?<=x)(?<a b>)");
    }
}
