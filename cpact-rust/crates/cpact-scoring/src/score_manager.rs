// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of `cpact/scoring/score_manager.py`: the thread-safe singleton
//! [`ScoreManager`] (execution contexts, events, local and tree scores, configuration)
//! and the rule-based [`ProfileEngine`].
//!
//! Locking (P10/P24). Python guards the singleton with `_singleton_lock`
//! (`threading.Lock`), the registry with `_contexts_lock` (`RLock`) and each context with
//! its own `RLock`; the lock order is always registry → context. Here: a `Mutex` for the
//! singleton slot, a `Mutex` around the registry (re-entrant Python call chains such as
//! `start_run → _link_child → _require` and the recursive `delete_run` take the guard
//! once and pass the map down), a `Mutex` per context, and an `RwLock` for `_config`.
//! Python reads some context fields without the context lock (`calculate_tree_score`'s
//! `ctx.total_steps`); here every read takes the lock, which only removes torn reads.
//!
//! The modules log nothing.

use crate::error::ScoringError;
use crate::py::no_get_attribute;
use cpact_pyshim::py_builtins::{count_to_float, float as py_float, hash_key, int_to_float};
use cpact_pyshim::py_datetime::time_time;
use cpact_pyshim::py_pathlib::{path_exists, path_str};
use crate::score_models::{
    CategoryScore, Event, EventType, ScoreContext, ScoreContextState, ScoreResult, ScoringConfig, deep_merge,
    default_config,
};
use cpact_pyshim::py_fmt::{repr, round, str as py_str};
use cpact_pyshim::py_exception::OsApi;
use cpact_pyshim::py_io::{Encoding, TextIoError, read_text};
use cpact_pyshim::py_json::{self, DecodeError};
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use indexmap::IndexMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

/// `sys.getrecursionlimit()`: the depth at which the recursive `delete_run` and
/// `_collect_subtree._walk` raise `RecursionError` (Python's exact depth also counts
/// the caller's frames; only cycles reach it in practice).
const RECURSION_LIMIT: usize = 1000;

/// The `RecursionError` text the oracle raises from the recursive `delete_run`.
const RECURSION_MESSAGE: &str = "maximum recursion depth exceeded while calling a Python object";

/// `"spec/input/score_weights.json"`, relative to the program root.
// Python reference: cpact/scoring/score_manager.py:84
const DEFAULT_CONFIG_REL: &str = "spec/input/score_weights.json";

/// `_DEFAULT_CONFIG_PATH` as `str(path)`; `None` until first computed.
static DEFAULT_CONFIG_PATH: RwLock<Option<String>> = RwLock::new(None);

/// `ScoreManager._instance`, guarded by `ScoreManager._singleton_lock`.
static INSTANCE: Mutex<Option<Arc<ScoreManager>>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `str(_DEFAULT_CONFIG_PATH)`.
///
/// Python resolves `<root>/spec/input/score_weights.json` where `<root>` is the
/// directory holding the `cpact` package (and `main.py`). The `cpact` launcher sets it
/// from the shared package root (decision D13: the executable's folder when `spec/` sits
/// next to it, otherwise the working directory) with [`set_default_config_path`] before
/// any recipe runs. Without that call (library use, tests) the fallback is the directory
/// of the running executable (relative to the working directory if it cannot be
/// determined).
#[must_use]
pub fn default_config_path() -> String {
    if let Some(p) = DEFAULT_CONFIG_PATH.read().unwrap_or_else(PoisonError::into_inner).as_ref() {
        return p.clone();
    }
    let root = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    let joined = match root {
        Some(root) => root.join(DEFAULT_CONFIG_REL).to_string_lossy().into_owned(),
        None => DEFAULT_CONFIG_REL.to_owned(),
    };
    DEFAULT_CONFIG_PATH.write().unwrap_or_else(PoisonError::into_inner).get_or_insert(path_str(&joined)).clone()
}

/// `score_manager._DEFAULT_CONFIG_PATH = Path(path)` (module attribute assignment).
pub fn set_default_config_path(path: &str) {
    *DEFAULT_CONFIG_PATH.write().unwrap_or_else(PoisonError::into_inner) = Some(path_str(path));
}

/// The attributes `ScoreManager.record_schema_validation` reads from its duck-typed
/// `validation_result` (CPACT passes a `SchemaValidationResult`).
pub trait SchemaValidationOutcome {
    /// `validation_result.recipe_schema_valid` (`bool | None`).
    fn recipe_schema_valid(&self) -> PyValue;
    /// `validation_result.map_schema_valid` (`bool | None`).
    fn map_schema_valid(&self) -> PyValue;
    /// `getattr(validation_result, "recipe_schema", ...)`: `None` when the object has no
    /// such attribute (CPACT's `SchemaValidationResult` has none).
    fn recipe_schema(&self) -> Option<PyValue> {
        None
    }
    /// `getattr(validation_result, "map_schema", ...)`: `None` when absent.
    fn map_schema(&self) -> Option<PyValue> {
        None
    }
}

