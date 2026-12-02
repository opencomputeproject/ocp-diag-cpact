// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/result_builder/result_builder.py` (`ResultCollector` and the
//! module functions).
//!
//! `ResultCollector` is a process-wide singleton in Python (`_instance` guarded by
//! `_lock = threading.Lock()`); [`ResultCollector::get_instance`] returns the shared
//! instance as an `Arc<Mutex<_>>` ([`SharedResultCollector`]). Python's methods run under
//! the GIL without further locking; the mutex makes every method call atomic, which is
//! at least as strong (pitfall P10). `ResultCollector()` (a fresh instance, as several
//! Python call sites write `ResultCollector().get_instance()`) is [`ResultCollector::new`].
//!
//! Module import effects (`ENABLE_COLOR = sys.stdout.isatty()`, `colorama.init(autoreset=True)`)
//! are [`import`]; the CLI calls it where Python imports this module (after
//! `cpact.utils.logger_utils`, which this module imports first).
//!
//! Values are [`PyValue`]s: callers pass what Python passes (`context.get(...)` may be
//! `None`), and every dict keeps insertion order. Python's `copy.deepcopy` is a clone.
//! Python stores some arguments by reference (`add_diagnostic`'s `codes`,
//! `add_diagnostic_keys`'s `value`); CPACT's callers never mutate them afterwards, so a
//! clone is observably the same.

mod atomic;
mod filters;
mod report;
mod summary;

pub use atomic::{atomic_write, atomic_write_json};
pub use filters::Signature;
pub use summary::SHORTEN_STRING_DEFAULT_MAX_LENGTH;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use cpact_pylibs::colorama;
use cpact_pyshim::py_builtins::hash_key;
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_index::{py_get, py_index};
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_ops::{attribute_error, format_fixed_value, py_contains, py_iter, py_lt, py_round, type_error};
use cpact_pyshim::py_sort::py_list_sort;
use cpact_pyshim::py_str;
use cpact_pyshim::py_sys;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use cpact_utils::logger_utils::TestLogger;
use indexmap::IndexMap;

/// Module state: `ENABLE_COLOR` and whether the module body has run.
struct ModuleState {
    imported: bool,
    enable_color: Option<bool>,
}

static MODULE: Mutex<ModuleState> = Mutex::new(ModuleState { imported: false, enable_color: None });

fn lock_module() -> MutexGuard<'static, ModuleState> {
    MODULE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The module body's side effects, run once (`import cpact.result_builder.result_builder`):
///
/// ```python
/// ENABLE_COLOR = sys.stdout.isatty()
/// try:
///     from colorama import Fore, Style, init
///     init(autoreset=True)
/// except ImportError:
///     ENABLE_COLOR = False
/// ```
///
/// colorama is always present (the `ImportError` branch has no Rust counterpart).
///
/// # Errors
/// What `colorama.init` raises (nothing for these arguments).
pub fn import() -> Result<(), PyException> {
    {
        let mut st = lock_module();
        if st.imported {
            return Ok(());
        }
        st.imported = true;
        // Python reference: cpact/result_builder/result_builder.py:61
        st.enable_color = Some(py_sys::stdout().isatty());
    }
    // Python reference: cpact/result_builder/result_builder.py:66
    colorama::init(true, None, None, true)
}

/// `ENABLE_COLOR`. Before [`import`] has run (library use without the CLI), the value
/// Python's import would compute now: `sys.stdout.isatty()`.
#[must_use]
pub fn enable_color() -> bool {
    lock_module().enable_color.unwrap_or_else(|| py_sys::stdout().isatty())
}

/// `result_builder.ENABLE_COLOR = value` (module attribute assignment).
pub fn set_enable_color(value: bool) {
    lock_module().enable_color = Some(value);
}

/// `is_failed_status(status)`: true for any failing step status (step results use
/// `"Success"`/`"Failed"`).
#[must_use]
pub fn is_failed_status(status: &PyValue) -> bool {
    // Python reference: cpact/result_builder/result_builder.py:72
    // str(status or "").strip().lower() in {"fail", "failed", "error", "timeout"}
    let text = if status.is_truthy() { py_fmt::str(status) } else { String::new() };
    let lowered = py_str::lower(py_str::strip(&text));
    matches!(lowered.as_str(), "fail" | "failed" | "error" | "timeout")
}

