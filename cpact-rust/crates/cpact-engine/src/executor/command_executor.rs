// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/executor/command_executor.py` (`CommandExecutor`).
//!
//! Port notes:
//! * `self.output_analysis(output, rules)` calls `analyzer.analyze(output, self.context)`
//!   with two arguments; `OutputAnalysis.analyze` requires `validator_type`, so Python
//!   raises `TypeError: OutputAnalysis.analyze() missing 1 required positional argument:
//!   'validator_type'` there (after constructing the analyzer). Reproduced as such; the
//!   callers' `except Exception` handlers turn it into a failed step.
//! * `self.scenario_step.add_warning(...)` (`output_validation`'s first branch) raises
//!   `AttributeError: 'TestStep' object has no attribute 'add_warning'`
//!   ([`TestStep::attribute_error`]); both callers guard that branch away.
//! * `connection.execute_command(command, ..., timeout=step.get("duration"))` and
//!   `wait_for_task_with_details(..., timeout=step.get("duration", 30))` receive the
//!   recipe values unconverted, as in Python: a non-`str` `step_command` or a
//!   non-numeric `duration` fails (or not) where the connection class fails
//!   (`LocalConnection`: `command.strip()` raises `AttributeError` into `execute()`'s
//!   generic handler; a bad `duration` becomes a FAILED `TaskResult` with return code -1
//!   after the process was spawned; a completed background task never looks at it).
//! * `except AssertionError` handlers are kept although nothing in the bodies raises
//!   `AssertionError`.

use std::sync::Arc;

use cpact_connections::logic::base_connection::{ExecKwargs, ExecResult, TaskDetails};
use cpact_connections::logic::constants::{ExecutionMode, TaskStatus};
use cpact_connections::logic::docker_executor::validate_container_name;
use cpact_pylibs::ocptv::{LogSeverity, TestStep};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_index::py_str_slice;
use cpact_pyshim::py_io::{self, Encoding};
use cpact_pyshim::py_ops::py_round;
use cpact_pyshim::py_os;
use cpact_pyshim::py_os_path;
use cpact_pyshim::py_re::{self, Flags};
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_results::result_builder::{ResultCollector, lock as rc_lock};
use cpact_utils::logger_utils::TestLogger;
use cpact_utils::path_guard::{SAFE_FILENAME_DEFAULT, SAFE_FILENAME_MAX_LENGTH, resolve_allowed_path, safe_filename};
use cpact_utils::validator::Validator;

use super::base_executor::{BaseExecutor, Executor, StepOutcome};
use super::common::{add_log, format_traceback, get_connection, print_exc, print_exception};
use crate::analysis::analysis_factory::AnalysisFactory;
use crate::core::context::Context;
use crate::core::thread_pool::ThreadPoolExecutor;
use crate::pyobj::{Obj, PyResultExt as _, ScenarioStep, fstr, get, get_or, getitem, obj_dict, s, time};

/// What `validate_continued_step` returns (`{"status": ..., "message": ...}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinueResult {
    /// `"pass"` or `"fail"`.
    pub status: &'static str,
    /// `message`.
    pub message: String,
}

impl ContinueResult {
    fn fail(message: impl Into<String>) -> Self {
        Self { status: "fail", message: message.into() }
    }
}

/// `class CommandExecutor(BaseExecutor)`. Python reference: cpact/executor/command_executor.py:56
#[derive(Debug, Clone)]
pub struct CommandExecutor {
    pub base: BaseExecutor,
}

/// The `TypeError` of `analyzer.analyze(output, self.context)` (see the module notes).
fn missing_validator_type(class_name: &str) -> PyException {
    PyException::builtin(
        "TypeError",
        format!("{class_name}.analyze() missing 1 required positional argument: 'validator_type'"),
    )
}

/// `"" if s is None else s` for the optional text fields of a `TaskResult`.
fn text_or_empty(v: Option<&str>) -> &str {
    v.unwrap_or("")
}

impl CommandExecutor {
    /// `CommandExecutor(scenario_step, context, executor=None, validate_continue=False)`.
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(
        scenario_step: &ScenarioStep,
        context: &Arc<Context>,
        executor: Option<&Arc<ThreadPoolExecutor>>,
        validate_continue: bool,
    ) -> Result<Self, PyException> {
        Ok(Self { base: BaseExecutor::new("CommandExecutor", scenario_step, context, executor, validate_continue)? })
    }