/// The attribute `ScoreManager.record_execution_step` reads from `execution_result`.
pub trait ExecutionOutcome {
    /// `execution_result.passed`.
    fn passed(&self) -> PyValue;
}

type Registry = IndexMap<PyKey, Arc<ScoreContext>>;

/// `class ScoreManager`: thread-safe singleton coordinating scoring.
// Python reference: cpact/scoring/score_manager.py:89
#[derive(Debug)]
pub struct ScoreManager {
    /// `_contexts` guarded by `_contexts_lock`; insertion order is Python's dict order.
    contexts: Mutex<Registry>,
    /// `_config`.
    config: RwLock<Arc<ScoringConfig>>,
}

impl ScoreManager {
    /// `ScoreManager(config_path)`: the one instance, created (and its configuration
    /// loaded) on the first call; `config_path` is ignored once it exists.
    ///
    /// If loading fails nothing is kept, so the next call tries again (Python keeps a
    /// half-built instance with `_initialized = False` and re-runs `__init__`).
    ///
    /// # Errors
    /// Whatever [`ScoreManager::load_config`] raises.
    pub fn new(config_path: Option<&str>) -> Result<Arc<Self>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:132 (__new__), :143 (__init__)
        let mut slot = lock(&INSTANCE);
        if let Some(instance) = slot.as_ref() {
            return Ok(Arc::clone(instance));
        }
        let config = load_config_from(config_path)?;
        let instance = Arc::new(Self { contexts: Mutex::new(IndexMap::new()), config: RwLock::new(Arc::new(config)) });
        *slot = Some(Arc::clone(&instance));
        Ok(instance)
    }

    /// `ScoreManager.instance(config_path)`: same as [`ScoreManager::new`].
    ///
    /// # Errors
    /// See [`ScoreManager::new`].
    pub fn instance(config_path: Option<&str>) -> Result<Arc<Self>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:164
        Self::new(config_path)
    }

    /// `ScoreManager.reset_instance()`: discard the singleton.
    pub fn reset_instance() {
        // Python reference: cpact/scoring/score_manager.py:169
        *lock(&INSTANCE) = None;
    }

    /// `load_config(config_path)`: load and merge configuration and make it active.
    ///
    /// # Errors
    /// `ValueError` (`Could not parse config {path}: {exc}`, `Config root must be an
    /// object: {path}`, invalid weights), `AttributeError`/`TypeError`/`OverflowError`
    /// from [`ScoringConfig::from_dict`], `RecursionError` from the JSON decoder, and
    /// `OSError`/`UnicodeDecodeError` from reading the file.
    pub fn load_config(&self, config_path: Option<&str>) -> Result<Arc<ScoringConfig>, ScoringError> {
        let config = Arc::new(load_config_from(config_path)?);
        // "Persist when called post-init so callers can reconfigure at runtime."
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&config);
        Ok(config)
    }

    /// `config` property: the active configuration.
    #[must_use]
    pub fn config(&self) -> Arc<ScoringConfig> {
        Arc::clone(&self.config.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn contexts(&self) -> MutexGuard<'_, Registry> {
        lock(&self.contexts)
    }

    // -- lifecycle ----------------------------------------------------------------

    /// `start_run(execution_id, recipe_name, parent_execution_id=None)`: start an
    /// execution, or return the active context with that id.
    ///
    /// # Errors
    /// `ValueError` for a falsy id or an already completed execution; `TypeError` for an
    /// unhashable id; `KeyError` when `parent_execution_id` is unknown (raised after the
    /// new context is registered, as in Python).
    pub fn start_run(
        &self,
        execution_id: PyValue,
        recipe_name: PyValue,
        parent_execution_id: PyValue,
    ) -> Result<Arc<ScoreContext>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:213
        if !execution_id.is_truthy() {
            return Err(ScoringError::Value("execution_id must be a non-empty string".to_owned()));
        }
        let mut contexts = self.contexts();
        let key = hash_key(&execution_id)?;
        if let Some(existing) = contexts.get(&key) {
            if existing.lock().end_time.is_none() {
                return Ok(Arc::clone(existing));
            }
            return Err(ScoringError::Value(format!("Execution '{}' has already completed.", py_str(&execution_id))));
        }
        let has_parent = !matches!(parent_execution_id, PyValue::None);
        let context = Arc::new(ScoreContext::new(execution_id, recipe_name, parent_execution_id, Some(time_time())));
        contexts.insert(key, Arc::clone(&context));
        if has_parent {
            Self::link_child_in(&contexts, &context.parent_execution_id, &context.execution_id)?;
        }
        Ok(context)
    }

    /// `start_nested_run(parent_execution_id, execution_id, recipe_name)`: start a child
    /// run and record a `NESTED_RECIPE` event on the parent.
    ///
    /// # Errors
    /// See [`ScoreManager::start_run`] and [`ScoreManager::emit_event`].
    pub fn start_nested_run(
        &self,
        parent_execution_id: &PyValue,
        execution_id: &PyValue,
        recipe_name: &PyValue,
    ) -> Result<Arc<ScoreContext>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:259
        let context = self.start_run(execution_id.clone(), recipe_name.clone(), parent_execution_id.clone())?;
        let mut metadata = PyDict::new();
        metadata.insert(PyKey::str("child_execution_id"), execution_id.clone());
        metadata.insert(PyKey::str("recipe_name"), recipe_name.clone());
        self.emit_event(parent_execution_id, EventType::NestedRecipe, PyValue::Bool(true), Some(metadata))?;
        Ok(context)
    }

    /// `_link_child(parent_execution_id, child_execution_id)` with the registry lock
    /// already held (Python re-enters its `RLock`).
    fn link_child_in(contexts: &Registry, parent_execution_id: &PyValue, child_execution_id: &PyValue) -> Result<(), ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:282
        let parent = Self::require_in(contexts, parent_execution_id)?;
        let mut st = parent.lock();
        if !st.child_execution_ids.contains(child_execution_id) {
            st.child_execution_ids.push(child_execution_id.clone());
        }
        Ok(())
    }

    /// `end_run(execution_id)`: stamp the end time.
    ///
    /// # Errors
    /// `KeyError` for an unknown id, `TypeError` for an unhashable one.
    pub fn end_run(&self, execution_id: &PyValue) -> Result<Arc<ScoreContext>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:289
        let context = self.require(execution_id)?;
        context.lock().end_time = Some(time_time());
        Ok(context)
    }

    /// `reset_run(execution_id)`: clear accumulated scores (keeps it registered).
    ///
    /// # Errors
    /// `KeyError` for an unknown id, `TypeError` for an unhashable one.
    pub fn reset_run(&self, execution_id: &PyValue) -> Result<Arc<ScoreContext>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:296
        let context = self.require(execution_id)?;
        context.reset();
        Ok(context)
    }

    /// `delete_run(execution_id, *, recursive=False)`.
    ///
    /// # Errors
    /// `KeyError` for an unknown id, `TypeError` for an unhashable id or child id,
    /// `RecursionError` for a cycle when `recursive` (deletions done before it stay).
    pub fn delete_run(&self, execution_id: &PyValue, recursive: bool) -> Result<(), ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:302
        let mut contexts = self.contexts();
        Self::delete_in(&mut contexts, execution_id, recursive)
    }

    /// The recursive `delete_run` with an explicit frame stack (a cycle recurses until
    /// `RecursionError`; 1000 native frames would overflow small thread stacks). Each
    /// frame finishes (detach + `del`) only after all its children, and an error stops
    /// everything pending, exactly as the exception unwinds Python's frames.
    fn delete_in(contexts: &mut Registry, execution_id: &PyValue, recursive: bool) -> Result<(), ScoringError> {
        struct Frame {
            execution_id: PyValue,
            context: Arc<ScoreContext>,
            children: Vec<PyValue>,
            next: usize,
        }
        let enter = |contexts: &Registry, stack: &[Frame], execution_id: &PyValue, recursive: bool| {
            if stack.len() >= RECURSION_LIMIT {
                return Err(ScoringError::Recursion(RECURSION_MESSAGE.to_owned()));
            }
            let context = Self::require_in(contexts, execution_id)?;
            // `list(context.child_execution_ids)` (Python reads it without the lock).
            let children = if recursive { context.lock().child_execution_ids.clone() } else { Vec::new() };
            Ok(Frame { execution_id: execution_id.clone(), context, children, next: 0 })
        };
        let mut stack = vec![enter(contexts, &[], execution_id, recursive)?];
        while let Some(top) = stack.last_mut() {
            if let Some(child_id) = top.children.get(top.next).cloned() {
                top.next = top.next.saturating_add(1);
                if contexts.contains_key(&hash_key(&child_id)?) {
                    let frame = enter(contexts, &stack, &child_id, true)?;
                    stack.push(frame);
                }
                continue;
            }
            let Some(frame) = stack.pop() else { break };
            // Detach from parent.
            let parent_id = &frame.context.parent_execution_id;
            if parent_id.is_truthy()
                && let Some(parent) = contexts.get(&hash_key(parent_id)?)
            {
                let mut st = parent.lock();
                if let Some(pos) = st.child_execution_ids.iter().position(|c| *c == frame.execution_id) {
                    st.child_execution_ids.remove(pos);
                }
            }
            // `del self._contexts[execution_id]`: later keys keep their order.
            contexts.shift_remove(&hash_key(&frame.execution_id)?);
        }
        Ok(())
    }

    // -- registry access ------------------------------------------------------------

    /// `get_context(execution_id)`: the context, or `None` if absent.
    ///
    /// # Errors
    /// `TypeError` for an unhashable id.
    pub fn get_context(&self, execution_id: &PyValue) -> Result<Option<Arc<ScoreContext>>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:335
        let key = hash_key(execution_id)?;
        Ok(self.contexts().get(&key).map(Arc::clone))
    }

    /// `_require(execution_id)`.
    fn require(&self, execution_id: &PyValue) -> Result<Arc<ScoreContext>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:340
        let contexts = self.contexts();
        Self::require_in(&contexts, execution_id)
    }

    fn require_in(contexts: &Registry, execution_id: &PyValue) -> Result<Arc<ScoreContext>, ScoringError> {
        let key = hash_key(execution_id)?;
        contexts
            .get(&key)
            .map(Arc::clone)
            .ok_or_else(|| ScoringError::Key(format!("Unknown execution_id: {}", repr(execution_id))))
    }

    /// `all_execution_ids()`: every registered id, in registration order.
    #[must_use]
    pub fn all_execution_ids(&self) -> Vec<PyValue> {
        // Python reference: cpact/scoring/score_manager.py:348
        self.contexts().keys().map(|k| k.0.clone()).collect()
    }

    /// `get_all_results()`: [`ScoreManager::calculate`] for every execution.
    ///
    /// # Errors
    /// `KeyError` if an execution is deleted concurrently.
    pub fn get_all_results(&self) -> Result<Vec<ScoreResult>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:353
        let execution_ids = self.all_execution_ids();
        execution_ids.iter().map(|id| self.calculate(id)).collect()
    }

    /// `get_root_results()`: results of the executions without a parent.
    ///
    /// # Errors
    /// `KeyError` if an execution is deleted concurrently.
    pub fn get_root_results(&self) -> Result<Vec<ScoreResult>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:362
        let roots: Vec<PyValue> = self
            .contexts()
            .values()
            .filter(|ctx| matches!(ctx.parent_execution_id, PyValue::None))
            .map(|ctx| ctx.execution_id.clone())
            .collect();
        roots.iter().map(|eid| self.calculate(eid)).collect()
    }

    /// `root_execution_ids()`: ids of the executions without a parent.
    #[must_use]
    pub fn root_execution_ids(&self) -> Vec<PyValue> {
        // Python reference: cpact/scoring/score_manager.py:376
        self.contexts()
            .iter()
            .filter(|(_, ctx)| matches!(ctx.parent_execution_id, PyValue::None))
            .map(|(eid, _)| eid.0.clone())
            .collect()
    }

    // -- event API ------------------------------------------------------------------

    /// `emit_event(execution_id, event_type, passed=True, metadata=None)`: record an
    /// event and fold it into the context. (Python's `TypeError` for a non-`EventType`
    /// argument is enforced by the type system.)
    ///
    /// # Errors
    /// `KeyError`/`TypeError` for the id; `ValueError`/`TypeError`/`OverflowError` from
    /// `float(metadata["score"])` of a `PROFILE_SCORE` event, raised after the event was
    /// appended (as in Python).
    pub fn emit_event(
        &self,
        execution_id: &PyValue,
        event_type: EventType,
        passed: PyValue,
        metadata: Option<PyDict>,
    ) -> Result<Arc<Event>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:386
        let context = self.require(execution_id)?;
        let metadata = metadata.filter(|m| !m.is_empty()).unwrap_or_default();
        let event = Arc::new(Event::new(event_type, passed, metadata));
        let mut st = context.lock();
        st.events.push(Arc::clone(&event));
        Self::apply_event(&mut st, &event)?;
        Ok(event)
    }

    /// `_apply_event(context, event)` (caller holds the context lock).
    fn apply_event(st: &mut ScoreContextState, event: &Event) -> Result<(), ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:416
        match event.event_type {
            EventType::SchemaValidation => {
                st.schema_exists = true;
                st.schema_passed = event.passed.clone();
            }
            EventType::MapValidation => {
                st.map_exists = true;
                st.map_passed = event.passed.clone();
            }
            EventType::ExecutionStep => {
                st.total_steps = st.total_steps.saturating_add(1);
                if event.passed.is_truthy() {
                    st.passed_steps = st.passed_steps.saturating_add(1);
                } else {
                    st.failed_steps = st.failed_steps.saturating_add(1);
                }
            }
            EventType::ProfileScore => {
                let score = match event.metadata.get(&StrKey("score")) {
                    Some(v) => py_float(v)?,
                    None => 0.0,
                };
                st.profile_score += score;
            }
            EventType::NestedRecipe => {
                if let Some(child_id) = event.metadata.get(&StrKey("child_execution_id"))
                    && child_id.is_truthy()
                    && !st.child_execution_ids.contains(child_id)
                {
                    st.child_execution_ids.push(child_id.clone());
                }
            }
        }
        Ok(())
    }

    // -- convenience wrappers ---------------------------------------------------------

    /// `schema_validation(execution_id, passed=True, metadata=None)`.
    ///
    /// # Errors
    /// See [`ScoreManager::emit_event`].
    pub fn schema_validation(&self, execution_id: &PyValue, passed: PyValue, metadata: Option<PyDict>) -> Result<Arc<Event>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:439
        self.emit_event(execution_id, EventType::SchemaValidation, passed, metadata)
    }

    /// `map_validation(execution_id, passed=True, metadata=None)`.
    ///
    /// # Errors
    /// See [`ScoreManager::emit_event`].
    pub fn map_validation(&self, execution_id: &PyValue, passed: PyValue, metadata: Option<PyDict>) -> Result<Arc<Event>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:450
        self.emit_event(execution_id, EventType::MapValidation, passed, metadata)
    }

    /// `execution_step(execution_id, passed=True, metadata=None)`: adds `score`
    /// (`0` or the execution weight) and `max_score` to a copy of `metadata`.
    ///
    /// # Errors
    /// See [`ScoreManager::emit_event`].
    pub fn execution_step(&self, execution_id: &PyValue, passed: PyValue, metadata: Option<PyDict>) -> Result<Arc<Event>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:459
        let mut metadata = metadata.unwrap_or_default();
        let score = if passed.is_truthy() { PyValue::Float(self.config().execution_weight) } else { PyValue::Int(0) };
        metadata.insert(PyKey::str("score"), score);
        metadata.insert(PyKey::str("max_score"), PyValue::Float(self.config().execution_weight));
        self.emit_event(execution_id, EventType::ExecutionStep, passed, Some(metadata))
    }

    /// `record_execution_step(execution_id, execution_result)`.
    ///
    /// # Errors
    /// See [`ScoreManager::emit_event`].
    pub fn record_execution_step(&self, execution_id: &PyValue, execution_result: &impl ExecutionOutcome) -> Result<(), ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:475
        self.execution_step(execution_id, execution_result.passed(), Some(PyDict::new()))?;
        Ok(())
    }

    /// `add_profile_score(execution_id, score, metadata=None)`.
    ///
    /// # Errors
    /// See [`ScoreManager::emit_event`].
    pub fn add_profile_score(&self, execution_id: &PyValue, score: f64, metadata: Option<PyDict>) -> Result<Arc<Event>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:480
        let mut meta = metadata.unwrap_or_default();
        meta.insert(PyKey::str("score"), PyValue::Float(score));
        self.emit_event(execution_id, EventType::ProfileScore, PyValue::Bool(true), Some(meta))
    }

    /// `record_schema_validation(execution_id, validation_result)`: one schema and one
    /// map event.
    ///
    /// # Errors
    /// See [`ScoreManager::emit_event`] (the map event is not recorded if the schema
    /// event fails).
    pub fn record_schema_validation(
        &self,
        execution_id: &PyValue,
        validation_result: &impl SchemaValidationOutcome,
    ) -> Result<(), ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:496
        let recipe_valid = validation_result.recipe_schema_valid();
        let mut metadata = PyDict::new();
        metadata.insert(
            PyKey::str("file"),
            validation_result.recipe_schema().unwrap_or_else(|| PyValue::Str("Recipe Schema".to_owned())),
        );
        metadata.insert(PyKey::str("validator"), PyValue::Str("RecipeSchemaValidator".to_owned()));
        let score = if recipe_valid.is_truthy() { PyValue::Float(self.config().schema_weight) } else { PyValue::Int(0) };
        metadata.insert(PyKey::str("score"), score);
        metadata.insert(PyKey::str("max_score"), PyValue::Float(self.config().schema_weight));
        let message = if recipe_valid.is_truthy() { "Schema validation passed" } else { "Schema validation failed" };
        metadata.insert(PyKey::str("message"), PyValue::Str(message.to_owned()));
        self.schema_validation(execution_id, recipe_valid, Some(metadata))?;

        let map_valid = validation_result.map_schema_valid();
        let mut metadata = PyDict::new();
        metadata.insert(
            PyKey::str("file"),
            validation_result.map_schema().unwrap_or_else(|| PyValue::Str("Recipe Map".to_owned())),
        );
        metadata.insert(PyKey::str("validator"), PyValue::Str("MapSchemaValidator".to_owned()));
        let score = if map_valid.is_truthy() { PyValue::Float(self.config().map_weight) } else { PyValue::Int(0) };
        metadata.insert(PyKey::str("score"), score);
        metadata.insert(PyKey::str("max_score"), PyValue::Float(self.config().map_weight));
        let message = if map_valid.is_truthy() { "Map validation passed" } else { "Map validation failed" };
        metadata.insert(PyKey::str("message"), PyValue::Str(message.to_owned()));
        self.map_validation(execution_id, map_valid, Some(metadata))?;
        Ok(())
    }

    // -- scoring ----------------------------------------------------------------------

    /// `calculate(execution_id)`: the local normalised score (absent categories are not
    /// penalised; Execution is always present).
    ///
    /// # Errors
    /// `KeyError` for an unknown id, `TypeError` for an unhashable one.
    pub fn calculate(&self, execution_id: &PyValue) -> Result<ScoreResult, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:544
        let context = self.require(execution_id)?;
        let cfg = self.config();
        let st = context.lock();
        let pass_fail = |exists: bool, passed: &PyValue| {
            if !exists {
                "N/A"
            } else if passed.is_truthy() {
                "PASS"
            } else {
                "FAIL"
            }
        };
        let mut categories: Vec<CategoryScore> = Vec::with_capacity(3);

        // Schema category (present iff a schema validation event arrived).
        let schema_earned = if st.schema_passed.is_truthy() { cfg.schema_weight } else { 0.0 };
        categories.push(CategoryScore {
            name: "Schema".to_owned(),
            earned: if st.schema_exists { schema_earned } else { 0.0 },
            maximum: cfg.schema_weight,
            status: pass_fail(st.schema_exists, &st.schema_passed).to_owned(),
            present: st.schema_exists,
        });
        // Map category (optional).
        let map_earned = if st.map_passed.is_truthy() { cfg.map_weight } else { 0.0 };
        categories.push(CategoryScore {
            name: "Map".to_owned(),
            earned: if st.map_exists { map_earned } else { 0.0 },
            maximum: cfg.map_weight,
            status: pass_fail(st.map_exists, &st.map_passed).to_owned(),
            present: st.map_exists,
        });
        // Execution category.
        let (exec_earned, exec_status) = if st.total_steps == 0 {
            (0.0, "NOT EXECUTED".to_owned())
        } else {
            let earned = (int_to_float(st.passed_steps) / int_to_float(st.total_steps)) * cfg.execution_weight;
            let status = if st.failed_steps > 0 {
                format!("{}/{} (Failed: {})", st.passed_steps, st.total_steps, st.failed_steps)
            } else {
                format!("{}/{}", st.passed_steps, st.total_steps)
            };
            (earned, status)
        };
        categories.push(CategoryScore {
            name: "Execution".to_owned(),
            earned: exec_earned,
            maximum: cfg.execution_weight,
            status: exec_status,
            present: true,
        });

        // `sum(...)`: CPython 3.11 adds floats left to right from `0`.
        let earned = categories.iter().filter(|c| c.present).fold(0.0, |acc, c| acc + c.earned);
        let available = categories.iter().filter(|c| c.present).fold(0.0, |acc, c| acc + c.maximum);
        let final_score = if available > 0.0 { (earned / available) * 100.0 } else { 0.0 };
        Ok(ScoreResult {
            execution_id: context.execution_id.clone(),
            recipe_name: context.recipe_name.clone(),
            categories,
            earned_score: earned,
            available_score: available,
            final_score: round(final_score, 2),
            profile_score: st.profile_score,
            total_steps: st.total_steps,
            passed_steps: st.passed_steps,
        })
    }

    /// `calculate_tree_score(execution_id)`: step-weighted average of the local scores
    /// of the subtree (simple mean when it has no steps; `0.0` for an unknown id).
    ///
    /// # Errors
    /// `TypeError` for an unhashable id in the tree, `KeyError` if a node is deleted
    /// concurrently, `RecursionError` for a tree deeper than Python's limit.
    pub fn calculate_tree_score(&self, execution_id: &PyValue) -> Result<f64, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:639
        let nodes = self.collect_subtree(execution_id)?;
        let mut weighted_sum = 0.0;
        let mut total_weight: i64 = 0;
        let mut local_scores: Vec<f64> = Vec::with_capacity(nodes.len());
        for ctx in &nodes {
            let local = self.calculate(&ctx.execution_id)?.final_score;
            local_scores.push(local);
            let weight = ctx.lock().total_steps;
            weighted_sum += local * int_to_float(weight);
            total_weight = total_weight.saturating_add(weight);
        }
        if total_weight > 0 {
            return Ok(weighted_sum / int_to_float(total_weight));
        }
        if !local_scores.is_empty() {
            let sum = local_scores.iter().fold(0.0, |acc, s| acc + s);
            return Ok(sum / count_to_float(local_scores.len()));
        }
        Ok(0.0)
    }

    /// `_collect_subtree(execution_id)`: the subtree in depth-first pre-order, cycle-safe.
    fn collect_subtree(&self, execution_id: &PyValue) -> Result<Vec<Arc<ScoreContext>>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:667
        let mut ordered = Vec::new();
        let mut visited = HashSet::new();
        // `_walk(eid)` (score_manager.py:676) with an explicit stack of the children
        // still to visit per active call; a call that returns early pushes nothing.
        let mut stack: Vec<std::vec::IntoIter<PyValue>> = Vec::new();
        let mut call = Some(execution_id.clone());
        loop {
            if let Some(eid) = call.take() {
                if stack.len() >= RECURSION_LIMIT {
                    return Err(ScoringError::Recursion(RECURSION_MESSAGE.to_owned()));
                }
                if visited.insert(hash_key(&eid)?)
                    && let Some(ctx) = self.get_context(&eid)?
                {
                    let children = ctx.lock().child_execution_ids.clone();
                    ordered.push(ctx);
                    stack.push(children.into_iter());
                }
            }
            let Some(top) = stack.last_mut() else { break };
            match top.next() {
                Some(child) => call = Some(child),
                None => {
                    stack.pop();
                }
            }
        }
        Ok(ordered)
    }
}