/// The shared singleton (`ResultCollector._instance`).
pub type SharedResultCollector = Arc<Mutex<ResultCollector>>;

/// `ResultCollector._instance`, guarded by `ResultCollector._lock`.
static INSTANCE: Mutex<Option<SharedResultCollector>> = Mutex::new(None);

/// Lock a [`SharedResultCollector`] (a poisoned lock is recovered: Python has no
/// poisoning, and a panic is already a bug reported by the `main` backstop).
pub fn lock(rc: &SharedResultCollector) -> MutexGuard<'_, ResultCollector> {
    rc.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `KeyError(repr(key))`.
pub(crate) fn key_error(key: &str) -> PyException {
    PyException::builtin("KeyError", py_fmt::str_repr(key))
}

/// `{"Message": value}`.
fn message_dict(value: &PyValue) -> PyValue {
    let mut d = PyDict::new();
    d.insert(PyKey::str("Message"), value.clone());
    PyValue::Dict(d)
}

/// `hash(x)` for a dict/set key, as a Python exception.
pub(crate) fn key_of(v: &PyValue) -> Result<PyKey, PyException> {
    hash_key(v).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))
}

pub(crate) use cpact_pyshim::py_re::re_exception;

/// `sorted(d.items())` as a list of `(key, value)` tuples.
pub(crate) fn sorted_items(d: &PyDict) -> Result<Vec<PyValue>, PyException> {
    let items: Vec<PyValue> = d.iter().map(|(k, v)| PyValue::Tuple(vec![k.0.clone(), v.clone()])).collect();
    let mut lt = |i: usize, j: usize| match (items.get(i), items.get(j)) {
        (Some(a), Some(b)) => py_lt(a, b),
        // CATCH-ALL: py_list_sort only passes indices below `items.len()`.
        _ => Ok(false),
    };
    let order = py_list_sort(items.len(), &mut lt)?;
    Ok(order.into_iter().filter_map(|i| items.get(i).cloned()).collect())
}

/// `seq[key]` for a non-dict sequence (`list`, `tuple`, `str`).
fn sequence_getitem(seq: &PyValue, key: &PyValue) -> Result<PyValue, PyException> {
    let index = match key {
        PyValue::Int(i) => Some(*i),
        PyValue::Bool(b) => Some(i64::from(*b)),
        // CATCH-ALL: only int indices are valid; the error depends on the sequence type.
        _ => None,
    };
    match (seq, index) {
        (PyValue::List(items), Some(i)) => {
            py_get(items, i).cloned().ok_or_else(|| PyException::builtin("IndexError", "list index out of range"))
        }
        (PyValue::Tuple(items), Some(i)) => {
            py_get(items, i).cloned().ok_or_else(|| PyException::builtin("IndexError", "tuple index out of range"))
        }
        (PyValue::Str(s), Some(i)) => {
            let chars: Vec<char> = s.chars().collect();
            py_get(&chars, i)
                .map(|c| PyValue::Str(c.to_string()))
                .ok_or_else(|| PyException::builtin("IndexError", "string index out of range"))
        }
        (PyValue::List(_) | PyValue::Tuple(_), None) => Err(type_error(format!(
            "{} indices must be integers or slices, not {}",
            seq.tp_name(),
            key.tp_name()
        ))),
        (PyValue::Str(_), None) => {
            Err(type_error(format!("string indices must be integers, not '{}'", key.tp_name())))
        }
        // CATCH-ALL: other types are not subscriptable.
        _ => Err(type_error(format!("'{}' object is not subscriptable", seq.tp_name()))),
    }
}

