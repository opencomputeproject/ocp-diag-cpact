// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/executor/scenario_invoker.py` (`ScenarioInvoker`).
//!
//! `ScenarioInvoker` does not derive from `BaseExecutor` (no "Initializing ..." log
//! line). Python's delayed `from cpact.core.scenario_runner import ScenarioRunner`
//! (circular import) is a plain module reference here.

use std::sync::Arc;

use cpact_pyshim::py_datetime::{datetime_fromtimestamp, datetime_strftime, gmtime, strftime};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::value::PyValue;
use cpact_results::result_builder::{ResultCollector, lock as rc_lock};
use cpact_schema::{SchemaService, ValidationRequest, ValidationResult, ValidationSource};
use cpact_scoring::ScoreManager;
use cpact_utils::path_guard::resolve_allowed_path;
use cpact_utils::path_resolver::resolve_paths_in_yaml;
use cpact_utils::scenario_parser::load_yaml_file;

use super::base_executor::{Executor, StepOutcome};
use crate::core::context::Context;
use crate::core::scenario_runner::ScenarioRunner;
use crate::core::thread_pool::ThreadPoolExecutor;
use crate::expression::{INVOKE_SCENARIO_FRAMES, STEP_RUN_FRAME};
use crate::pyobj::{PyResultExt as _, ScenarioStep, dict, fstr, get, get_or, getitem, s, time};

/// `class ScenarioInvoker`. Python reference: cpact/executor/scenario_invoker.py:47
#[derive(Debug, Clone)]
pub struct ScenarioInvoker {
    /// `self.scenario_step`.
    pub scenario_step: ScenarioStep,
    /// `self.step` (`scenario_step.step_details`).
    pub step: PyValue,
    /// `self.context`.
    pub context: Arc<Context>,
    /// `self.thread_executor`.
    pub thread_executor: Option<Arc<ThreadPoolExecutor>>,
    /// `self.validate_continue`.
    pub validate_continue: bool,
    /// Python frame depth of the `StepExecutor.run` that runs this step (the invoked
    /// recipe's steps run [`INVOKE_SCENARIO_FRAMES`] deeper).
    pub step_run_frame: i64,
}

/// `ScenarioInvoker.parent_scenario` (class attribute, never read).
pub const PARENT_SCENARIO: &str = "";

/// `datetime.fromtimestamp(t).strftime("%Y-%m-%d %H:%M:%S")`.
pub(crate) fn local_timestamp(t: f64) -> Result<String, PyException> {
    datetime_strftime(&datetime_fromtimestamp(t)?, "%Y-%m-%d %H:%M:%S")
}

/// `time.strftime("%H:%M:%S", time.gmtime(duration))`.
pub(crate) fn hms(duration: f64) -> Result<String, PyException> {
    strftime("%H:%M:%S", &gmtime(duration)?)
}

impl ScenarioInvoker {
    /// `ScenarioInvoker(scenario_step, context, thread_executor=None, validate_continue=False)`.
    /// Python reference: cpact/executor/scenario_invoker.py:50
    #[must_use]
    pub fn new(
        scenario_step: &ScenarioStep,
        context: &Arc<Context>,
        thread_executor: Option<&Arc<ThreadPoolExecutor>>,
        validate_continue: bool,
    ) -> Self {
        Self {
            scenario_step: scenario_step.clone(),
            step: scenario_step.step_details.clone(),
            context: Arc::clone(context),
            thread_executor: thread_executor.cloned(),
            validate_continue,
            step_run_frame: STEP_RUN_FRAME,
        }
    }

    /// Sets [`Self::step_run_frame`].
    #[must_use]
    pub fn at_frame(mut self, step_run_frame: i64) -> Self {
        self.step_run_frame = step_run_frame;
        self
    }

    /// `validate_schema(schema_type, schema_file, data, logger)` (no CPACT caller; the
    /// call in `execute` is commented out). `caller_frames` is the Python frame depth of
    /// this method's caller (`cpact_schema::RUN_CALLER_FRAMES` conventions).
    /// Python reference: cpact/executor/scenario_invoker.py:174
    ///
    /// # Errors
    /// What `SchemaService` raises.
    pub fn validate_schema(
        &self,
        schema_type: &str,
        schema_file: Option<&[String]>,
        data: &str,
        logger: Option<Logger>,
        caller_frames: usize,
    ) -> Result<ValidationResult, PyException> {
        let service = SchemaService::new(logger, caller_frames.saturating_add(1))?;
        let request = ValidationRequest::new(
            ValidationSource::Str(data.to_owned()),
            schema_type,
            schema_file.and_then(|f| f.first().cloned()),
        );
        service.validate(&request, true)
    }
}

