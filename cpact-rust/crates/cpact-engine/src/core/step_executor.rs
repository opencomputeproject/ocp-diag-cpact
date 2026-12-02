// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/core/step_executor.py` (`StepExecutor`).

use std::sync::Arc;

use cpact_pylibs::ocptv::{DiagnosisType, LogSeverity};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_ops::py_lt;
use cpact_pyshim::value::{PyDict, PyValue};
use cpact_results::result_builder::{ResultCollector, lock as rc_lock};
use cpact_utils::logger_utils::TestLogger;

use super::context::Context;
use super::thread_pool::ThreadPoolExecutor;
use crate::executor::base_executor::StepOutcome;
use crate::executor::command_executor::float_sub;
use crate::executor::common::{add_log, print_exception};
use crate::executor::executor_factory::ExecutorFactory;
use crate::expression::{ExpressionEvaluator, STEP_RUN_FRAME};
use crate::pyobj::{OcptvResultExt as _, ScenarioStep, dict, eq_str, float_gt, fstr, get, get_or, getitem, s, sleep, time};

/// `class StepExecutor`. Python reference: cpact/core/step_executor.py:49
pub struct StepExecutor {
    /// `self.logger`.
    pub logger: Logger,
    /// `self.step_details`.
    pub step_details: PyValue,
    /// `self.scenario_step`.
    pub scenario_step: ScenarioStep,
    /// `self.context`.
    pub context: Arc<Context>,
    /// `self.evaluator`.
    pub evaluator: ExpressionEvaluator,
    /// `self.scenario_id`.
    pub scenario_id: PyValue,
    /// `self.thread_executor`.
    pub thread_executor: Option<Arc<ThreadPoolExecutor>>,
    /// Python frame depth of this executor's `run` (bounds the entry-criteria
    /// `RecursionError`; see [`ExpressionEvaluator::evaluate_at`]): [`STEP_RUN_FRAME`] for a
    /// step of the recipe `main.py` runs, [`crate::expression::CONTINUED_STEP_RUN_FRAME`] when
    /// `finalize_all_continued_steps` re-runs it, plus [`crate::expression::INVOKE_SCENARIO_FRAMES`] per
    /// `invoke_scenario` level.
    pub run_frame: i64,
}

impl std::fmt::Debug for StepExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StepExecutor").field("scenario_id", &self.scenario_id).finish_non_exhaustive()
    }
}

/// `"Success" if status else "Failed"` and friends.
fn pick(status: bool, yes: &'static str, no: &'static str) -> &'static str {
    if status { yes } else { no }
}

impl StepExecutor {
    /// `StepExecutor(scenario_id, scenario_step, context, executor=None)`.
    /// Python reference: cpact/core/step_executor.py:50
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(
        scenario_id: PyValue,
        scenario_step: &ScenarioStep,
        context: &Arc<Context>,
        executor: Option<&Arc<ThreadPoolExecutor>>,
    ) -> Result<Self, PyException> {
        let logger = TestLogger::instance()?.get_logger();
        Ok(Self {
            logger,
            step_details: scenario_step.step_details.clone(),
            scenario_step: scenario_step.clone(),
            context: Arc::clone(context),
            // ExpressionEvaluator(context)
            evaluator: ExpressionEvaluator::new()?,
            scenario_id,
            thread_executor: executor.cloned(),
            run_frame: STEP_RUN_FRAME,
        })
    }

    /// Sets [`Self::run_frame`] (the caller's Python stack depth for `run`).
    #[must_use]
    pub fn at_frame(mut self, run_frame: i64) -> Self {
        self.run_frame = run_frame;
        self
    }

    /// `ResultCollector().get_instance().add_step_result(...)`.
    #[expect(clippy::too_many_arguments, reason = "the Python call's keyword arguments")]
    fn add_step_result(
        &self,
        step_id: &PyValue,
        step_name: &PyValue,
        step_type: &PyValue,
        status: &str,
        duration: PyValue,
        message: &str,
        kwargs: &PyDict,
    ) -> Result<(), PyException> {
        ResultCollector::new()?;
        let rc = ResultCollector::get_instance()?;
        let scenario_name = self.context.get_py_or("scenario_parent", self.context.get_py("test_name"));
        rc_lock(&rc).add_step_result(
            &scenario_name,
            &self.scenario_id,
            step_id,
            step_name,
            step_type,
            &s(status),
            &duration,
            &s(message),
            kwargs,
        )
    }