/// `seq[key] = value` for a non-dict container.
fn sequence_setitem(seq: &mut PyValue, key: &PyValue, value: PyValue) -> Result<(), PyException> {
    let tp = seq.tp_name();
    match seq {
        PyValue::List(items) => {
            let index = match key {
                PyValue::Int(i) => *i,
                PyValue::Bool(b) => i64::from(*b),
                // CATCH-ALL: only int indices are valid.
                _ => {
                    return Err(type_error(format!(
                        "list indices must be integers or slices, not {}",
                        key.tp_name()
                    )));
                }
            };
            let slot = py_index(items.len(), index)
                .and_then(|at| items.get_mut(at))
                .ok_or_else(|| PyException::builtin("IndexError", "list assignment index out of range"))?;
            *slot = value;
            Ok(())
        }
        // CATCH-ALL: tuples, strings and scalars do not support item assignment.
        _ => Err(type_error(format!("'{tp}' object does not support item assignment"))),
    }
}

/// `ResultCollector`: aggregates step results, diagnostics, context keys and per-scenario
/// output for the run and writes the result files.
#[derive(Debug)]
pub struct ResultCollector {
    /// `self.report`: schema validation rows.
    pub report: Vec<PyDict>,
    /// `self.step_results`: each step's result (status, duration, msg, etc.).
    pub step_results: Vec<PyDict>,
    /// `self.keys_to_set`: `{tc_id: {step_id: {key: value}}}` from output analysis.
    pub keys_to_set: PyDict,
    /// `self.diagnostics`: all diagnostic matches.
    pub diagnostics: Vec<PyDict>,
    /// `self.diagnostics_codes`: diagnostic codes collected.
    pub diagnostics_codes: Vec<PyValue>,
    /// `self.step_index`: step_id → index in `step_results`.
    pub step_index: IndexMap<PyKey, usize>,
    /// `self.scenario_output`: `{scenario_name: {"headers", "results", "diagnostic_result_codes"}}`.
    pub scenario_output: PyDict,
    /// `self.logger` (`TestLogger().get_logger()`).
    pub logger: Logger,
}

impl ResultCollector {
    /// `ResultCollector()`: `self.reset()`, then `self.logger = TestLogger().get_logger()`.
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new() -> Result<Self, PyException> {
        // `reset()` has no side effects, so building the logger first is not observable.
        let logger = TestLogger::instance()?.get_logger();
        Ok(Self {
            report: Vec::new(),
            step_results: Vec::new(),
            keys_to_set: PyDict::new(),
            diagnostics: Vec::new(),
            diagnostics_codes: Vec::new(),
            step_index: IndexMap::new(),
            scenario_output: PyDict::new(),
            logger,
        })
    }

    /// `ResultCollector.get_instance()`: the singleton, created under the class lock on
    /// first use.
    ///
    /// # Errors
    /// What `ResultCollector()` raises on first use.
    pub fn get_instance() -> Result<SharedResultCollector, PyException> {
        // Python reference: cpact/result_builder/result_builder.py:123
        let mut slot = INSTANCE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(rc) = slot.as_ref() {
            return Ok(Arc::clone(rc));
        }
        let rc = Arc::new(Mutex::new(Self::new()?));
        *slot = Some(Arc::clone(&rc));
        Ok(rc)
    }

    /// `reset()`: clears the collected state.
    pub fn reset(&mut self) {
        self.report = Vec::new();
        self.step_results = Vec::new();
        self.keys_to_set = PyDict::new();
        self.diagnostics = Vec::new();
        self.diagnostics_codes = Vec::new();
        self.step_index = IndexMap::new();
        self.scenario_output = PyDict::new();
    }

    /// `add_schema_validation_result(category, colateral, status, message="", path="", **kwargs)`.
    pub fn add_schema_validation_result(
        &mut self,
        category: &PyValue,
        colateral: &PyValue,
        status: &PyValue,
        message: &PyValue,
        path: &PyValue,
        kwargs: &PyDict,
    ) {
        // Python reference: cpact/result_builder/result_builder.py:168 (key "Colateral" as spelled)
        let mut row = PyDict::new();
        row.insert(PyKey::str("Category"), category.clone());
        row.insert(PyKey::str("Colateral"), colateral.clone());
        row.insert(PyKey::str("Status"), status.clone());
        row.insert(PyKey::str("Message"), message.clone());
        row.insert(PyKey::str("Path"), path.clone());
        for (k, v) in kwargs {
            row.insert(k.clone(), v.clone());
        }
        self.report.push(row);
    }

