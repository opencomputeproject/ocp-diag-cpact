// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of `cpact/scoring/score_models.py`: scoring events, configuration and score
//! value objects, and the per-execution mutable context.
//!
//! Field order, defaults and `to_dict` key order are Python's. Python's `bool | None`
//! and `Any` fields (`passed`, ids, names, metadata) are [`PyValue`]s so `None`,
//! truthiness and their printed forms survive.

use crate::error::ScoringError;
use crate::py::no_get_attribute;
use cpact_pyshim::py_builtins::{self, BuiltinError};
use cpact_pyshim::py_datetime::time_time;
use cpact_pyshim::py_fmt::{repr, round};
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// `EventType(Enum)`: semantic categories of events emitted during a recipe execution.
// Python reference: cpact/scoring/score_models.py:94
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventType {
    SchemaValidation,
    MapValidation,
    ExecutionStep,
    ProfileScore,
    NestedRecipe,
}

impl EventType {
    /// `list(EventType)`: members in definition order.
    pub const ALL: [Self; 5] =
        [Self::SchemaValidation, Self::MapValidation, Self::ExecutionStep, Self::ProfileScore, Self::NestedRecipe];

    /// `member.value`.
    #[must_use]
    pub fn value(self) -> &'static str {
        // Python reference: cpact/scoring/score_models.py:111
        match self {
            Self::SchemaValidation => "schema_validation",
            Self::MapValidation => "map_validation",
            Self::ExecutionStep => "execution_step",
            Self::ProfileScore => "profile_score",
            Self::NestedRecipe => "nested_recipe",
        }
    }

    /// `member.name`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::SchemaValidation => "SCHEMA_VALIDATION",
            Self::MapValidation => "MAP_VALIDATION",
            Self::ExecutionStep => "EXECUTION_STEP",
            Self::ProfileScore => "PROFILE_SCORE",
            Self::NestedRecipe => "NESTED_RECIPE",
        }
    }
}

/// `EventType.__str__`: the value.
impl std::fmt::Display for EventType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.value())
    }
}

/// `@dataclass(frozen=True) class Event`: an immutable record of something that
/// happened during an execution. Shared as `Arc<Event>` (Python hands out the object
/// it stores in `ScoreContext.events`).
// Python reference: cpact/scoring/score_models.py:122
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub event_type: EventType,
    /// `passed: bool = True`; callers pass `bool | None` (`map_schema_valid`).
    pub passed: PyValue,
    pub metadata: PyDict,
    /// `field(default_factory=time.time)`.
    pub timestamp: f64,
}

impl Event {
    /// `Event(event_type, passed, metadata)`; `timestamp` is `time.time()` now.
    #[must_use]
    pub fn new(event_type: EventType, passed: PyValue, metadata: PyDict) -> Self {
        Self { event_type, passed, metadata, timestamp: time_time() }
    }

    /// `Event.to_dict()`.
    #[must_use]
    pub fn to_dict(&self) -> PyDict {
        // Python reference: cpact/scoring/score_models.py:146
        let mut d = PyDict::new();
        d.insert(PyKey::str("event_type"), PyValue::Str(self.event_type.value().to_owned()));
        d.insert(PyKey::str("passed"), self.passed.clone());
        d.insert(PyKey::str("metadata"), PyValue::Dict(self.metadata.clone()));
        d.insert(PyKey::str("timestamp"), PyValue::Float(self.timestamp));
        d
    }
}

/// `DEFAULT_CONFIG`: built-in default weights.
// Python reference: cpact/scoring/score_models.py:161
#[must_use]
pub fn default_config() -> PyDict {
    let mut weights = PyDict::new();
    weights.insert(PyKey::str("schema"), PyValue::Int(30));
    weights.insert(PyKey::str("map"), PyValue::Int(20));
    weights.insert(PyKey::str("execution"), PyValue::Int(50));
    let mut d = PyDict::new();
    d.insert(PyKey::str("weights"), PyValue::Dict(weights));
    d.insert(PyKey::str("profile_rules"), PyValue::List(Vec::new()));
    d
}

/// `deep_merge(base, override)`: recursively merge `override` onto `base` without
/// mutating inputs. Existing keys keep their position; new keys are appended.
// Python reference: cpact/scoring/score_models.py:171
#[must_use]
pub fn deep_merge(base: &PyDict, override_: &PyDict) -> PyDict {
    let mut result = base.clone();
    for (key, value) in override_ {
        let merged = match (result.get(key), value) {
            (Some(PyValue::Dict(existing)), PyValue::Dict(value)) => PyValue::Dict(deep_merge(existing, value)),
            (_, value) => value.clone(),
        };
        result.insert(key.clone(), merged);
    }
    result
}