    fn step(&self) -> &PyValue {
        &self.base.step
    }

    fn scenario_step(&self) -> &ScenarioStep {
        &self.base.scenario_step
    }

    fn log_both(&self, severity: LogSeverity, message: &str) -> Result<(), PyException> {
        match severity {
            LogSeverity::Error => self.base.logger.error(message),
            // CATCH-ALL: every other call site logs at INFO.
            _ => self.base.logger.info(message),
        }
        add_log(self.scenario_step(), severity, message)
    }

    /// The `try` body of `execute()`; `output` tracks the local variable the
    /// `except AssertionError` handler returns.
    fn execute_body(&self, output: &mut Option<PyValue>) -> Result<StepOutcome, PyException> {
        let logger = &self.base.logger;
        let mut command = get(self.step(), "step_command")?;
        if !command.is_truthy() {
            // Python reference: cpact/executor/command_executor.py:66
            self.log_both(LogSeverity::Error, "No command provided in step data.")?;
            return Ok(StepOutcome::empty(false, "No command provided in step data."));
        }

        if self.base.validate_continue {
            let msg = format!(
                "Validating continued step {} with command: {}",
                fstr(&get(self.step(), "step_id")?),
                fstr(&command)
            );
            self.log_both(LogSeverity::Info, &msg)?;
            let result = self.validate_continued_step(self.step(), &self.base.context)?;
            *output = Some(s(result.status));
            if result.status == "fail" {
                return Ok(StepOutcome::empty(false, result.message));
            }
            return Ok(StepOutcome::empty(true, "Continued step validated successfully."));
        }

        let continue_flag = get_or(self.step(), "continue", PyValue::Bool(false))?;
        if continue_flag.is_truthy() {
            let out = self.run_continue_step(self.step(), &self.base.context, self.base.thread_executor.as_ref())?;
            *output = Some(out.clone());
            // Python reference: cpact/executor/command_executor.py:89
            self.log_both(LogSeverity::Info, &format!("Continue step initiated: {}", fstr(&out)))?;
            return Ok(StepOutcome::new(
                out,
                true,
                "Command execution started in background and will continue until completed.",
            ));
        }

        if self.check_docker_step(self.step())? {
            let container_name = validate_container_name(&get(self.step(), "container_name")?)?;
            command = s(&format!("docker exec {container_name} {}", fstr(&command)));
            self.log_both(LogSeverity::Info, &format!("Executing Docker command: {}", fstr(&command)))?;
            // return self.execute_docker_step(step=self.step, context=self.context)
        }

        let connection_name = get(self.step(), "connection")?;
        let connection_type = get(self.step(), "connection_type")?;
        if !connection_name.is_truthy() || !connection_type.is_truthy() {
            // Python reference: cpact/executor/command_executor.py:112
            self.log_both(LogSeverity::Error, "Connection name or type not provided in step data.")?;
            return Ok(StepOutcome::empty(false, "Connection name or type not provided in step data."));
        }
        let cwd = py_os_path::getcwd()?;
        self.log_both(LogSeverity::Info, &format!("Current working directory before execution: {cwd}"))?;
        self.log_both(
            LogSeverity::Info,
            &format!(
                "Executing command: {} on connection: {} with type: {}",
                fstr(&command),
                fstr(&connection_name),
                fstr(&connection_type)
            ),
        )?;
        let connection = get_connection(&connection_name, &connection_type)?;
        if !connection.is_connected() {
            connection.connect()?;
            if !connection.is_connected() {
                let msg = format!(
                    "Failed to connect to {} of type {}.",
                    fstr(&connection_name),
                    fstr(&connection_type)
                );
                self.log_both(LogSeverity::Error, &msg)?;
                return Ok(StepOutcome::empty(false, msg));
            }
        }
        let cwd = py_os_path::getcwd()?;
        self.log_both(LogSeverity::Info, &format!("Current working directory before execution: {cwd}"))?;
        self.log_both(
            LogSeverity::Info,
            &format!(
                "Started executing command: {} on connection: {} with type: {}",
                fstr(&command),
                fstr(&connection_name),
                fstr(&connection_type)
            ),
        )?;
        let step_timeout = get(self.step(), "duration")?;
        if matches!(step_timeout, PyValue::None) {
            // Python reference: cpact/executor/command_executor.py:156
            logger.warning(format!(
                "Step {} has no 'duration'; the command will run without a timeout and can hang indefinitely.",
                fstr(&get(self.step(), "step_id")?)
            ));
        }

        let kwargs = ExecKwargs {
            mode: Some(ExecutionMode::Synchronous),
            timeout: Some(step_timeout.clone()),
            use_sudo: Some(get_or(self.step(), "use_sudo", PyValue::Bool(false))?),
            ..ExecKwargs::default()
        };
        let result = connection.execute_command(&command, &kwargs)?;
        let task = match &result {
            ExecResult::Task(t) => t,
            ExecResult::None => return Err(PyException::builtin("AttributeError", "'NoneType' object has no attribute 'stdout'")),
            ExecResult::Dict(_) => return Err(PyException::builtin("AttributeError", "'dict' object has no attribute 'stdout'")),
        };
        let stdout = text_or_empty(task.stdout.as_deref()).to_owned();
        let stderr = text_or_empty(task.stderr.as_deref()).to_owned();
        let exit_code = task.return_code;
        let task_status = task.status;
        *output = Some(s(&stdout));

        let exit_text = exit_code.map_or_else(|| "None".to_owned(), |c| c.to_string());
        logger.info(format!("Command exit code: {exit_text}"));
        if !stdout.is_empty() {
            logger.info(format!("Command stdout:\n{stdout}"));
        }
        if !stderr.is_empty() {
            logger.error(format!("Command stderr:\n{stderr}"));
        }

        if task_status == TaskStatus::Timeout {
            // Python reference: cpact/executor/command_executor.py:178
            let msg = format!(
                "Command exceeded the step 'duration' of {}s and was terminated: {}",
                fstr(&step_timeout),
                fstr(&command)
            );
            logger.error(&msg);
            add_log(self.scenario_step(), LogSeverity::Error, format!("{msg}\nStderr:\n{stderr}"))?;
            return Ok(StepOutcome::new(s(&stdout), false, msg));
        }

        if exit_code.is_some_and(|c| c != 0) {
            add_log(
                self.scenario_step(),
                LogSeverity::Error,
                format!("Command failed with exit code {exit_text}. Stderr:\n{stderr}"),
            )?;
            return Ok(StepOutcome::new(s(&stdout), false, format!("Command failed with exit code {exit_text}")));
        }
        let log_dir = TestLogger::instance()?.get_log_dir();
        let output_dir = py_os_path::join(&log_dir, &["command_outputs"]);
        py_os::makedirs(&output_dir, true)?;
        let default_id = s(&format!("step_{}", fmt_int_time(time())));
        let step_id = safe_filename(
            &get_or(self.step(), "step_id", default_id)?,
            SAFE_FILENAME_DEFAULT,
            SAFE_FILENAME_MAX_LENGTH,
        );
        let step_name = re_sub_nonword(&get_or(self.step(), "step_name", s("unnamed_step"))?)?;
        let test_id = safe_filename(&self.base.context.get_py("test_id"), SAFE_FILENAME_DEFAULT, SAFE_FILENAME_MAX_LENGTH);
        let output_file_name = format!("{test_id}_{step_id}_{step_name}.txt");
        let output_path = py_os_path::join(&output_dir, &[&output_file_name]);
        // with open(output_path, "w", encoding="utf-8", errors="replace") as f: f.write(output)
        py_io::write_text(&output_path, &stdout, Some(Encoding::Utf8), false).py()?;
        logger.info(format!("Command output written to: {output_path}"));
        logger.info(format!("Command executed successfully: {}", fstr(&command)));
        logger.info(format!("Command output: {stdout}"));
        add_log(self.scenario_step(), LogSeverity::Info, format!("Command executed successfully: {}", fstr(&command)))?;
        let output_analysis = get(self.step(), "output_analysis")?;
        if output_analysis.is_truthy() {
            self.log_both(
                LogSeverity::Info,
                &format!("Output analysis enabled with rules: {}", fstr(&output_analysis)),
            )?;
            self.output_analysis(&s(&stdout), &output_analysis)?;
        }

        let expected_output = get(self.step(), "expected_output")?;
        let expected_output_path = get(self.step(), "expected_output_path")?;
        let mut out_value = s(&stdout);
        if expected_output.is_truthy() || expected_output_path.is_truthy() {
            let validated = self.output_validation(&out_value, &expected_output, &expected_output_path)?;
            out_value = validated.output.clone();
            *output = Some(out_value.clone());
            if !validated.status {
                return Ok(StepOutcome::new(out_value, false, validated.message));
            }
            self.log_both(
                LogSeverity::Info,
                &format!("Output validation status: {}, message: {}", py_bool(validated.status), validated.message),
            )?;
        }
        Ok(StepOutcome::new(out_value, true, "Command executed successfully and output validated."))
    }