    /// `reset_schema_validation_results()`.
    pub fn reset_schema_validation_results(&mut self) {
        self.report = Vec::new();
    }

    /// `get_schema_validation_results()`.
    #[must_use]
    pub fn get_schema_validation_results(&self) -> &[PyDict] {
        &self.report
    }

    /// `add_step_result(scenario_name, scenario_id, step_id, step_name, step_type, status,
    /// duration, message="", **kwargs)`.
    ///
    /// # Errors
    /// `TypeError` from `round(duration, 3)`, from hashing `step_id`/`scenario_name`, or
    /// from formatting `duration` with `.3f` in the debug log (raised after the result
    /// was recorded, as in Python).
    #[expect(clippy::too_many_arguments, reason = "Python signature")]
    pub fn add_step_result(
        &mut self,
        scenario_name: &PyValue,
        scenario_id: &PyValue,
        step_id: &PyValue,
        step_name: &PyValue,
        step_type: &PyValue,
        status: &PyValue,
        duration: &PyValue,
        message: &PyValue,
        kwargs: &PyDict,
    ) -> Result<(), PyException> {
        let rounded = py_round(duration, 3)?;
        let mut result = PyDict::new();
        result.insert(PyKey::str("scenario_id"), scenario_id.clone());
        result.insert(PyKey::str("step_id"), step_id.clone());
        result.insert(PyKey::str("step_name"), step_name.clone());
        result.insert(PyKey::str("step_type"), step_type.clone());
        result.insert(PyKey::str("status"), status.clone());
        result.insert(PyKey::str("duration"), rounded);
        result.insert(PyKey::str("message"), message.clone());
        for (k, v) in kwargs {
            result.insert(k.clone(), v.clone());
        }
        let key = key_of(step_id)?;
        self.step_index.insert(key, self.step_results.len());
        self.step_results.push(result.clone());
        self.add_scenario_output(scenario_name, Some(&PyValue::Dict(result)), None, None, None, false)?;
        // Python reference: cpact/result_builder/result_builder.py:234
        self.logger.debug(format!(
            "==================== Step Result {} ====================",
            py_fmt::str(step_name)
        ));
        let duration_text = format_fixed_value(duration, 3)?;
        // Python reference: cpact/result_builder/result_builder.py:237
        self.logger.debug(format!(
            "\n{:<20}{}\n{:<20}{}\n{:<20}{}\n{:<20}{}\n{:<20}{}\n{:<20}{} seconds\n{:<20}{}",
            "Scenario ID:",
            py_fmt::str(scenario_id),
            "Step ID:",
            py_fmt::str(step_id),
            "Step Name:",
            py_fmt::str(step_name),
            "Step Type:",
            py_fmt::str(step_type),
            "Status:",
            py_fmt::str(status),
            "Duration:",
            duration_text,
            "Message:",
            py_fmt::str(message),
        ));
        // Python reference: cpact/result_builder/result_builder.py:247
        self.logger.debug("=====================================================");
        Ok(())
    }

    /// `update_step_result(step_id, **kwargs)`.
    ///
    /// # Errors
    /// `ValueError: No result found for step '<step_id>'`; `TypeError` for an unhashable id.
    pub fn update_step_result(&mut self, step_id: &PyValue, kwargs: &PyDict) -> Result<(), PyException> {
        let key = key_of(step_id)?;
        match self.step_index.get(&key) {
            Some(&idx) => {
                let row = self
                    .step_results
                    .get_mut(idx)
                    .ok_or_else(|| PyException::builtin("IndexError", "list index out of range"))?;
                for (k, v) in kwargs {
                    row.insert(k.clone(), v.clone());
                }
                Ok(())
            }
            // Python reference: cpact/result_builder/result_builder.py:262
            None => Err(PyException::builtin(
                "ValueError",
                format!("No result found for step '{}'", py_fmt::str(step_id)),
            )),
        }
    }