    /// `run(validate_continue=False)`. Python reference: cpact/core/step_executor.py:73
    ///
    /// # Errors
    /// Exceptions outside the retry loop's `try` (entry criteria, `loop` comparison,
    /// the result collector on a skip) and those raised inside its `except` handler.
    pub fn run(&self, validate_continue: bool) -> Result<StepOutcome, PyException> {
        let entry_criteria = get(&self.step_details, "entry_criteria")?;
        let _test_id = self.context.get_py("test_id");
        let diagnostic_keys = self.context.get_parameters_to_set();
        if entry_criteria.is_truthy() && !self.evaluator.evaluate_at(&entry_criteria, &diagnostic_keys, self.run_frame)? {
            // Python reference: cpact/core/step_executor.py:87
            self.logger.info(format!(
                "[SKIP] Entry criteria '{}' not met. Skipping step. {}",
                fstr(&entry_criteria),
                fstr(&PyValue::Dict(diagnostic_keys.clone()))
            ));
            let step_id = getitem(&self.step_details, "step_id")?;
            let step_name = getitem(&self.step_details, "step_name")?;
            let step_type = getitem(&self.step_details, "step_type")?;
            let details = dict(vec![("entry_criteria", entry_criteria.clone()), ("keys", PyValue::Dict(diagnostic_keys))]);
            self.add_step_result(
                &step_id,
                &step_name,
                &step_type,
                "Skip",
                PyValue::Int(0),
                "Entry criteria not met",
                &dict(vec![("details", PyValue::Dict(details))]),
            )?;
            self.scenario_step.step.add_diagnosis(DiagnosisType::Unknown, "skipped", "Entry criteria not met").py()?;
            return Ok(StepOutcome::new(PyValue::None, true, "Entry criteria not met"));
        }

        let loop_count = get_or(&self.step_details, "loop", PyValue::Int(1))?;
        let duration = get(&self.step_details, "duration")?; // in seconds
        let start_time = time();
        self.context.set_py("start_time", PyValue::Float(start_time));
        let mut attempts: i64 = 0;
        let mut outcome = StepOutcome::empty(true, "Step executed successfully");
        while py_lt(&PyValue::Int(attempts), &loop_count)? {
            match self.try_attempt(validate_continue) {
                Ok(o) => {
                    outcome = o;
                    break;
                }
                Err(e) => {
                    print_exception(&e)?;
                    let attempt = attempts.saturating_add(1);
                    let handled = || -> Result<Option<StepOutcome>, PyException> {
                        add_log(&self.scenario_step, LogSeverity::Warning, format!("[Attempt {attempt}] Step failed: {e}"))?;
                        self.logger.warning(format!("[Attempt {attempt}] Step failed: {e}"));
                        // if duration and (time.time() - start_time > duration)
                        if duration.is_truthy() && float_gt(time() - start_time, &duration)? {
                            let text = format!("[TIMEOUT] Step did not complete within {} seconds.", fstr(&duration));
                            add_log(&self.scenario_step, LogSeverity::Error, text.clone())?;
                            self.logger.error(text);
                            return Ok(Some(StepOutcome::new(
                                PyValue::None,
                                false,
                                format!("Step timed out after {} seconds", fstr(&duration)),
                            )));
                        }
                        sleep(1.0)?; // backoff
                        Ok(None)
                    };
                    outcome = StepOutcome::empty(false, format!("Step failed: {e}"));
                    match handled() {
                        Ok(Some(timed_out)) => return Ok(timed_out),
                        Ok(None) => {}
                        Err(x) => return Err(x.with_context(e)),
                    }
                    attempts = attempt;
                }
            }
        }
        Ok(outcome)
    }

    /// The `try` body of one attempt: `_execute_step`, then the failure diagnosis.
    fn try_attempt(&self, validate_continue: bool) -> Result<StepOutcome, PyException> {
        let outcome = self.execute_step(validate_continue)?;
        if !outcome.status {
            self.logger.error(format!("Step failed: {}", outcome.message));
            self.scenario_step.step.add_diagnosis(DiagnosisType::Fail, "failed", outcome.message.as_str()).py()?;
            // Exit loop if step fails and continue is not set
        }
        Ok(outcome)
    }

    /// `_execute_step(validate_continue)`. Python reference: cpact/core/step_executor.py:150
    ///
    /// # Errors
    /// What the executor, the result collector or the context raise.
    pub fn execute_step(&self, validate_continue: bool) -> Result<StepOutcome, PyException> {
        let _test_id = self.context.get_py("test_id");
        let step_type = getitem(&self.step_details, "step_type")?;
        let executor_cls = ExecutorFactory::get_executor(&step_type)?;
        let executor =
            executor_cls.instantiate(&self.scenario_step, &self.context, self.thread_executor.as_ref(), validate_continue, self.run_frame)?;
        let outcome = executor.execute()?;
        if eq_str(&getitem(&self.step_details, "step_type")?, "invoke_scenario") {
            let parent = self.context.get_py("scenario_parent");
            let PyValue::Str(parent) = parent else {
                return Err(cpact_pyshim::py_ops::attribute_error(&parent, "split"));
            };
            // ".".join(scenario_parent.split(".")[:-1])
            let parts: Vec<&str> = parent.split('.').collect();
            let parent_scenario = parts.get(..parts.len().saturating_sub(1)).unwrap_or_default().join(".");
            self.context.set_py("scenario_parent", s(&parent_scenario));
        }
        if !validate_continue {
            let step_id = getitem(&self.step_details, "step_id")?;
            let step_name = getitem(&self.step_details, "step_name")?;
            let step_type = getitem(&self.step_details, "step_type")?;
            let elapsed = float_sub(time(), &self.context.get_py("start_time"))?;
            self.add_step_result(
                &step_id,
                &step_name,
                &step_type,
                pick(outcome.status, "Success", "Failed"),
                PyValue::Float(elapsed),
                &outcome.message,
                &PyDict::new(),
            )?;
            self.scenario_step
                .step
                .add_diagnosis(
                    if outcome.status { DiagnosisType::Pass } else { DiagnosisType::Fail },
                    pick(outcome.status, "Passed", "Failed"),
                    outcome.message.as_str(),
                )
                .py()?;
        }
        let step_id = getitem(&self.step_details, "step_id")?;
        let value = PyValue::Bool(outcome.status);
        self.context.update_diagnostic_context(&self.scenario_id, &step_id, &step_id, &value)?;
        rc_lock(&ResultCollector::get_instance()?).add_diagnostic_keys(&self.scenario_id, &step_id, &step_id, &value)?;
        Ok(outcome)
    }
}
