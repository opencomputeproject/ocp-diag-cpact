// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/core/orchestrator.py` (`Orchestrator`).
//!
//! Entry point for running one parsed scenario (`cpact/main.py`'s `run_test` builds an
//! [`ExecutionContext`] and calls [`Orchestrator::run`]).

use std::sync::Arc;

use cpact_connections::logic::docker_executor::DockerExecutor;
use cpact_pylibs::ocptv::{self, DiagnosisType, Dut, LogSeverity, TestResult, TestRun, TestStatus};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_ops::py_len;
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_results::result_builder::{ResultCollector, lock as rc_lock};
use cpact_utils::logger_utils::{OCPTVFileWriter, TestLogger};
use indexmap::IndexMap;

use super::context::{Context, ExecutionContext};
use super::scenario_runner::{MAX_WORKERS, step_title};
use super::step_executor::StepExecutor;
use super::thread_pool::ThreadPoolExecutor;
use crate::executor::scenario_invoker::{hms, local_timestamp};
use crate::expression::{CONTINUED_STEP_RUN_FRAME, STEP_RUN_FRAME};
use crate::pyobj::{
    Obj, OcptvResultExt as _, PyResultExt as _, ScenarioStep, dict, fstr, get, get_or, getitem, iterate,
    key_of, s, scoped, slice_prefix, time,
};

/// One entry of `finalize_all_continued_steps`'s result.
#[derive(Debug, Clone, PartialEq)]
pub struct ContinuedResult {
    /// `"output"`.
    pub output: PyValue,
    /// `"status"`: `"error"` or `"success"`.
    pub status: &'static str,
    /// `"error"`: the message, or `None` on success.
    pub error: Option<String>,
}

/// `class Orchestrator`. Python reference: cpact/core/orchestrator.py:53
pub struct Orchestrator {
    /// `self.logger`.
    pub logger: Logger,
    /// `self.context` (`Context.get_instance()`).
    pub context: Arc<Context>,
    /// `self.execution_context`.
    pub execution_context: ExecutionContext,
    /// `self.executor_continue` (`ThreadPoolExecutor(max_workers=5)`).
    pub executor_continue: Arc<ThreadPoolExecutor>,
    /// `self.scenario_path` (set by `run`).
    scenario_path: Option<String>,
}

impl std::fmt::Debug for Orchestrator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Orchestrator").finish_non_exhaustive()
    }
}

impl Orchestrator {
    /// `Orchestrator(execution_context)`. Python reference: cpact/core/orchestrator.py:54
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(execution_context: ExecutionContext) -> Result<Self, PyException> {
        Ok(Self {
            logger: TestLogger::instance()?.get_logger(),
            context: Context::get_instance(),
            execution_context,
            executor_continue: Arc::new(ThreadPoolExecutor::new(MAX_WORKERS)),
            scenario_path: None,
        })
    }

    /// `run(test_scenario, scenario_path)`. Python reference: cpact/core/orchestrator.py:68
    ///
    /// # Errors
    /// Every exception the steps let escape (Python lets them reach `main`).
    pub fn run(&mut self, test_scenario: &PyValue, scenario_path: Option<&str>) -> Result<(), PyException> {
        let ocptv_writer = OCPTVFileWriter::new(TestLogger::instance()?, get(test_scenario, "test_name")?)?;
        // Configure OCP TV to use our custom writer
        ocptv::config(Some(Arc::new(ocptv_writer)), Some(true));
        self.scenario_path = scenario_path.map(str::to_owned);
        self.build_metadata(test_scenario, scenario_path)?;
        let docker_steps = get_or(test_scenario, "docker", PyValue::List(Vec::new()))?;
        if docker_steps.is_truthy() {
            self.load_dockers(test_scenario)?;
        }
        self.run_steps(test_scenario)
    }

    /// `_build_metadata(scenario, scenario_path)`. Python reference: cpact/core/orchestrator.py:89
    fn build_metadata(&self, scenario: &PyValue, scenario_path: Option<&str>) -> Result<(), PyException> {
        self.context.set_py("test_id", get(scenario, "test_id")?);
        self.context.set_py("test_name", get(scenario, "test_name")?);
        self.context.set_py("test_group", get(scenario, "test_group")?);
        self.context.set_py("scenario_parent", get(scenario, "test_name")?);
        self.context.set_py("scenario_path", scenario_path.map_or(PyValue::None, s));
        // Python reference: cpact/core/orchestrator.py:103
        self.logger.info(format!("Test Metadata set: ID={}", fstr(&get(scenario, "test_id")?)));
        Ok(())
    }