    /// `output_analysis(output, output_analysis)`. Python reference: cpact/executor/command_executor.py:265
    ///
    /// # Errors
    /// Always the `TypeError` of the two-argument `analyze` call (see the module notes),
    /// or what constructing the analyzer raises first.
    pub fn output_analysis(&self, _output: &PyValue, output_analysis: &PyValue) -> Result<(), PyException> {
        let analyzer_cls = AnalysisFactory::get_analyzer("output_analysis")?;
        let _analyzer = analyzer_cls.instantiate(output_analysis.clone(), get(self.step(), "step_id")?)?;
        // out_result = analyzer.analyze(output, self.context)
        Err(missing_validator_type(analyzer_cls.name()))
    }

    /// The `try` body of `output_validation`.
    fn output_validation_body(
        &self,
        output: &PyValue,
        expected_output: &PyValue,
        expected_output_path: &PyValue,
    ) -> Result<StepOutcome, PyException> {
        let logger = &self.base.logger;
        let mut expected = expected_output.clone();
        if !expected_output.is_truthy() && !expected_output_path.is_truthy() {
            let msg = "No expected output or expected output path provided. Skipping validation.";
            logger.warning(msg);
            // self.scenario_step.add_warning(msg)
            return Err(PyException::builtin("AttributeError", TestStep::attribute_error("add_warning")));
        }
        if expected_output_path.is_truthy() && expected_output.is_truthy() {
            self.log_both(
                LogSeverity::Info,
                "Both expected_output and expected_output_path are provided. Using expected_output_path for validation.",
            )?;
        }
        if expected_output_path.is_truthy() {
            let scenario_path = self.base.context.get_py("scenario_path");
            let resolved = resolve_allowed_path(
                expected_output_path,
                "expected_output_path",
                scenario_path.as_str().filter(|p| !p.is_empty()),
                None,
            )
            .py()?;
            // with open(expected_output_path, "r") as file: expected_output = file.read()
            expected = s(&py_io::read_text(&resolved, None).py()?);
        }
        let (status, message) = Validator::search_recursive(&expected, output, true, false, 0.8).py()?;
        Ok(StepOutcome::new(output.clone(), status, message))
    }