/// The body of `ScoreManager.load_config` up to the `ScoringConfig` (persisting it is
/// the caller's part).
fn load_config_from(config_path: Option<&str>) -> Result<ScoringConfig, ScoringError> {
    // Python reference: cpact/scoring/score_manager.py:175
    let mut merged = default_config();
    // `Path(config_path) if config_path else _DEFAULT_CONFIG_PATH`
    let path = match config_path {
        Some(p) if !p.is_empty() => path_str(p),
        Some(_) | None => default_config_path(),
    };
    if path_exists(Path::new(&path)).map_err(|e| TextIoError::os(e, Some(&path), OsApi::Win32))? {
        let text = read_text(&path, Some(Encoding::Utf8))?;
        let user_cfg = match py_json::loads(&text) {
            Ok(v) => v,
            Err(DecodeError::Json(exc)) => {
                // `raise ValueError(f"Could not parse config {path}: {exc}") from exc`
                // Python reference: cpact/scoring/score_manager.py:197
                let message = format!("Could not parse config {path}: {exc}");
                return Err(ScoringError::ValueFromJson { message, cause: exc });
            }
            Err(err @ DecodeError::Recursion(_)) => return Err(ScoringError::Recursion(err.to_string())),
        };
        let PyValue::Dict(user_cfg) = user_cfg else {
            // Python reference: cpact/scoring/score_manager.py:199
            return Err(ScoringError::Value(format!("Config root must be an object: {path}")));
        };
        merged = deep_merge(&merged, &user_cfg);
    }
    ScoringConfig::from_dict(&merged)
}