    /// `load_dockers(scenario)`. Python reference: cpact/core/orchestrator.py:105
    ///
    /// # Errors
    /// What constructing or starting a container raises.
    pub fn load_dockers(&self, scenario: &PyValue) -> Result<(), PyException> {
        let docker_steps = get_or(scenario, "docker", PyValue::List(Vec::new()))?;
        if !docker_steps.is_truthy() {
            self.logger.info("No Docker steps found in scenario.");
            return Ok(());
        }
        let items = iterate(&docker_steps)?;
        for (step_index, step_data) in items.iter().enumerate() {
            let index = i64::try_from(step_index).unwrap_or(i64::MAX);
            self.logger.info(format!(
                "Loading Docker step {}/{}: {}",
                index.saturating_add(1),
                py_len(&docker_steps)?,
                fstr(&get_or(step_data, "container_name", s("Unnamed"))?)
            ));
            let data: &PyDict = step_data
                .as_dict()
                .ok_or_else(|| cpact_pyshim::py_ops::attribute_error(step_data, "get"))?;
            let docker_executor = Arc::new(DockerExecutor::new(data, PyValue::Int(index))?);
            docker_executor.load_docker()?;
            if !self.context.contains("docker_steps") {
                self.context.set("docker_steps", Obj::Dict(IndexMap::new()));
            }
            let key = key_of(&get(step_data, "container_name")?)?;
            let mut st = self.context.lock();
            match st.data.get_mut(&PyKey::str("docker_steps")) {
                Some(Obj::Dict(d)) => {
                    d.insert(key, Obj::Docker(docker_executor));
                }
                Some(other) => {
                    return Err(PyException::builtin(
                        "TypeError",
                        format!("'{}' object does not support item assignment", other.type_name()),
                    ));
                }
                None => return Err(PyException::builtin("KeyError", "'docker_steps'")),
            }
        }
        self.logger.info("All Docker containers loaded successfully.");
        Ok(())
    }

    /// `self.execution_context.score_manager.execution_step(execution_id=..., passed=...,
    /// metadata={"step", "message", "duration"})`.
    fn score_step(&self, execution_id: &PyValue, passed: bool, step: PyValue, message: PyValue, duration: f64) -> Result<(), PyException> {
        let metadata = dict(vec![("step", step), ("message", message), ("duration", PyValue::Float(duration))]);
        self.execution_context.score_manager.execution_step(execution_id, PyValue::Bool(passed), Some(metadata)).py()?;
        Ok(())
    }

