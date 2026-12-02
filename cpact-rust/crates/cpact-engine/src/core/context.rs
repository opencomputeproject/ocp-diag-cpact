// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/core/context.py` (`Context`, `ExecutionContext`).
//!
//! `Context` is a process-wide singleton (`Context.get_instance()`); the Rust singleton
//! is an `Arc<Context>` whose state sits behind a mutex. Python runs every context
//! access on the main thread (background command tasks never touch it); each method
//! here locks for the duration of the Python method only, so callers must not hold
//! [`Context::lock`] across calls that use the context again.
//!
//! Python dicts that hold objects (`data["docker_steps"]`, `continued_steps`' step
//! infos with the test step and the connection) are [`ObjDict`]s; the diagnostic dicts
//! hold plain data ([`PyDict`]). Python's getters return the live dicts; here they
//! return snapshots, which every CPACT caller uses only for reading/printing before the
//! next mutation. `ResultCollector` deep-copies what it stores, so no alias is
//! observable.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use cpact_scoring::ScoreManager;
use indexmap::IndexMap;

use crate::pyobj::{Obj, ObjDict, iterate, key_of};

/// `{scenario_id: {step_id: step_info}}`.
pub type ContinuedSteps = IndexMap<PyKey, IndexMap<PyKey, ObjDict>>;

/// The instance attributes of `Context`.
#[derive(Default)]
pub struct ContextState {
    /// `self.data`.
    pub data: ObjDict,
    /// `self.diagnostic_context` (TC-wise keys-to-set).
    pub diagnostic_context: PyDict,
    /// `self.diagnostic_codes`.
    pub diagnostic_codes: PyDict,
    /// `self.continued_steps`.
    pub continued_steps: ContinuedSteps,
    /// `self.parameters_to_set`.
    pub parameters_to_set: PyDict,
}

/// `class Context`. Python reference: cpact/core/context.py:36
#[derive(Default)]
pub struct Context {
    st: Mutex<ContextState>,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context").finish_non_exhaustive()
    }
}

/// `Context._instance`.
static INSTANCE: Mutex<Option<Arc<Context>>> = Mutex::new(None);

/// `if key not in d: d[key] = {}` then `d[key]` as the dict the next assignment
/// targets (`TypeError` if an existing value is not a dict; only this module writes
/// these dicts, always with dict values).
fn sub_dict(d: &mut PyDict, key: PyKey) -> Result<&mut PyDict, PyException> {
    let slot = d.entry(key).or_insert_with(|| PyValue::Dict(PyDict::new()));
    let tp = slot.tp_name();
    slot.as_dict_mut()
        .ok_or_else(|| PyException::builtin("TypeError", format!("'{tp}' object does not support item assignment")))
}

impl Context {
    /// `Context()`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `Context.get_instance()`: the singleton, created on first use.
    /// Python reference: cpact/core/context.py:69
    #[must_use]
    pub fn get_instance() -> Arc<Self> {
        let mut slot = INSTANCE.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(slot.get_or_insert_with(|| Arc::new(Self::new())))
    }

    /// `Context._instance = None` (tests start each case with a fresh context, as the
    /// oracle capture does).
    pub fn reset_instance() {
        *INSTANCE.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The instance attributes, locked (direct attribute access in Python).
    pub fn lock(&self) -> MutexGuard<'_, ContextState> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `set(key, value)`. Python reference: cpact/core/context.py:83
    pub fn set(&self, key: &str, value: Obj) {
        self.lock().data.insert(PyKey::str(key), value);
    }

    /// `set(key, value)` for plain data.
    pub fn set_py(&self, key: &str, value: PyValue) {
        self.set(key, Obj::Py(value));
    }

    /// `get(key, default)`. Python reference: cpact/core/context.py:94
    #[must_use]
    pub fn get_or(&self, key: &str, default: Obj) -> Obj {
        self.lock().data.get(&StrKey(key)).cloned().unwrap_or(default)
    }

    /// `get(key)` (default `None`).
    #[must_use]
    pub fn get(&self, key: &str) -> Obj {
        self.get_or(key, Obj::none())
    }

    /// `get(key)` for a key holding plain data (CPACT stores objects only under
    /// `docker_steps`, which is never read through this).
    #[must_use]
    pub fn get_py(&self, key: &str) -> PyValue {
        self.get(key).as_py().cloned().unwrap_or(PyValue::None)
    }

    /// `get(key, default)` for plain data.
    #[must_use]
    pub fn get_py_or(&self, key: &str, default: PyValue) -> PyValue {
        match self.get_or(key, Obj::Py(default)) {
            Obj::Py(v) => v,
            // CATCH-ALL: objects are only stored under `docker_steps` (never read here).
            _ => PyValue::None,
        }
    }

    /// `key in self.get_all()`. Python reference: cpact/core/context.py:105 (`get_all`).
    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.lock().data.contains_key(&StrKey(key))
    }