impl Executor for ScenarioInvoker {
    /// `execute()`. Python reference: cpact/executor/scenario_invoker.py:72
    fn execute(&self) -> Result<StepOutcome, PyException> {
        let scenario_path = get(&self.step, "scenario_path")?;
        if !scenario_path.is_truthy() {
            // Python reference: cpact/executor/scenario_invoker.py:87
            return Err(PyException::builtin("ValueError", "Scenario path is required for ScenarioInvoker step."));
        }
        let parent_scenario_path = self.context.get_py("scenario_path");
        let scenario_path =
            resolve_allowed_path(&scenario_path, "scenario_path", parent_scenario_path.as_str(), None).py()?;
        let doc = load_yaml_file(&scenario_path)?;
        // resolve_paths_in_yaml(scenario_data["test_scenario"], scenario_data.get("paths", {}))
        let mut scenario_data = getitem(&doc, "test_scenario")?;
        let paths = get_or(&doc, "paths", PyValue::Dict(cpact_pyshim::value::PyDict::new()))?;
        resolve_paths_in_yaml(&mut scenario_data, Some(&paths), false).py()?;
        let parent_scenario = format!(
            "{}.{}",
            fstr(&self.context.get_py("scenario_parent")),
            fstr(&get(&scenario_data, "test_name")?)
        );
        let parent_id = self.context.get_py("test_id");
        self.context.set_py("parent_recipe_id", parent_id.clone());
        let execution_id = s(&format!("{}.{}", fstr(&parent_id), fstr(&get(&scenario_data, "test_id")?)));
        let start_time = time();
        self.context.set_py("scenario_parent", s(&parent_scenario));
        let score_manager = ScoreManager::instance(None).py()?;
        score_manager.start_nested_run(&parent_id, &execution_id, &get(&scenario_data, "test_name")?).py()?;
        let runner = ScenarioRunner::new(
            scenario_data.clone(),
            &self.context,
            self.thread_executor.as_ref(),
            self.validate_continue,
            Some(Arc::clone(&score_manager)),
        )?
        // StepExecutor._execute_step -> ScenarioInvoker.execute -> ScenarioRunner.run -> _run
        // -> StepExecutor.run
        .with_step_run_frame(self.step_run_frame.saturating_add(INVOKE_SCENARIO_FRAMES));
        // Paths inside the child recipe are allowed relative to the child's folder.
        self.context.set_py("scenario_path", s(&scenario_path));
        let run = runner.run();
        // finally:
        self.context.set_py("scenario_path", parent_scenario_path);
        let outcome = run?;

        let end_time = time();
        let duration = end_time - start_time;
        let start_timestamp = local_timestamp(start_time)?;
        let end_timestamp = local_timestamp(end_time)?;
        // Convert duration to HH:MM:SS
        let formatted_duration = hms(duration)?;
        let scenario_output = dict(vec![
            ("status", s(if outcome.status { "PASS" } else { "FAIL" })),
            ("start_timestamp", s(&start_timestamp)),
            ("end_timestamp", s(&end_timestamp)),
            ("duration", s(&formatted_duration)),
        ]);
        let headers = dict(vec![
            ("test_id", get_or(&scenario_data, "test_id", s(""))?),
            ("test_name", get_or(&scenario_data, "test_name", s(""))?),
            ("test_group", get_or(&scenario_data, "test_group", s(""))?),
            ("tags", get_or(&scenario_data, "tags", s(""))?),
            ("description", get_or(&scenario_data, "description", s(""))?),
            ("map_file", get_or(&scenario_data, "map_file", s(""))?),
            ("scenario_path", s(&scenario_path)),
        ]);
        rc_lock(&ResultCollector::get_instance()?).add_scenario_output(
            &s(&parent_scenario),
            None,
            Some(&PyValue::Dict(scenario_output)),
            None,
            Some(&PyValue::Dict(headers)),
            false,
        )?;
        score_manager.end_run(&execution_id).py()?;
        Ok(outcome)
    }
}