    /// `output_validation(output, expected_output, expected_output_path=None)`.
    /// Python reference: cpact/executor/command_executor.py:282
    ///
    /// # Errors
    /// What printing an exception inside the handlers raises.
    pub fn output_validation(
        &self,
        output: &PyValue,
        expected_output: &PyValue,
        expected_output_path: &PyValue,
    ) -> Result<StepOutcome, PyException> {
        match self.output_validation_body(output, expected_output, expected_output_path) {
            Ok(v) => Ok(v),
            Err(e) => {
                print_exception(&e)?;
                let logger = &self.base.logger;
                logger.error(format!("Formatted traceback:\n{}", format_traceback(&e)));
                if e.is("AssertionError") {
                    logger.error(format!("Output validation failed: {e}"));
                    add_log(self.scenario_step(), LogSeverity::Error, format!("Output validation failed: {e}"))
                        .map_err(|x| x.with_context(e.clone()))?;
                    return Ok(StepOutcome::new(output.clone(), false, e.message.clone()));
                }
                logger.error(format!("Command execution failed: {e}"));
                add_log(self.scenario_step(), LogSeverity::Error, format!("Command execution failed: {e}"))
                    .map_err(|x| x.with_context(e.clone()))?;
                Ok(StepOutcome::empty(false, e.message.clone()))
            }
        }
    }