    /// `get_all()` (a snapshot of `self.data`).
    #[must_use]
    pub fn get_all(&self) -> ObjDict {
        self.lock().data.clone()
    }

    /// `add_continued_step(scenario_id, step_id, step_info)`.
    /// Python reference: cpact/core/context.py:115
    ///
    /// # Errors
    /// `TypeError` for unhashable ids.
    pub fn add_continued_step(&self, scenario_id: &PyValue, step_id: &PyValue, step_info: ObjDict) -> Result<(), PyException> {
        let sk = key_of(scenario_id)?;
        let mut st = self.lock();
        let steps = st.continued_steps.entry(sk).or_default();
        steps.insert(key_of(step_id)?, step_info);
        Ok(())
    }

    /// `update_continue_step(scenario_id, step_id, step_info)`: `dict.update` of an
    /// existing entry, else [`Self::add_continued_step`].
    /// Python reference: cpact/core/context.py:132
    ///
    /// # Errors
    /// `TypeError` for unhashable ids.
    pub fn update_continue_step(&self, scenario_id: &PyValue, step_id: &PyValue, step_info: ObjDict) -> Result<(), PyException> {
        let sk = key_of(scenario_id)?;
        {
            let mut st = self.lock();
            if let Some(steps) = st.continued_steps.get_mut(&sk)
                && let Some(info) = steps.get_mut(&key_of(step_id)?)
            {
                for (k, v) in step_info {
                    info.insert(k, v);
                }
                return Ok(());
            }
        }
        self.add_continued_step(scenario_id, step_id, step_info)
    }

    /// `mark_validated(scenario_id, step_id)`. Python reference: cpact/core/context.py:151
    ///
    /// # Errors
    /// `TypeError` for unhashable ids.
    pub fn mark_validated(&self, scenario_id: &PyValue, step_id: &PyValue) -> Result<(), PyException> {
        let sk = key_of(scenario_id)?;
        let mut st = self.lock();
        if let Some(steps) = st.continued_steps.get_mut(&sk)
            && let Some(info) = steps.get_mut(&key_of(step_id)?)
        {
            info.insert(PyKey::str("validated"), Obj::Py(PyValue::Bool(true)));
        }
        Ok(())
    }

    /// `update_diagnostic_context(tc_id, step_id, key, value)`.
    /// Python reference: cpact/core/context.py:166
    ///
    /// # Errors
    /// `TypeError` for unhashable ids/keys.
    pub fn update_diagnostic_context(
        &self,
        tc_id: &PyValue,
        step_id: &PyValue,
        key: &PyValue,
        value: &PyValue,
    ) -> Result<(), PyException> {
        let mut st = self.lock();
        let keys = sub_dict(&mut st.diagnostic_context, PyKey::str("keys"))?;
        let tc = sub_dict(keys, key_of(tc_id)?)?;
        let step = sub_dict(tc, key_of(step_id)?)?;
        let k = key_of(key)?;
        step.insert(k.clone(), value.clone());
        st.parameters_to_set.insert(k, value.clone());
        Ok(())
    }