    /// `add_diagnostic(scenario_id, step_id, codes, message="", parent_scenario="")`.
    ///
    /// # Errors
    /// What Python raises for codes that are not a dict (`AttributeError` on `.items()`
    /// when merging, `TypeError` when not iterable).
    pub fn add_diagnostic(
        &mut self,
        scenario_id: &PyValue,
        step_id: &PyValue,
        codes: &PyValue,
        message: &PyValue,
        parent_scenario: &PyValue,
    ) -> Result<(), PyException> {
        let matches = |d: &PyDict, name: &str, want: &PyValue| d.get(&StrKey(name)).is_some_and(|v| v == want);
        let existing = self.diagnostics.iter_mut().find(|d| {
            matches(d, "parent_scenario", parent_scenario)
                && matches(d, "scenario_id", scenario_id)
                && matches(d, "step_id", step_id)
        });
        match existing {
            Some(entry) => {
                // Merge codes into existing entry
                let PyValue::Dict(new_codes) = codes else {
                    return Err(attribute_error(codes, "items"));
                };
                let stored = entry.get_mut(&StrKey("codes")).ok_or_else(|| key_error("codes"))?;
                for (code_key, code_value) in new_codes {
                    merge_code(stored, code_key, code_value)?;
                }
            }
            None => {
                // Add as new diagnostic
                let mut d = PyDict::new();
                d.insert(PyKey::str("parent_scenario"), parent_scenario.clone());
                d.insert(PyKey::str("scenario_id"), scenario_id.clone());
                d.insert(PyKey::str("step_id"), step_id.clone());
                d.insert(PyKey::str("codes"), codes.clone());
                d.insert(PyKey::str("message"), message.clone());
                self.diagnostics.push(d);
            }
        }
        self.diagnostics_codes.extend(py_iter(codes)?);
        Ok(())
    }

    /// `_extend_or_set(target, key, value, dedupe=False)`: extend when both the existing
    /// and the new value are lists (optionally without duplicates), else replace.
    ///
    /// # Errors
    /// `TypeError` (`unhashable type`, unorderable keys) on the `dedupe` path.
    pub fn extend_or_set(&self, target: &mut PyDict, key: &PyKey, value: &PyValue, dedupe: bool) -> Result<(), PyException> {
        extend_or_set(target, key, value, dedupe)
    }

    /// `add_scenario_output(scenario_name, step_output=None, scenario_output=None,
    /// diag_codes=None, headers=None, *, dedupe_diag_entries=False)`.
    ///
    /// # Errors
    /// `TypeError` for an unhashable scenario name; `AttributeError` for non-dict
    /// arguments, as Python raises them.
    pub fn add_scenario_output(
        &mut self,
        scenario_name: &PyValue,
        step_output: Option<&PyValue>,
        scenario_output: Option<&PyValue>,
        diag_codes: Option<&PyValue>,
        headers: Option<&PyValue>,
        dedupe_diag_entries: bool,
    ) -> Result<(), PyException> {
        let name = key_of(scenario_name)?;
        // Ensure container exists
        if !self.scenario_output.contains_key(&name) {
            let mut results = PyDict::new();
            results.insert(PyKey::str("step_details"), PyValue::List(Vec::new()));
            let mut block = PyDict::new();
            block.insert(PyKey::str("headers"), PyValue::Dict(PyDict::new()));
            block.insert(PyKey::str("results"), PyValue::Dict(results));
            block.insert(PyKey::str("diagnostic_result_codes"), PyValue::Dict(PyDict::new()));
            self.scenario_output.insert(name.clone(), PyValue::Dict(block));
        }
        let entry = match self.scenario_output.get_mut(&name) {
            Some(PyValue::Dict(entry)) => entry,
            Some(other) => return Err(type_error(format!("'{}' object is not subscriptable", other.tp_name()))),
            None => return Err(PyException::builtin("KeyError", py_fmt::repr(&name.0))),
        };

        // Merge scenario_output into results (only top-level keys)
        if let Some(so) = scenario_output.filter(|v| v.is_truthy()) {
            let PyValue::Dict(so) = so else { return Err(attribute_error(so, "items")) };
            // Python reference: cpact/result_builder/result_builder.py:388
            // Both branches (k in allowed_header_keys {"status", "start_time", "end_time"}
            // or not) set entry["results"][k].
            let results = setitem_target(entry, "results")?;
            for (k, v) in so {
                results.insert(k.clone(), v.clone());
            }
        }
        if let Some(h) = headers.filter(|v| v.is_truthy()) {
            let PyValue::Dict(h) = h else { return Err(attribute_error(h, "items")) };
            let target = setitem_target(entry, "headers")?;
            for (k, v) in h {
                target.insert(k.clone(), v.clone());
            }
        }
        // Append step_output into step_details
        if let Some(step) = step_output.filter(|v| v.is_truthy()) {
            let results = match entry.get_mut(&StrKey("results")) {
                Some(PyValue::Dict(d)) => d,
                Some(other) => return Err(attribute_error(other, "setdefault")),
                None => return Err(key_error("results")),
            };
            let details = results.entry(PyKey::str("step_details")).or_insert_with(|| PyValue::List(Vec::new()));
            match details {
                // avoid modifying the caller's dict
                PyValue::List(items) => items.push(step.clone()),
                other => return Err(attribute_error(other, "append")),
            }
        }
        // Merge diagnostic codes
        if let Some(dc) = diag_codes.filter(|v| v.is_truthy()) {
            let PyValue::Dict(dc) = dc else { return Err(attribute_error(dc, "items")) };
            let target = entry
                .entry(PyKey::str("diagnostic_result_codes"))
                .or_insert_with(|| PyValue::Dict(PyDict::new()));
            let PyValue::Dict(target) = target else {
                return Err(type_error(format!("'{}' object does not support item assignment", target.tp_name())));
            };
            for (code_key, code_value) in dc {
                extend_or_set(target, code_key, code_value, dedupe_diag_entries)?;
            }
        }
        Ok(())
    }