    /// `run_continue_step(step, context, executor)`: start the command as a connection
    /// background task and register it as a continued step; returns the
    /// `{"status": "continued", ...}` dict, or the `("", False, msg)` tuple when the
    /// connection cannot connect. Python reference: cpact/executor/command_executor.py:341
    ///
    /// # Errors
    /// `KeyError` for a missing `step_command`/`step_id`; connection exceptions.
    pub fn run_continue_step(
        &self,
        step: &PyValue,
        context: &Context,
        _executor: Option<&Arc<ThreadPoolExecutor>>,
    ) -> Result<PyValue, PyException> {
        let connection_name = get(step, "connection")?;
        let connection_type = get(step, "connection_type")?;
        let mut command = getitem(step, "step_command")?;
        let step_id = getitem(step, "step_id")?;
        if self.check_docker_step(self.step())? {
            let container_name = validate_container_name(&get(step, "container_name")?)?;
            command = s(&format!("docker exec {container_name} {}", fstr(&command)));
            self.log_both(LogSeverity::Info, &format!("Executing Docker command: {}", fstr(&command)))?;
        }
        let connection = get_connection(&connection_name, &connection_type)?;
        let conn_text = connection.py_repr();
        let type_text = fstr(&connection_type);
        if !connection.is_connected() {
            self.log_both(LogSeverity::Info, &format!("Connecting to {conn_text} of type {type_text}."))?;
            if !connection.connect()?.unwrap_or(false) {
                let msg = format!("Failed to connect to {conn_text} of type {type_text}.");
                self.log_both(LogSeverity::Error, &msg)?;
                return Ok(PyValue::Tuple(vec![s(""), PyValue::Bool(false), s(&msg)]));
            }
        }
        self.log_both(
            LogSeverity::Info,
            &format!(
                "Started executing continue command: {} on connection: {conn_text} with type: {type_text}",
                fstr(&command)
            ),
        )?;
        let kwargs = ExecKwargs {
            mode: Some(ExecutionMode::Background),
            use_sudo: Some(get_or(self.step(), "use_sudo", PyValue::Bool(false))?),
            ..ExecKwargs::default()
        };
        let task_result = connection.execute_command(&command, &kwargs)?;
        let task = match &task_result {
            ExecResult::Task(t) => t,
            ExecResult::None => {
                return Err(PyException::builtin("AttributeError", "'NoneType' object has no attribute 'task_id'"));
            }
            ExecResult::Dict(_) => {
                return Err(PyException::builtin("AttributeError", "'dict' object has no attribute 'task_id'"));
            }
        };
        let info = obj_dict(vec![
            ("step", Obj::Step(self.scenario_step().clone())),
            ("type", Obj::Py(s("subprocess"))),
            ("connection", Obj::Connection(Arc::clone(&connection))),
            ("task_id", Obj::Py(s(&task.task_id))),
            ("stdout", Obj::Py(task.stdout.as_deref().map_or(PyValue::None, s))),
            ("validated", Obj::Py(PyValue::Bool(false))),
        ]);
        context.add_continued_step(&self.base.context.get_py("test_id"), &step_id, info)?;
        let mut d = PyDict::new();
        d.insert(PyKey::str("status"), s("continued"));
        d.insert(PyKey::str("message"), s(&format!("{} running in background", fstr(&step_id))));
        Ok(PyValue::Dict(d))
    }

