// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/core/scenario_runner.py` (`ScenarioRunner`).

use std::sync::Arc;

use cpact_pylibs::ocptv::{self, DiagnosisType, Dut, LogSeverity, TestResult, TestRun, TestStatus};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_scoring::ScoreManager;
use cpact_utils::logger_utils::{OCPTVFileWriter, TestLogger};

use super::context::Context;
use super::step_executor::StepExecutor;
use super::thread_pool::ThreadPoolExecutor;
use crate::executor::base_executor::StepOutcome;
use crate::expression::{INVOKE_SCENARIO_FRAMES, STEP_RUN_FRAME};
use crate::pyobj::{OcptvResultExt as _, PyResultExt as _, ScenarioStep, fstr, get, get_or, getitem, iterate, s, scoped};

/// `ThreadPoolExecutor(max_workers=5)`.
pub(crate) const MAX_WORKERS: usize = 5;

/// `class ScenarioRunner`. Python reference: cpact/core/scenario_runner.py:49
pub struct ScenarioRunner {
    /// `self.logger`.
    pub logger: Logger,
    /// `self.scenario`.
    pub scenario: PyValue,
    /// `self.context`.
    pub context: Arc<Context>,
    /// `self.executor_continue`.
    pub executor_continue: Arc<ThreadPoolExecutor>,
    /// `self._owns_executor`.
    owns_executor: bool,
    /// `self.validate_continue`.
    pub validate_continue: bool,
    /// `self.score_manager`.
    pub score_manager: Arc<ScoreManager>,
    /// Python frame depth of the `StepExecutor.run` of each step (set by
    /// `ScenarioInvoker`; default: one `invoke_scenario` level below a top-level step).
    pub step_run_frame: i64,
}

impl std::fmt::Debug for ScenarioRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScenarioRunner").finish_non_exhaustive()
    }
}

/// `f"Step: ID:{step.get('step_id', 'Unnamed Step')}_{step.get('step_name', 'Unnamed Step')}"`.
pub(crate) fn step_title(step: &PyValue) -> Result<String, PyException> {
    Ok(format!(
        "Step: ID:{}_{}",
        fstr(&get_or(step, "step_id", s("Unnamed Step"))?),
        fstr(&get_or(step, "step_name", s("Unnamed Step"))?)
    ))
}

/// `{"step_id": ..., "step_name": ...}` (score metadata).
fn step_metadata(step: &PyValue) -> Result<PyDict, PyException> {
    let mut d = PyDict::new();
    d.insert(PyKey::str("step_id"), get(step, "step_id")?);
    d.insert(PyKey::str("step_name"), get(step, "step_name")?);
    Ok(d)
}

impl ScenarioRunner {
    /// `ScenarioRunner(scenario, context, thread_executor=None, validate_continue=False,
    /// score_manager=None)`. Python reference: cpact/core/scenario_runner.py:50
    ///
    /// # Errors
    /// What `TestLogger()` or `ScoreManager.instance()` raise on first use.
    pub fn new(
        scenario: PyValue,
        context: &Arc<Context>,
        thread_executor: Option<&Arc<ThreadPoolExecutor>>,
        validate_continue: bool,
        score_manager: Option<Arc<ScoreManager>>,
    ) -> Result<Self, PyException> {
        let logger = TestLogger::instance()?.get_logger();
        let executor_continue =
            thread_executor.map_or_else(|| Arc::new(ThreadPoolExecutor::new(MAX_WORKERS)), Arc::clone);
        // Only shut down a pool we created; a caller-supplied pool is theirs.
        let owns_executor = thread_executor.is_none();
        let score_manager = match score_manager {
            Some(m) => m,
            None => ScoreManager::instance(None).py()?,
        };
        Ok(Self {
            logger,
            scenario,
            context: Arc::clone(context),
            executor_continue,
            owns_executor,
            validate_continue,
            score_manager,
            step_run_frame: STEP_RUN_FRAME.saturating_add(INVOKE_SCENARIO_FRAMES),
        })
    }

    /// Sets [`Self::step_run_frame`].
    #[must_use]
    pub fn with_step_run_frame(mut self, step_run_frame: i64) -> Self {
        self.step_run_frame = step_run_frame;
        self
    }