    /// `dump_scenario_output(file_path)`.
    ///
    /// # Errors
    /// `OSError` / JSON encoding errors from writing the file.
    pub fn dump_scenario_output(&self, file_path: &str) -> Result<(), PyException> {
        atomic_write_json(file_path, &PyValue::Dict(self.scenario_output.clone()), 4)?;
        // Python reference: cpact/result_builder/result_builder.py:418
        self.logger.info(format!("Results saved to {file_path}"));
        Ok(())
    }

    /// `dump_custom_scenario_output(file_path, scenario_output)` (no log line).
    ///
    /// # Errors
    /// `OSError` / JSON encoding errors from writing the file.
    pub fn dump_custom_scenario_output(&self, file_path: &str, scenario_output: &PyValue) -> Result<(), PyException> {
        atomic_write_json(file_path, scenario_output, 4)
    }

    /// `add_diagnostic_keys(tc_id, step_id, key, value)`.
    ///
    /// # Errors
    /// `TypeError` for unhashable ids/keys.
    pub fn add_diagnostic_keys(
        &mut self,
        tc_id: &PyValue,
        step_id: &PyValue,
        key: &PyValue,
        value: &PyValue,
    ) -> Result<(), PyException> {
        let tc = key_of(tc_id)?;
        let tc_map = self.keys_to_set.entry(tc).or_insert_with(|| PyValue::Dict(PyDict::new()));
        let PyValue::Dict(tc_map) = tc_map else {
            return Err(type_error(format!("'{}' object does not support item assignment", tc_map.tp_name())));
        };
        let step = key_of(step_id)?;
        let step_map = tc_map.entry(step).or_insert_with(|| PyValue::Dict(PyDict::new()));
        let PyValue::Dict(step_map) = step_map else {
            return Err(type_error(format!("'{}' object does not support item assignment", step_map.tp_name())));
        };
        step_map.insert(key_of(key)?, value.clone());
        Ok(())
    }

    /// `get_diagnostic_keys(tc_id)`: `self.keys_to_set.get(tc_id, {})`.
    ///
    /// # Errors
    /// `TypeError` for an unhashable id.
    pub fn get_diagnostic_keys(&self, tc_id: &PyValue) -> Result<PyValue, PyException> {
        let tc = key_of(tc_id)?;
        Ok(self.keys_to_set.get(&tc).cloned().unwrap_or_else(|| PyValue::Dict(PyDict::new())))
    }