    /// The `try` body of `validate_continued_step` (after the lookup).
    fn validate_continued_body(
        &self,
        context: &Context,
        scenario_id: &PyValue,
        step_id: &PyValue,
        step_info: &crate::pyobj::ObjDict,
    ) -> Result<ContinueResult, PyException> {
        let logger = &self.base.logger;
        let scenario_key = crate::pyobj::key_of(scenario_id)?;
        let step_key = crate::pyobj::key_of(step_id)?;
        // scenario_step = context.continued_steps[scenario_id][step_id]["step"]
        let scenario_step = step_info
            .get(&PyKey::str("step"))
            .cloned()
            .ok_or_else(|| PyException::builtin("KeyError", "'step'"))?;
        let step = match &scenario_step {
            Obj::Step(st) => st.step_details.clone(),
            other if other.is_truthy() => {
                return Err(PyException::builtin(
                    "AttributeError",
                    format!("'{}' object has no attribute 'step_details'", other.type_name()),
                ));
            }
            // CATCH-ALL: a falsy value: `step_info.get("step")` is that same value.
            other => other.as_py().cloned().unwrap_or(PyValue::None),
        };
        // mark as validated
        {
            let mut st = context.lock();
            if let Some(info) = st.continued_steps.get_mut(&scenario_key).and_then(|m| m.get_mut(&step_key)) {
                info.insert(PyKey::str("validated"), Obj::Py(PyValue::Bool(true)));
            }
        }
        let connection = step_info.get(&PyKey::str("connection")).cloned().unwrap_or(Obj::none());
        let task_id = step_info.get(&PyKey::str("task_id")).cloned().unwrap_or(Obj::none());
        // connection.wait_for_task_with_details(task_id=..., wait=True, timeout=step.get("duration", 30))
        let Obj::Connection(connection) = connection else {
            return Err(PyException::builtin(
                "AttributeError",
                format!("'{}' object has no attribute 'wait_for_task_with_details'", connection.type_name()),
            ));
        };
        let duration = get_or(&step, "duration", PyValue::Int(30))?;
        let task_id_text = task_id.py_str();
        let details = connection.wait_for_task_with_details(&task_id_text, &duration, true)?;
        let TaskDetails::Tuple { stdout, stderr: err, return_code: exit_code, status } = details else {
            // `wait=True` always returns the 4-tuple.
            return Err(PyException::builtin("ValueError", "not enough values to unpack (expected 4, got 0)"));
        };
        let output = stdout.as_deref().map_or(PyValue::None, s);
        self.log_both(LogSeverity::Info, &format!("Output for continued step {}: {}", fstr(step_id), fstr(&output)))?;
        let output_analysis = get(&step, "output_analysis")?;
        if output_analysis.is_truthy() {
            self.log_both(
                LogSeverity::Info,
                &format!("Output analysis enabled with rules: {}", fstr(&output_analysis)),
            )?;
            self.output_analysis(&output, &output_analysis)?;
        }

        // Judge the background command like a synchronous one: it must have
        // completed (not timed out / terminated / errored) with exit code 0.
        let task_status = cpact_pyshim::py_str::lower(&status);
        let exit_text = exit_code.map_or_else(|| "None".to_owned(), |c| c.to_string());
        if task_status != "completed" || exit_code.is_some_and(|c| c != 0) {
            let shown = if task_status.is_empty() { "unknown" } else { task_status.as_str() };
            // Python reference: cpact/executor/command_executor.py:450
            let mut message = format!(
                "Continued step {} did not complete successfully (status={shown}, exit code={exit_text})",
                fstr(step_id)
            );
            if let Some(err) = err.as_deref().filter(|e| !e.is_empty()) {
                message.push_str(&format!(". Stderr:\n{}", py_str_slice(err, Some(-2000), None)));
            }
            logger.error(&message);
            add_log(self.scenario_step(), LogSeverity::Error, message.clone())?;
            self.update_step_result(&step, "fail", &message)?;
            return Ok(ContinueResult::fail(message));
        }

        let expected_output = get(&step, "expected_output")?;
        let expected_output_path = get(&step, "expected_output_path")?;
        self.log_both(
            LogSeverity::Info,
            &format!(
                "Expected output: {}, Expected output path: {}",
                fstr(&expected_output),
                fstr(&expected_output_path)
            ),
        )?;
        if expected_output.is_truthy() || expected_output_path.is_truthy() {
            logger.info(format!("Validating output against expected output: {}", fstr(&expected_output)));
            let validated = self.output_validation(&output, &expected_output, &expected_output_path)?;
            logger.info(format!(
                "Output validation status: {}, message: {}",
                py_bool(validated.status),
                validated.message
            ));
            add_log(
                self.scenario_step(),
                LogSeverity::Info,
                format!("Output validation status: {}, message: {}", py_bool(validated.status), validated.message),
            )?;
            self.update_step_result(&step, if validated.status { "success" } else { "fail" }, &validated.message)?;
            if !validated.status {
                return Ok(ContinueResult::fail(format!("Validated continued step: {}", fstr(step_id))));
            }
        }
        Ok(ContinueResult { status: "pass", message: format!("Validated continued step: {}", fstr(step_id)) })
    }

