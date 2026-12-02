// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/models/validation_result.py`.

use cpact_pyshim::value::{PyDict, PyKey, PyValue};

use super::validation_request::ValidationSource;

/// `ValidationRequest` (`@dataclass(slots=True)`) as declared in `validation_result.py`.
/// CPACT exports and uses the one in `validation_request.py`
/// ([`super::validation_request::ValidationRequest`]); this one has no user.
// Python reference: cpact/schema_checker/models/validation_result.py:67
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationRequest {
    pub schema_type: String,
    pub source: ValidationSource,
    /// `schema_file: Optional[str] = None`
    pub schema_file: Option<String>,
}

/// `ValidationEntry`: one validation finding.
// Python reference: cpact/schema_checker/models/validation_result.py:79
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationEntry {
    pub category: String,
    pub collateral: String,
    pub status: String,
    pub message: String,
    /// `path: str = ""`
    pub path: String,
    /// `line: str = ""`
    pub line: String,
}

impl ValidationEntry {
    /// `ValidationEntry(category=..., collateral=..., status=..., message=...)` with the
    /// defaults `path=""`, `line=""`.
    #[must_use]
    pub fn new(category: &str, collateral: impl Into<String>, status: &str, message: impl Into<String>) -> Self {
        Self {
            category: category.to_owned(),
            collateral: collateral.into(),
            status: status.to_owned(),
            message: message.into(),
            path: String::new(),
            line: String::new(),
        }
    }

    /// `dataclasses.asdict(entry)` (field order).
    #[must_use]
    pub fn to_py_value(&self) -> PyValue {
        let mut d = PyDict::new();
        for (k, v) in [
            ("category", &self.category),
            ("collateral", &self.collateral),
            ("status", &self.status),
            ("message", &self.message),
            ("path", &self.path),
            ("line", &self.line),
        ] {
            d.insert(PyKey::str(k), PyValue::Str(v.clone()));
        }
        PyValue::Dict(d)
    }
}

/// `SchemaValidationResult`: the outcome for one recipe/config.
///
/// `recipe_name`, `config_name`, `map_file` and `schema_version` are annotated `str` but
/// hold whatever the document contained (`scenario_data.get("test_name", "")` may be any
/// YAML value), so they are [`PyValue`]s. `None` in a `*_valid` flag means the check does
/// not apply.
// Python reference: cpact/schema_checker/models/validation_result.py:95
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaValidationResult {
    pub recipe_name: PyValue,
    pub config_name: PyValue,
    pub map_file: PyValue,
    pub schema_version: PyValue,
    pub recipe_schema_valid: Option<bool>,
    pub map_schema_valid: Option<bool>,
    pub config_schema_valid: Option<bool>,
    /// `entries: list[ValidationEntry] = field(default_factory=list)`
    pub entries: Vec<ValidationEntry>,
}

impl SchemaValidationResult {
    /// The `passed` property: every applicable check passed, and at least one applies.
    #[must_use]
    pub fn passed(&self) -> bool {
        // Python reference: cpact/schema_checker/models/validation_result.py:115
        let checks: Vec<bool> = [self.recipe_schema_valid, self.map_schema_valid, self.config_schema_valid]
            .into_iter()
            .flatten()
            .collect();
        !checks.is_empty() && checks.iter().all(|c| *c)
    }

    /// `dataclasses.asdict(result)` (field order; values copied).
    #[must_use]
    pub fn to_py_value(&self) -> PyValue {
        let flag = |f: Option<bool>| f.map_or(PyValue::None, PyValue::Bool);
        let mut d = PyDict::new();
        d.insert(PyKey::str("recipe_name"), self.recipe_name.clone());
        d.insert(PyKey::str("config_name"), self.config_name.clone());
        d.insert(PyKey::str("map_file"), self.map_file.clone());
        d.insert(PyKey::str("schema_version"), self.schema_version.clone());
        d.insert(PyKey::str("recipe_schema_valid"), flag(self.recipe_schema_valid));
        d.insert(PyKey::str("map_schema_valid"), flag(self.map_schema_valid));
        d.insert(PyKey::str("config_schema_valid"), flag(self.config_schema_valid));
        d.insert(
            PyKey::str("entries"),
            PyValue::List(self.entries.iter().map(ValidationEntry::to_py_value).collect()),
        );
        PyValue::Dict(d)
    }
}

/// `ValidationResult`: the aggregated outcome of one validation request.
// Python reference: cpact/schema_checker/models/validation_result.py:131
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationResult {
    pub success: bool,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    /// `results: list[SchemaValidationResult] = field(default_factory=list)`
    pub results: Vec<SchemaValidationResult>,
}

fn int(n: usize) -> PyValue {
    PyValue::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

impl ValidationResult {
    /// `dataclasses.asdict(result)`.
    #[must_use]
    pub fn to_py_value(&self) -> PyValue {
        let mut d = PyDict::new();
        d.insert(PyKey::str("success"), PyValue::Bool(self.success));
        d.insert(PyKey::str("total"), int(self.total));
        d.insert(PyKey::str("passed"), int(self.passed));
        d.insert(PyKey::str("failed"), int(self.failed));
        d.insert(
            PyKey::str("results"),
            PyValue::List(self.results.iter().map(SchemaValidationResult::to_py_value).collect()),
        );
        PyValue::Dict(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svr(r: Option<bool>, m: Option<bool>, c: Option<bool>) -> SchemaValidationResult {
        SchemaValidationResult {
            recipe_name: PyValue::Str(String::new()),
            config_name: PyValue::Str(String::new()),
            map_file: PyValue::Str(String::new()),
            schema_version: PyValue::Str(String::new()),
            recipe_schema_valid: r,
            map_schema_valid: m,
            config_schema_valid: c,
            entries: Vec::new(),
        }
    }

    #[test]
    fn passed_property() {
        assert!(svr(Some(true), Some(true), None).passed());
        assert!(!svr(Some(true), Some(false), None).passed());
        assert!(!svr(None, None, None).passed());
        assert!(svr(None, None, Some(true)).passed());
    }

    #[test]
    fn asdict_order() {
        let mut r = svr(Some(true), None, None);
        r.entries.push(ValidationEntry::new("C", "f", "SUCCESS", "m"));
        let v = ValidationResult { success: true, total: 1, passed: 1, failed: 0, results: vec![r] }.to_py_value();
        assert_eq!(
            cpact_pyshim::py_fmt::repr(&v),
            "{'success': True, 'total': 1, 'passed': 1, 'failed': 0, 'results': [{'recipe_name': '', \
             'config_name': '', 'map_file': '', 'schema_version': '', 'recipe_schema_valid': True, \
             'map_schema_valid': None, 'config_schema_valid': None, 'entries': [{'category': 'C', \
             'collateral': 'f', 'status': 'SUCCESS', 'message': 'm', 'path': '', 'line': ''}]}]}"
        );
    }
}