    /// `get_results()`: `{"diagnostic_codes", "diagnostics", "keys", "steps"}`.
    #[must_use]
    pub fn get_results(&self) -> PyValue {
        let mut d = PyDict::new();
        d.insert(PyKey::str("diagnostic_codes"), PyValue::List(self.diagnostics_codes.clone()));
        d.insert(
            PyKey::str("diagnostics"),
            PyValue::List(self.diagnostics.iter().cloned().map(PyValue::Dict).collect()),
        );
        d.insert(PyKey::str("keys"), PyValue::Dict(self.keys_to_set.clone()));
        d.insert(
            PyKey::str("steps"),
            PyValue::List(self.step_results.iter().cloned().map(PyValue::Dict).collect()),
        );
        PyValue::Dict(d)
    }

    /// `get_step_results()`.
    #[must_use]
    pub fn get_step_results(&self) -> &[PyDict] {
        &self.step_results
    }
}

/// `entry[name]` as the dict a `entry[name][k] = v` assignment targets.
fn setitem_target<'a>(entry: &'a mut PyDict, name: &str) -> Result<&'a mut PyDict, PyException> {
    match entry.get_mut(&StrKey(name)) {
        Some(PyValue::Dict(d)) => Ok(d),
        Some(other) => Err(type_error(format!("'{}' object does not support item assignment", other.tp_name()))),
        None => Err(key_error(name)),
    }
}

/// `ResultCollector._extend_or_set` (it uses no instance state).
fn extend_or_set(target: &mut PyDict, key: &PyKey, value: &PyValue, dedupe: bool) -> Result<(), PyException> {
    let (Some(PyValue::List(current)), PyValue::List(new_items)) = (target.get_mut(key), value) else {
        target.insert(key.clone(), value.clone());
        return Ok(());
    };
    if dedupe {
        // extend while avoiding duplicates (preserves original order)
        let mut seen: HashSet<PyKey> = HashSet::new();
        for item in current.iter() {
            seen.insert(key_of(item)?);
        }
        for item in new_items {
            let tup = match item {
                PyValue::Dict(d) => PyValue::Tuple(sorted_items(d)?),
                other => other.clone(),
            };
            let k = key_of(&tup)?;
            if !seen.contains(&k) {
                current.push(item.clone());
                seen.insert(k);
            }
        }
    } else {
        current.extend(new_items.iter().cloned());
    }
    Ok(())
}

/// One iteration of `add_diagnostic`'s merge loop:
///
/// ```python
/// if code_key in existing["codes"]:
///     if isinstance(existing["codes"][code_key], list) and isinstance(code_value, list):
///         existing["codes"][code_key].extend(code_value)
///     else:
///         existing["codes"][code_key] = {"Message": code_value}
/// else:
///     existing["codes"][code_key] = {"Message": code_value}
/// ```
fn merge_code(stored: &mut PyValue, code_key: &PyKey, code_value: &PyValue) -> Result<(), PyException> {
    if let PyValue::Dict(codes) = stored {
        match codes.get_mut(code_key) {
            Some(PyValue::List(current)) if matches!(code_value, PyValue::List(_)) => {
                current.extend(code_value.as_list().unwrap_or_default().iter().cloned());
            }
            Some(slot) => *slot = message_dict(code_value),
            None => {
                codes.insert(code_key.clone(), message_dict(code_value));
            }
        }
        return Ok(());
    }
    // The stored codes are a non-dict value an earlier call passed (CPACT's callers
    // always pass dicts): Python's container operations on it.
    if py_contains(stored, &code_key.0)? {
        let current = sequence_getitem(stored, &code_key.0)?;
        if matches!((&current, code_value), (PyValue::List(_), PyValue::List(_))) {
            // `existing["codes"][code_key].extend(code_value)` mutates the inner list.
            if let (PyValue::List(items), PyValue::Int(i)) = (&mut *stored, &code_key.0)
                && let Some(PyValue::List(inner)) = py_index(items.len(), *i).and_then(|at| items.get_mut(at))
            {
                inner.extend(code_value.as_list().unwrap_or_default().iter().cloned());
            }
            return Ok(());
        }
    }
    sequence_setitem(stored, &code_key.0, message_dict(code_value))
}

#[cfg(test)]
mod tests;