    /// `run()`: `_run()`, then (finally) shut down an owned pool.
    /// Python reference: cpact/core/scenario_runner.py:74
    ///
    /// # Errors
    /// What `_run` raises.
    pub fn run(&self) -> Result<StepOutcome, PyException> {
        let result = self.run_inner();
        if self.owns_executor {
            self.executor_continue.shutdown(true);
        }
        result
    }

    /// `_run()`. Python reference: cpact/core/scenario_runner.py:88
    fn run_inner(&self) -> Result<StepOutcome, PyException> {
        let test_name = get(&self.scenario, "test_name")?;
        let ocptv_writer = OCPTVFileWriter::new(TestLogger::instance()?, test_name.clone())?;
        // Configure OCP TV to use our custom writer
        ocptv::config(Some(Arc::new(ocptv_writer)), Some(true));
        self.logger.info(format!("Running scenario: {}", fstr(&get(&self.scenario, "test_name")?)));
        let data = &self.scenario;
        let steps = get(data, "test_steps")?;
        let steps = if steps.is_truthy() { steps } else { PyValue::List(Vec::new()) };
        self.context.set_py("test_id", get(data, "test_id")?);
        self.context.set_py("test_name", get(data, "test_name")?);
        let run = TestRun::new(get(&self.scenario, "test_name")?, "1.0", None);
        let dut = Dut::new(getitem(&self.scenario, "test_id")?, getitem(&self.scenario, "test_name")?);
        run.start(&dut).py()?;
        let name_text = fstr(&get(&self.scenario, "test_name")?);
        run.add_log(LogSeverity::Info, format!("Running Test Scenario: {name_text}")).py()?;
        let mut run_status = true;
        let mut message = String::new();
        if !steps.is_truthy() {
            // A compliance scenario that executes nothing must not report PASS.
            message = format!("Scenario '{name_text}' has no test_steps");
            self.logger.error(&message);
            run_status = false;
        }

        let execution_id = s(&format!("{}.{}", fstr(&self.context.get_py("parent_recipe_id")), fstr(&get(data, "test_id")?)));
        for step in iterate(&steps)? {
            let title = step_title(&step)?;
            let scenario_step = ScenarioStep { step: run.add_step(title), step_details: step.clone() };
            let stop = scoped(&scenario_step.step, || -> Result<bool, PyException> {
                let executor = StepExecutor::new(
                    get(data, "test_id")?,
                    &scenario_step,
                    &self.context,
                    Some(&self.executor_continue),
                )?
                .at_frame(self.step_run_frame);
                let outcome = executor.run(self.validate_continue)?;
                message = outcome.message.clone();
                if !outcome.status {
                    self.logger.error(format!("Step '{}' failed: {}", fstr(&get(&step, "step_name")?), outcome.message));
                    scenario_step.step.add_diagnosis(DiagnosisType::Fail, "failed", outcome.message.as_str()).py()?;
                    // if not step.get("continue", False):
                    run_status = false;
                    self.score_manager
                        .execution_step(&execution_id, PyValue::Bool(false), Some(step_metadata(&step)?))
                        .py()?;
                    return Ok(true);
                }
                scenario_step.step.add_diagnosis(DiagnosisType::Pass, "passed", outcome.message.as_str()).py()?;
                self.score_manager.execution_step(&execution_id, PyValue::Bool(true), Some(step_metadata(&step)?)).py()?;
                self.logger.info(format!("Step '{}' completed successfully.", fstr(&get(&step, "step_name")?)));
                Ok(false)
            })?;
            if stop {
                break;
            }
        }

        let name_text = fstr(&get(&self.scenario, "test_name")?);
        if !run_status {
            run.add_log(LogSeverity::Error, format!("Scenario '{name_text}' encountered errors.")).py()?;
            run.end(TestStatus::Error, TestResult::Fail).py()?;
            return Ok(StepOutcome::new(PyValue::None, false, format!("Step execution failed: {message}")));
        }
        run.add_log(LogSeverity::Info, format!("Scenario '{name_text}' completed successfully.")).py()?;
        run.end(TestStatus::Complete, TestResult::Pass).py()?;
        Ok(StepOutcome::new(PyValue::None, true, "Scenario executed successfully."))
    }
}