    /// `ResultCollector().get_instance().update_step_result(step_id=..., step_name=...,
    /// step_type=..., status=..., duration=round(time.time() - start_time, 3), message=...)`.
    fn update_step_result(&self, step: &PyValue, status: &str, message: &str) -> Result<(), PyException> {
        ResultCollector::new()?;
        let rc = ResultCollector::get_instance()?;
        let step_id = get(step, "step_id")?;
        let step_name = get(step, "step_name")?;
        let step_type = get(step, "step_type")?;
        let start = self.base.context.get_py("start_time");
        let elapsed = float_sub(time(), &start)?;
        let duration = py_round(&PyValue::Float(elapsed), 3)?;
        let mut kwargs = PyDict::new();
        kwargs.insert(PyKey::str("step_name"), step_name);
        kwargs.insert(PyKey::str("step_type"), step_type);
        kwargs.insert(PyKey::str("status"), s(status));
        kwargs.insert(PyKey::str("duration"), duration);
        kwargs.insert(PyKey::str("message"), s(message));
        rc_lock(&rc).update_step_result(&step_id, &kwargs)
    }

    /// `validate_continued_step(step, context)`. Python reference: cpact/executor/command_executor.py:398
    ///
    /// # Errors
    /// `KeyError` when the current scenario has no continued steps (outside the `try`);
    /// what printing an exception inside the handler raises.
    pub fn validate_continued_step(&self, step: &PyValue, context: &Context) -> Result<ContinueResult, PyException> {
        let step_id = get(step, "step_id")?;
        let invalid = || Ok(ContinueResult::fail(format!("Invalid step_id: {}", fstr(&step_id))));
        // if not step_id or step_id not in context.continued_steps[context.get("scenario_id")]
        if !step_id.is_truthy() {
            return invalid();
        }
        let scenario_id = context.get_py("scenario_id");
        let scenario_key = crate::pyobj::key_of(&scenario_id)?;
        let lookup = {
            let st = context.lock();
            match st.continued_steps.get(&scenario_key) {
                None => Err(PyException::builtin("KeyError", py_fmt::repr(&scenario_id))),
                Some(steps) => crate::pyobj::key_of(&step_id).map(|key| steps.get(&key).cloned()),
            }
        };
        let Some(step_info) = lookup? else {
            return invalid();
        };
        self.base.logger.info(format!("Validating continued step: {}", fstr(&step_id)));
        add_log(self.scenario_step(), LogSeverity::Info, format!("Validating continued step: {}", fstr(&step_id)))?;
        match self.validate_continued_body(context, &scenario_id, &step_id, &step_info) {
            Ok(r) => Ok(r),
            Err(e) => {
                print_exception(&e)?;
                self.base.logger.error(format!("Error validating continued step {}: {e}", fstr(&step_id)));
                add_log(
                    self.scenario_step(),
                    LogSeverity::Error,
                    format!("Error validating continued step {}: {e}", fstr(&step_id)),
                )
                .map_err(|x| x.with_context(e.clone()))?;
                print_exc(&e)?;
                Ok(ContinueResult::fail(e.message.clone()))
            }
        }
    }

    /// `check_docker_step(step)`: `step.get("container_name")` is truthy.
    /// Python reference: cpact/executor/command_executor.py:528
    ///
    /// # Errors
    /// `AttributeError` for a non-dict step.
    pub fn check_docker_step(&self, step: &PyValue) -> Result<bool, PyException> {
        Ok(get(step, "container_name")?.is_truthy())
    }