    /// `_run_steps(scenario)`. Python reference: cpact/core/orchestrator.py:136
    fn run_steps(&self, scenario: &PyValue) -> Result<(), PyException> {
        let steps = get(scenario, "test_steps")?;
        let steps = if steps.is_truthy() { steps } else { PyValue::List(Vec::new()) };
        self.logger.info(format!(
            "Running {} steps in scenario: {}",
            py_len(&steps)?,
            fstr(&get(scenario, "test_name")?)
        ));
        let mut start_time = time();
        let mut run: Option<TestRun> = None;
        let mut run_status = true;
        if !steps.is_truthy() {
            // A compliance scenario that executes nothing must not report PASS.
            self.logger.error(format!(
                "Scenario {} has no test_steps; marking as FAIL.",
                fstr(&get(scenario, "test_name")?)
            ));
            run_status = false;
        }
        if steps.is_truthy() {
            self.logger.info("Running inline steps...");
            let test_run = TestRun::new(get(scenario, "test_name")?, "1.0", None);
            let dut = Dut::new(getitem(scenario, "test_id")?, getitem(scenario, "test_name")?);
            test_run.start(&dut).py()?;
            test_run
                .add_log(LogSeverity::Info, format!("Running Test Scenario: {}", fstr(&get(scenario, "test_name")?)))
                .py()?;
            run = Some(test_run.clone());
            for step in iterate(&steps)? {
                let scenario_step = ScenarioStep { step: test_run.add_step(step_title(&step)?), step_details: step.clone() };
                let step_name = || get_or(&step, "step_name", s("Unnamed Step"));
                self.logger.info(format!(
                    "================= Started Executing Step {}=================",
                    fstr(&step_name()?)
                ));
                let stop = scoped(&scenario_step.step, || -> Result<bool, PyException> {
                    start_time = time();
                    self.context.set_py("start_time", PyValue::Float(start_time));
                    self.logger.info(format!("Executing step: {}", fstr(&step_name()?)));
                    let outcome = StepExecutor::new(
                        get(scenario, "test_id")?,
                        &scenario_step,
                        &self.context,
                        Some(&self.executor_continue),
                    )?
                    .at_frame(STEP_RUN_FRAME)
                    .run(false)?;
                    let end_time = time();
                    let duration = end_time - start_time;
                    if !outcome.status {
                        self.logger.error(format!("Step failed: {}", outcome.message));
                        scenario_step.step.add_diagnosis(DiagnosisType::Fail, "failed", outcome.message.as_str()).py()?;
                        // if not step.get("continue", False):
                        self.logger.info(format!(
                            "================= Completed Executing Step {} =================",
                            fstr(&step_name()?)
                        ));
                        run_status = false;
                        self.score_step(
                            &get(scenario, "test_id")?,
                            false,
                            get(&step, "step_name")?,
                            s(&outcome.message),
                            duration,
                        )?;
                        return Ok(true);
                        // raise Exception(f"Step execution failed: {message}")
                    }
                    scenario_step.step.add_diagnosis(DiagnosisType::Pass, "passed", outcome.message.as_str()).py()?;
                    self.score_step(&get(scenario, "test_id")?, true, get(&step, "step_name")?, s(&outcome.message), duration)?;
                    Ok(false)
                })?;
                if stop {
                    break;
                }
                self.logger.info(format!(
                    "================= Completed Executing Step {} =================",
                    fstr(&step_name()?)
                ));
            }
        }
        self.logger.info("Finalizing continued steps...");
        let final_results = self.finalize_all_continued_steps(&self.context)?;
        let end_time = time();
        let elapsed_time = end_time - start_time;
        if final_results.is_empty() {
            self.logger.info("No continued steps to finalize.");
        } else {
            for (step_id, result) in &final_results {
                if result.status == "error" {
                    let error = result.error.as_deref().map_or(PyValue::None, s);
                    self.logger.error(format!("[{step_id}] failed: {}", fstr(&error)));
                    run_status = false;
                    self.score_step(&get(scenario, "test_id")?, false, s(step_id), error, elapsed_time)?;
                } else {
                    let output = if result.output.is_truthy() { result.output.clone() } else { s("") };
                    self.logger.info(format!(
                        "[{step_id}] completed. Output snippet: {}",
                        fstr(&slice_prefix(&output, 100)?)
                    ));
                    self.score_step(
                        &get(scenario, "test_id")?,
                        true,
                        s(step_id),
                        s("Continued step completed"),
                        elapsed_time,
                    )?;
                }
            }
            self.logger.info("All continued steps finalized.");
        }
        if let Some(run) = &run {
            if run_status {
                run.end(TestStatus::Complete, TestResult::Pass).py()?;
            } else {
                run.end(TestStatus::Error, TestResult::Fail).py()?;
            }
        }
        self.executor_continue.shutdown(true);
        if self.context.get("docker_steps").is_truthy() {
            self.logger.info("Stopping all Docker containers...");
            let executors: Vec<Arc<DockerExecutor>> = match self.context.get("docker_steps") {
                Obj::Dict(d) => d
                    .values()
                    .filter_map(|v| match v {
                        Obj::Docker(ex) => Some(Arc::clone(ex)),
                        // CATCH-ALL: only DockerExecutors are stored there.
                        _ => None,
                    })
                    .collect(),
                // CATCH-ALL: `docker_steps` is always a dict.
                _ => Vec::new(),
            };
            for docker_executor in executors {
                docker_executor.stop_container()?;
            }
            self.logger.info("All Docker containers stopped.");
        }

        let end_time = time();
        let duration = end_time - start_time;
        let start_timestamp = local_timestamp(start_time)?;
        let end_timestamp = local_timestamp(end_time)?;
        // Convert duration to HH:MM:SS
        let formatted_duration = hms(duration)?;
        let scenario_output = dict(vec![
            ("status", s(if run_status { "PASS" } else { "FAIL" })),
            ("start_timestamp", s(&start_timestamp)),
            ("end_timestamp", s(&end_timestamp)),
            ("duration", s(&formatted_duration)),
        ]);
        let scenario_name = getitem(scenario, "test_name")?;
        let headers = dict(vec![
            ("test_id", get(scenario, "test_id")?),
            ("test_name", get(scenario, "test_name")?),
            ("test_group", get(scenario, "test_group")?),
            ("tags", get_or(scenario, "tags", PyValue::List(Vec::new()))?),
            ("description", get_or(scenario, "description", s(""))?),
            ("map_file", get_or(scenario, "map_file", s(""))?),
            ("scenario_path", self.scenario_path.as_deref().map_or(PyValue::None, s)),
        ]);
        rc_lock(&ResultCollector::get_instance()?).add_scenario_output(
            &scenario_name,
            None,
            Some(&PyValue::Dict(scenario_output)),
            None,
            Some(&PyValue::Dict(headers)),
            false,
        )?;
        Ok(())
    }