/// `class ProfileEngine`: applies declarative profile rules to an execution's events
/// and feeds the bonus back through [`ScoreManager::add_profile_score`].
// Python reference: cpact/scoring/score_manager.py:696
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileEngine {
    pub rules: Vec<PyValue>,
    pub match_field: String,
}

impl ProfileEngine {
    /// `match_field`'s default.
    pub const DEFAULT_MATCH_FIELD: &'static str = "detail";

    /// `ProfileEngine(rules=None, config_path=None, match_field="detail")`: `rules` wins
    /// over `config_path`.
    ///
    /// # Errors
    /// See `_load_rules`: `FileNotFoundError`, `json.JSONDecodeError`, `AttributeError`,
    /// `ValueError`, `RecursionError`, `OSError`/`UnicodeDecodeError`.
    pub fn new(rules: Option<Vec<PyValue>>, config_path: Option<&str>, match_field: &str) -> Result<Self, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:715
        let rules = match (rules, config_path) {
            (Some(rules), _) => rules,
            (None, Some(path)) => Self::load_rules(path)?,
            (None, None) => Vec::new(),
        };
        Ok(Self { rules, match_field: match_field.to_owned() })
    }

    /// `_load_rules(Path(path))`: the `profile_rules` array of a JSON file.
    fn load_rules(path: &str) -> Result<Vec<PyValue>, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:744
        let path = path_str(path);
        if !path_exists(Path::new(&path)).map_err(|e| TextIoError::os(e, Some(&path), OsApi::Win32))? {
            return Err(ScoringError::FileNotFound(format!("Profile config not found: {path}")));
        }
        let text = read_text(&path, Some(Encoding::Utf8))?;
        let data = match py_json::loads(&text) {
            Ok(v) => v,
            Err(DecodeError::Json(exc)) => return Err(ScoringError::JsonDecode(exc)),
            Err(err @ DecodeError::Recursion(_)) => return Err(ScoringError::Recursion(err.to_string())),
        };
        let rules = match &data {
            PyValue::Dict(d) => d.get(&StrKey("profile_rules")).cloned().unwrap_or(PyValue::List(Vec::new())),
            other => return Err(no_get_attribute(other)),
        };
        match rules {
            PyValue::List(rules) => Ok(rules),
            // CATCH-ALL: `not isinstance(rules, list)`.
            _ => Err(ScoringError::Value("'profile_rules' must be a list".to_owned())),
        }
    }

    /// `_rule_matches(rule, metadata)`: whether `rule` matches an event's metadata.
    ///
    /// # Errors
    /// `AttributeError` when `rule` is not a dict.
    pub fn rule_matches(&self, rule: &PyValue, metadata: &PyDict) -> Result<bool, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:754
        let PyValue::Dict(rule) = rule else {
            return Err(no_get_attribute(rule));
        };
        let none = PyValue::None;
        let rule_step = rule.get(&StrKey("step_type")).unwrap_or(&none);
        let meta_step = metadata.get(&StrKey("step_type")).unwrap_or(&none);
        if rule_step != meta_step {
            return Ok(false);
        }
        let needle = match rule.get(&StrKey("contains")) {
            None | Some(PyValue::None) => return Ok(true),
            Some(needle) => needle,
        };
        let haystack_str = match metadata.get(&StrKey(&self.match_field)) {
            Some(haystack) if !matches!(haystack, PyValue::None) => py_str(haystack),
            // `str(metadata)`: formatting a dict needs it as a value.
            Some(_) | None => py_str(&PyValue::Dict(metadata.clone())),
        };
        Ok(haystack_str.contains(&py_str(needle)))
    }

    /// `evaluate(execution_id, manager=None)`: score one execution against the rules and
    /// feed the difference from the engine's previous award back to the manager.
    /// Returns the total bonus.
    ///
    /// # Errors
    /// `KeyError` for an unknown id, `TypeError` for an unhashable one, errors of
    /// `ScoreManager()` when `manager` is `None`, `AttributeError` for a non-dict rule,
    /// and `float()` errors of rule or event scores.
    pub fn evaluate(&self, execution_id: &PyValue, manager: Option<&ScoreManager>) -> Result<f64, ScoringError> {
        // Python reference: cpact/scoring/score_manager.py:765
        let singleton;
        let manager = match manager {
            Some(m) => m,
            None => {
                singleton = ScoreManager::new(None)?;
                &*singleton
            }
        };
        let context = manager
            .get_context(execution_id)?
            .ok_or_else(|| ScoringError::Key(format!("Unknown execution_id: {}", repr(execution_id))))?;

        let mut total = 0.0;
        let (step_events, already_awarded) = {
            let st = context.lock();
            let step_events: Vec<Arc<Event>> =
                st.events.iter().filter(|e| e.event_type == EventType::ExecutionStep).map(Arc::clone).collect();
            let mut already_awarded = 0.0;
            for e in st.events.iter().filter(|e| {
                e.event_type == EventType::ProfileScore
                    && e.metadata.get(&StrKey("source")).and_then(PyValue::as_str) == Some("profile_engine")
            }) {
                already_awarded += match e.metadata.get(&StrKey("score")) {
                    Some(v) => py_float(v)?,
                    None => 0.0,
                };
            }
            (step_events, already_awarded)
        };
        for event in &step_events {
            for rule in &self.rules {
                if self.rule_matches(rule, &event.metadata)? {
                    let score = match rule.as_dict().and_then(|r| r.get(&StrKey("score"))) {
                        Some(v) => py_float(v)?,
                        None => 0.0,
                    };
                    total += score;
                }
            }
        }

        let delta = total - already_awarded;
        // `if delta:` (NaN is truthy).
        if delta != 0.0 || delta.is_nan() {
            let mut metadata = PyDict::new();
            metadata.insert(PyKey::str("source"), PyValue::Str("profile_engine".to_owned()));
            manager.add_profile_score(execution_id, delta, Some(metadata))?;
        }
        Ok(total)
    }
}