/// `@dataclass(frozen=True) class ScoringConfig`.
// Python reference: cpact/scoring/score_models.py:201
#[derive(Debug, Clone, PartialEq)]
pub struct ScoringConfig {
    pub schema_weight: f64,
    pub map_weight: f64,
    pub execution_weight: f64,
    pub profile_rules: Vec<PyValue>,
}

impl Default for ScoringConfig {
    /// `ScoringConfig()`.
    fn default() -> Self {
        Self { schema_weight: 30.0, map_weight: 20.0, execution_weight: 50.0, profile_rules: Vec::new() }
    }
}

impl ScoringConfig {
    /// `ScoringConfig.from_dict(raw)`.
    ///
    /// # Errors
    /// `ValueError` for a bool, non-numeric, non-finite or negative weight;
    /// `AttributeError` when `weights` is a truthy non-dict; `OverflowError` for an
    /// integer weight beyond the float range; `TypeError` when `profile_rules` is a
    /// truthy non-iterable.
    pub fn from_dict(raw: &PyDict) -> Result<Self, ScoringError> {
        // Python reference: cpact/scoring/score_models.py:220
        let empty = PyDict::new();
        // weights = raw.get("weights", {}) or {}
        let weights = match raw.get(&StrKey("weights")) {
            None => &empty,
            Some(v) if !v.is_truthy() => &empty,
            Some(PyValue::Dict(d)) => d,
            Some(other) => return Err(no_get_attribute(other)),
        };
        let get = |key: &str| weights.get(&StrKey(key));
        let (d30, d20, d50) = (PyValue::Int(30), PyValue::Int(20), PyValue::Int(50));
        let candidates: [(&str, &PyValue); 3] = [
            ("schema", get("recipe_schema").or_else(|| get("schema")).unwrap_or(&d30)),
            ("map", get("map_schema").or_else(|| get("map")).unwrap_or(&d20)),
            ("execution", get("execution").unwrap_or(&d50)),
        ];
        let mut parsed = [0.0_f64; 3];
        for (slot, (name, value)) in parsed.iter_mut().zip(candidates) {
            if matches!(value, PyValue::Bool(_)) {
                // Python reference: cpact/scoring/score_models.py:243
                return Err(ScoringError::Value(format!(
                    "Invalid scoring configuration: weight '{name}' must be a number"
                )));
            }
            let number = match py_builtins::float(value) {
                Ok(n) => n,
                // `except (TypeError, ValueError)`; OverflowError propagates.
                Err(BuiltinError::Type(_) | BuiltinError::Value(_)) => {
                    return Err(ScoringError::Value(format!(
                        "Invalid scoring configuration: weight '{name}'={} is not a number",
                        repr(value)
                    )));
                }
                Err(other) => return Err(other.into()),
            };
            if !number.is_finite() || number < 0.0 {
                return Err(ScoringError::Value(format!(
                    "Invalid scoring configuration: weight '{name}'={} must be finite and >= 0",
                    repr(value)
                )));
            }
            *slot = number;
        }
        let [schema_weight, map_weight, execution_weight] = parsed;
        // profile_rules=list(raw.get("profile_rules", []) or [])
        let profile_rules = match raw.get(&StrKey("profile_rules")) {
            None => Vec::new(),
            Some(v) if !v.is_truthy() => Vec::new(),
            Some(v) => py_list(v)?,
        };
        Ok(Self { schema_weight, map_weight, execution_weight, profile_rules })
    }
}

/// `list(x)` for a truthy value.
fn py_list(v: &PyValue) -> Result<Vec<PyValue>, ScoringError> {
    match v {
        PyValue::List(items) | PyValue::Tuple(items) => Ok(items.clone()),
        PyValue::Dict(d) => Ok(d.keys().map(|k| k.0.clone()).collect()),
        PyValue::Str(s) => Ok(s.chars().map(|c| PyValue::Str(c.to_string())).collect()),
        PyValue::None
        | PyValue::Bool(_)
        | PyValue::Int(_)
        | PyValue::BigInt(_)
        | PyValue::Float(_)
        | PyValue::Date(_)
        | PyValue::DateTime(_) => Err(ScoringError::Type(format!("'{}' object is not iterable", v.tp_name()))),
    }
}