    /// `add_diagnostic_code(tc_id, step_id, codes)`: `list.extend(codes)` (a dict
    /// extends with its keys). Python reference: cpact/core/context.py:188
    ///
    /// # Errors
    /// `TypeError` for unhashable ids or non-iterable `codes`.
    pub fn add_diagnostic_code(&self, tc_id: &PyValue, step_id: &PyValue, codes: &PyValue) -> Result<(), PyException> {
        let mut st = self.lock();
        let all = sub_dict(&mut st.diagnostic_codes, PyKey::str("diag_code"))?;
        let tc = sub_dict(all, key_of(tc_id)?)?;
        let slot = tc.entry(key_of(step_id)?).or_insert_with(|| PyValue::List(Vec::new()));
        let items = iterate(codes)?;
        match slot {
            PyValue::List(list) => {
                list.extend(items);
                Ok(())
            }
            // CATCH-ALL: only this method writes these slots, always lists.
            other => Err(cpact_pyshim::py_ops::attribute_error(other, "extend")),
        }
    }

    /// `get_diagnostic_context()` (snapshot). Python reference: cpact/core/context.py:207
    #[must_use]
    pub fn get_diagnostic_context(&self) -> PyDict {
        self.lock().diagnostic_context.clone()
    }

    /// `get_parameters_to_set()` (snapshot). Python reference: cpact/core/context.py:215
    #[must_use]
    pub fn get_parameters_to_set(&self) -> PyDict {
        self.lock().parameters_to_set.clone()
    }

    /// `get_diagnostic_codes()` (snapshot). Python reference: cpact/core/context.py:223
    #[must_use]
    pub fn get_diagnostic_codes(&self) -> PyDict {
        self.lock().diagnostic_codes.clone()
    }

    /// `repr(self.continued_steps)`.
    #[must_use]
    pub fn continued_steps_repr(&self) -> String {
        let st = self.lock();
        let outer: Vec<String> = st
            .continued_steps
            .iter()
            .map(|(sid, steps)| {
                let inner: Vec<String> = steps
                    .iter()
                    .map(|(tid, info)| {
                        format!("{}: {}", cpact_pyshim::py_fmt::repr(&tid.0), crate::pyobj::obj_dict_repr(info))
                    })
                    .collect();
                format!("{}: {{{}}}", cpact_pyshim::py_fmt::repr(&sid.0), inner.join(", "))
            })
            .collect();
        format!("{{{}}}", outer.join(", "))
    }
}

/// `class ExecutionContext`. Python reference: cpact/core/context.py:232
#[derive(Debug, Clone)]
pub struct ExecutionContext {
    /// `self.logger`.
    pub logger: Logger,
    /// `self.score_manager`.
    pub score_manager: Arc<ScoreManager>,
}

impl ExecutionContext {
    /// `ExecutionContext(logger, score_manager)`.
    #[must_use]
    pub fn new(logger: Logger, score_manager: Arc<ScoreManager>) -> Self {
        Self { logger, score_manager }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_context_and_codes() {
        let c = Context::new();
        let s = |x: &str| PyValue::Str(x.to_owned());
        c.update_diagnostic_context(&s("T"), &s("s1"), &s("k"), &PyValue::Bool(true)).unwrap();
        assert_eq!(
            cpact_pyshim::py_fmt::repr(&PyValue::Dict(c.get_diagnostic_context())),
            "{'keys': {'T': {'s1': {'k': True}}}}"
        );
        assert_eq!(cpact_pyshim::py_fmt::repr(&PyValue::Dict(c.get_parameters_to_set())), "{'k': True}");
        let mut codes = PyDict::new();
        codes.insert(PyKey::str("0x1"), PyValue::List(vec![]));
        c.add_diagnostic_code(&s("T"), &s("s1"), &PyValue::Dict(codes)).unwrap();
        assert_eq!(
            cpact_pyshim::py_fmt::repr(&PyValue::Dict(c.get_diagnostic_codes())),
            "{'diag_code': {'T': {'s1': ['0x1']}}}"
        );
        assert_eq!(
            c.update_diagnostic_context(&PyValue::List(vec![]), &s("s"), &s("k"), &PyValue::None).unwrap_err().message,
            "unhashable type: 'list'"
        );
        assert_eq!(c.continued_steps_repr(), "{}");
    }
}