    /// `execute_docker_step(step, context=None)` (no CPACT caller: the call in `execute`
    /// is commented out). Python reference: cpact/executor/command_executor.py:540
    ///
    /// # Errors
    /// `AttributeError` when no `docker_steps` were loaded; Docker exceptions.
    pub fn execute_docker_step(&self, step: &PyValue, context: Option<&Context>) -> Result<StepOutcome, PyException> {
        let docker_container = get(step, "container_name")?;
        let ctx = context.unwrap_or(&self.base.context);
        let executor = match ctx.get("docker_steps") {
            Obj::Dict(d) => match d.get(&crate::pyobj::key_of(&docker_container)?) {
                Some(Obj::Docker(ex)) => Some(Arc::clone(ex)),
                // CATCH-ALL: only DockerExecutors are stored there.
                _ => None,
            },
            other => {
                return Err(PyException::builtin(
                    "AttributeError",
                    format!("'{}' object has no attribute 'get'", other.type_name()),
                ));
            }
        };
        let Some(executor) = executor else {
            let msg = format!("Docker container {} not found in context.", fstr(&docker_container));
            self.log_both(LogSeverity::Error, &msg)?;
            return Ok(StepOutcome::empty(false, msg));
        };
        // `duration=step.get("duration", 30)`: an explicit `None` stays `None`.
        let duration = get_or(step, "duration", PyValue::Int(30))?;
        let (output, status, message) = executor.execute_command(
            &fstr(&get(step, "step_command")?),
            &s("/bin/bash"),
            &docker_container,
            &s("local"),
            &get(step, "connection")?,
            &get(step, "connection_type")?,
            &duration,
            &get_or(step, "use_sudo", PyValue::Bool(false))?,
        )?;
        Ok(StepOutcome::new(s(&output), status, message))
    }
}

impl Executor for CommandExecutor {
    /// `execute()`. Python reference: cpact/executor/command_executor.py:57
    fn execute(&self) -> Result<StepOutcome, PyException> {
        let mut output: Option<PyValue> = None;
        match self.execute_body(&mut output) {
            Ok(v) => Ok(v),
            Err(e) => {
                let logger = &self.base.logger;
                print_exception(&e)?;
                logger.error(format!("Formatted traceback:\n{}", format_traceback(&e)));
                if e.is("AssertionError") {
                    logger.error(format!("Output validation failed: {e}"));
                    logger.error(format!("Output validation failed: {e}"));
                    let Some(out) = output else {
                        return Err(PyException::builtin(
                            "UnboundLocalError",
                            "cannot access local variable 'output' where it is not associated with a value",
                        )
                        .with_context(e));
                    };
                    return Ok(StepOutcome::new(out, false, e.message.clone()));
                }
                if e.is("KeyError") {
                    logger.error(format!("Key error during command execution: {e}"));
                    add_log(
                        self.scenario_step(),
                        LogSeverity::Error,
                        format!("Key error during command execution: {}", e.message),
                    )
                    .map_err(|x| x.with_context(e.clone()))?;
                    return Ok(StepOutcome::empty(false, format!("Key error during command execution: {}", e.message)));
                }
                logger.error(format!("Command execution failed: {}", e.message));
                Ok(StepOutcome::empty(false, e.message.clone()))
            }
        }
    }
}

/// `str(bool)`.
fn py_bool(b: bool) -> &'static str {
    if b { "True" } else { "False" }
}

/// `int(time.time())` as text.
fn fmt_int_time(t: f64) -> String {
    format!("{:.0}", t.trunc())
}

/// `time.time() - start` for the context's `start_time` (a float in every CPACT run).
pub(crate) fn float_sub(now: f64, start: &PyValue) -> Result<f64, PyException> {
    match start {
        PyValue::Float(f) => Ok(now - f),
        PyValue::Int(i) => Ok(now - cpact_pyshim::py_builtins::int_to_float(*i)),
        PyValue::Bool(b) => Ok(now - f64::from(u8::from(*b))),
        // CATCH-ALL: `float - <other>`.
        other => Err(PyException::builtin(
            "TypeError",
            format!("unsupported operand type(s) for -: 'float' and '{}'", other.tp_name()),
        )),
    }
}

/// `re.sub(r"\W+", "_", text)`.
fn re_sub_nonword(text: &PyValue) -> Result<String, PyException> {
    let PyValue::Str(t) = text else {
        return Err(PyException::builtin(
            "TypeError",
            format!("expected string or bytes-like object, got '{}'", text.tp_name()),
        ));
    };
    py_re::sub(r"\W+", "_", t, 0, Flags::NONE).map_err(|e| py_re::re_exception(&e))
}