/// `@dataclass(frozen=True) class CategoryScore`: score earned within one category.
// Python reference: cpact/scoring/score_models.py:265
#[derive(Debug, Clone, PartialEq)]
pub struct CategoryScore {
    pub name: String,
    pub earned: f64,
    pub maximum: f64,
    pub status: String,
    /// `present: bool = True`.
    pub present: bool,
}

impl CategoryScore {
    /// `CategoryScore.to_dict()`.
    #[must_use]
    pub fn to_dict(&self) -> PyDict {
        // Python reference: cpact/scoring/score_models.py:291
        let mut d = PyDict::new();
        d.insert(PyKey::str("name"), PyValue::Str(self.name.clone()));
        d.insert(PyKey::str("earned"), PyValue::Float(round(self.earned, 4)));
        d.insert(PyKey::str("maximum"), PyValue::Float(round(self.maximum, 4)));
        d.insert(PyKey::str("status"), PyValue::Str(self.status.clone()));
        d.insert(PyKey::str("present"), PyValue::Bool(self.present));
        d
    }
}

/// `@dataclass(frozen=True) class ScoreResult`: the local score of one execution.
// Python reference: cpact/scoring/score_models.py:303
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreResult {
    pub execution_id: PyValue,
    pub recipe_name: PyValue,
    pub categories: Vec<CategoryScore>,
    pub earned_score: f64,
    pub available_score: f64,
    pub final_score: f64,
    /// `profile_score: float = 0.0`.
    pub profile_score: f64,
    /// `total_steps: int = 0`.
    pub total_steps: i64,
    /// `passed_steps: int = 0`.
    pub passed_steps: i64,
}

impl ScoreResult {
    /// `ScoreResult.to_dict()`.
    #[must_use]
    pub fn to_dict(&self) -> PyDict {
        // Python reference: cpact/scoring/score_models.py:334
        let mut d = PyDict::new();
        d.insert(PyKey::str("execution_id"), self.execution_id.clone());
        d.insert(PyKey::str("recipe_name"), self.recipe_name.clone());
        d.insert(
            PyKey::str("categories"),
            PyValue::List(self.categories.iter().map(|c| PyValue::Dict(c.to_dict())).collect()),
        );
        d.insert(PyKey::str("earned_score"), PyValue::Float(round(self.earned_score, 4)));
        d.insert(PyKey::str("available_score"), PyValue::Float(round(self.available_score, 4)));
        d.insert(PyKey::str("final_score"), PyValue::Float(round(self.final_score, 4)));
        d.insert(PyKey::str("profile_score"), PyValue::Float(round(self.profile_score, 4)));
        d.insert(PyKey::str("total_steps"), PyValue::Int(self.total_steps));
        d.insert(PyKey::str("passed_steps"), PyValue::Int(self.passed_steps));
        d
    }
}

/// `@dataclass class ScoreContext`: mutable state for one recipe execution.
///
/// The identity fields are never reassigned by CPACT and sit outside the lock; every
/// mutable field is in [`ScoreContextState`] behind [`ScoreContext::lock`] (Python's
/// per-context `threading.RLock`). Unlike `RLock`, the guard is not re-entrant: do not
/// call [`ScoreContext::reset`] / [`ScoreContext::to_dict`] while holding it (no CPACT
/// code path nests these acquisitions).
// Python reference: cpact/scoring/score_models.py:353
#[derive(Debug)]
pub struct ScoreContext {
    pub execution_id: PyValue,
    pub recipe_name: PyValue,
    /// `parent_execution_id: Optional[str] = None` (`PyValue::None` = no parent).
    pub parent_execution_id: PyValue,
    lock: Mutex<ScoreContextState>,
}

/// The mutable fields of [`ScoreContext`], in Python's declaration order.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreContextState {
    pub child_execution_ids: Vec<PyValue>,
    pub schema_exists: bool,
    /// `schema_passed: bool = False`; holds the event's `passed` (`bool | None`).
    pub schema_passed: PyValue,
    pub map_exists: bool,
    /// `map_passed: bool = False`; holds the event's `passed` (`bool | None`).
    pub map_passed: PyValue,
    pub total_steps: i64,
    pub passed_steps: i64,
    pub failed_steps: i64,
    pub events: Vec<Arc<Event>>,
    pub profile_score: f64,
    pub start_time: Option<f64>,
    pub end_time: Option<f64>,
}