    /// `finalize_all_continued_steps(context)`: validate every continued step not yet
    /// validated; keyed `"<scenario_id>:<step_id>"`.
    /// Python reference: cpact/core/orchestrator.py:298
    ///
    /// # Errors
    /// What validating a step lets escape.
    pub fn finalize_all_continued_steps(&self, context: &Context) -> Result<IndexMap<String, ContinuedResult>, PyException> {
        let mut results: IndexMap<String, ContinuedResult> = IndexMap::new();
        self.logger.debug(format!("Finalizing continued steps in context: {}", context.continued_steps_repr()));
        let keys: Vec<(PyKey, Vec<PyKey>)> =
            context.lock().continued_steps.iter().map(|(sid, steps)| (sid.clone(), steps.keys().cloned().collect())).collect();
        for (scenario_key, step_keys) in keys {
            let scenario_id = scenario_key.0.clone();
            for step_key in step_keys {
                let step_id = step_key.0.clone();
                let info = context.lock().continued_steps.get(&scenario_key).and_then(|m| m.get(&step_key)).cloned();
                let Some(info) = info else { continue };
                self.logger.info(format!("Finalizing continued step: {}, {}", fstr(&scenario_id), fstr(&step_id)));
                let flag = |k: &str| info.get(&PyKey::str(k)).cloned().unwrap_or(Obj::none());
                if flag("validated").is_truthy() {
                    self.logger.info(format!(
                        "Step {} {} already validated. Skipping.",
                        fstr(&scenario_id),
                        fstr(&step_id)
                    ));
                    continue; // Skip already validated ones
                }
                let _future = flag("future");
                let scenario_step = flag("step");
                let continue_step = match &scenario_step {
                    Obj::Step(st) => Obj::Py(st.step_details.clone()),
                    other if other.is_truthy() => {
                        return Err(PyException::builtin(
                            "AttributeError",
                            format!("'{}' object has no attribute 'step_details'", other.type_name()),
                        ));
                    }
                    // CATCH-ALL: falsy: `info.get("step")` is that value.
                    other => other.clone(),
                };
                if !continue_step.is_truthy() {
                    self.logger.warning(format!(
                        "No step found for continued step {} {}. Skipping.",
                        fstr(&scenario_id),
                        fstr(&step_id)
                    ));
                    continue;
                }
                let continue_step = continue_step.as_py().cloned().unwrap_or(PyValue::None);
                let conn_type = get_or(&continue_step, "connection_type", s("local"))?;
                self.logger.info(format!(
                    "Connection type for step {} {}: {}",
                    fstr(&scenario_id),
                    fstr(&step_id),
                    fstr(&conn_type)
                ));
                // self._build_metadata(scenario_info)
                self.context.set_py("scenario_id", scenario_id.clone());
                let Obj::Step(scenario_step) = scenario_step else {
                    // A truthy non-step was rejected above; a falsy one was skipped.
                    continue;
                };
                let outcome =
                    StepExecutor::new(scenario_id.clone(), &scenario_step, &self.context, Some(&self.executor_continue))?
                        // Orchestrator._run_steps -> finalize_all_continued_steps -> StepExecutor.run
                        .at_frame(CONTINUED_STEP_RUN_FRAME)
                        .run(true)?;
                if !outcome.status {
                    self.logger.error(format!("Continued step failed: {}", outcome.message));
                }
                results.insert(
                    format!("{}:{}", fstr(&scenario_id), fstr(&step_id)),
                    ContinuedResult {
                        output: outcome.output,
                        status: if outcome.status { "success" } else { "error" },
                        error: if outcome.status { None } else { Some(outcome.message) },
                    },
                );
            }
        }
        Ok(results)
    }
}