impl Default for ScoreContextState {
    fn default() -> Self {
        Self {
            child_execution_ids: Vec::new(),
            schema_exists: false,
            schema_passed: PyValue::Bool(false),
            map_exists: false,
            map_passed: PyValue::Bool(false),
            total_steps: 0,
            passed_steps: 0,
            failed_steps: 0,
            events: Vec::new(),
            profile_score: 0.0,
            start_time: None,
            end_time: None,
        }
    }
}

impl ScoreContext {
    /// `ScoreContext(execution_id=..., recipe_name=..., parent_execution_id=...,
    /// start_time=...)`; every other field takes its dataclass default.
    #[must_use]
    pub fn new(execution_id: PyValue, recipe_name: PyValue, parent_execution_id: PyValue, start_time: Option<f64>) -> Self {
        let state = ScoreContextState { start_time, ..ScoreContextState::default() };
        Self { execution_id, recipe_name, parent_execution_id, lock: Mutex::new(state) }
    }

    /// `with context.lock:`.
    pub fn lock(&self) -> MutexGuard<'_, ScoreContextState> {
        // A panic while holding the lock cannot leave the state half-updated in a way
        // Python would not also expose (RLock has no poisoning).
        self.lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `ScoreContext.reset()`: clear accumulated scoring state, keeping identity and the
    /// parent/child topology. `failed_steps` is not reset (as in Python).
    pub fn reset(&self) {
        // Python reference: cpact/scoring/score_models.py:392
        let mut st = self.lock();
        st.schema_exists = false;
        st.schema_passed = PyValue::Bool(false);
        st.map_exists = false;
        st.map_passed = PyValue::Bool(false);
        st.total_steps = 0;
        st.passed_steps = 0;
        st.events = Vec::new();
        st.profile_score = 0.0;
        st.start_time = None;
        st.end_time = None;
    }

    /// `ScoreContext.to_dict()`.
    #[must_use]
    pub fn to_dict(&self) -> PyDict {
        // Python reference: cpact/scoring/score_models.py:411
        let st = self.lock();
        let opt = |t: Option<f64>| t.map_or(PyValue::None, PyValue::Float);
        let mut d = PyDict::new();
        d.insert(PyKey::str("execution_id"), self.execution_id.clone());
        d.insert(PyKey::str("recipe_name"), self.recipe_name.clone());
        d.insert(PyKey::str("parent_execution_id"), self.parent_execution_id.clone());
        d.insert(PyKey::str("child_execution_ids"), PyValue::List(st.child_execution_ids.clone()));
        d.insert(PyKey::str("schema_exists"), PyValue::Bool(st.schema_exists));
        d.insert(PyKey::str("schema_passed"), st.schema_passed.clone());
        d.insert(PyKey::str("map_exists"), PyValue::Bool(st.map_exists));
        d.insert(PyKey::str("map_passed"), st.map_passed.clone());
        d.insert(PyKey::str("total_steps"), PyValue::Int(st.total_steps));
        d.insert(PyKey::str("passed_steps"), PyValue::Int(st.passed_steps));
        d.insert(PyKey::str("profile_score"), PyValue::Float(st.profile_score));
        d.insert(PyKey::str("start_time"), opt(st.start_time));
        d.insert(PyKey::str("end_time"), opt(st.end_time));
        d.insert(PyKey::str("events"), PyValue::List(st.events.iter().map(|e| PyValue::Dict(e.to_dict())).collect()));
        d
    }
}

/// `@dataclass class StepResult` (defined but not used by CPACT).
///
/// `score`, `max_score` and `execution_time` are annotated `float` but default to the
/// int `0`, so they are [`PyValue`]s.
// Python reference: cpact/scoring/score_models.py:433
#[derive(Debug, Clone, PartialEq)]
pub struct StepResult {
    pub step_no: i64,
    pub step_name: String,
    pub step_type: String,
    pub status: String,
    pub score: PyValue,
    pub max_score: PyValue,
    pub execution_time: PyValue,
    pub message: String,
    pub output: String,
    pub metadata: PyDict,
}

impl StepResult {
    /// `StepResult(step_no, step_name, step_type, status)` with the dataclass defaults.
    #[must_use]
    pub fn new(step_no: i64, step_name: String, step_type: String, status: String) -> Self {
        Self {
            step_no,
            step_name,
            step_type,
            status,
            score: PyValue::Int(0),
            max_score: PyValue::Int(0),
            execution_time: PyValue::Int(0),
            message: String::new(),
            output: String::new(),
            metadata: PyDict::new(),
        }
    }
}
