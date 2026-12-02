// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/ssh_tasks.py` (`_PID_MARKER`,
//! `_extract_pid_marker`, `SSHBackgroundTaskMixin`).
//!
//! The mixin's methods are `impl SshConnection` blocks (they use the attributes
//! `SSHConnection.__init__` sets up). Workers are real `std::thread`s holding an
//! `Arc<SshConnection>` (Python's bound-method thread targets), named as Python's
//! `threading.Thread(target=...)` default (`Thread-N (_background_worker)`).
//!
//! Port notes:
//! * Lock scopes follow Python's `with self.lock:` blocks exactly (P10/P24), including the
//!   blocking `recv_exit_status()` the worker calls while holding the lock.
//! * `task_id` is the id string (`hasattr(task_id, "task_id")` covers a `TaskResult`
//!   argument, which CPACT never passes; see `base_connection`).
//! * Python `del dict[k]` keeps the order of the other keys → `IndexMap::shift_remove`.
//! * `except` blocks around calls that cannot fail at the boundary (`ChannelFile.close`,
//!   `Channel.recv_exit_status`, building a `TaskResult`) are unreachable; they are noted
//!   where they sit.

use std::sync::Arc;

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_re;
use cpact_pyshim::py_str;
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use indexmap::IndexMap;

use crate::process::PyNum;
use crate::ssh::ExecStreams;

use super::base_connection::TaskDetails;
use super::connection_config::{parse_optional_bool, py_lower};
use super::constants::{BackgroundTask, ExecutionMode, TaskProcess, TaskResult, TaskStatus, as_f64, num_value};
use super::privilege::{PrivilegedShell, decode_utf8_ignore};
use cpact_pyshim::py_ops::int_c_long;
use super::ssh_connection::{SshConnError, SshConnection, formatted_traceback};
use super::sys_api::{lock, thread_name};

/// `_PID_MARKER`: first stdout line of a tracked SSH command (the remote shell's PID).
/// Python reference: cpact/system_connections/ssh_tasks.py:43
pub const PID_MARKER: &str = "__CPACT_REMOTE_PID__=";

/// `str.isdigit()` for the marker value. Decimal digits only: a non-decimal Unicode digit
/// (superscripts, ...) is `isdigit()` in Python, where the following `int()` then raises
/// (UNVERIFIED edge, not reproduced).
fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(py_str::is_decimal)
}

/// `_extract_pid_marker(data)` → `(remaining_data, pid, done)`; `done` is `False` while the
/// marker line may still be incomplete. Python reference: cpact/system_connections/ssh_tasks.py:46
#[must_use]
pub fn extract_pid_marker(data: &str) -> (String, Option<i64>, bool) {
    if !data.starts_with(PID_MARKER) {
        if PID_MARKER.starts_with(data) {
            return (data.to_owned(), None, false);
        }
        return (data.to_owned(), None, true);
    }
    let Some((line, rest)) = data.split_once('\n') else {
        return (data.to_owned(), None, false);
    };
    let value = py_str::strip(line.get(PID_MARKER.len()..).unwrap_or_default());
    // A PID beyond i64 (a Python big int) is not tracked (UNVERIFIED edge).
    let pid = if is_digits(value) { int_c_long(&PyValue::Str(value.to_owned())).ok() } else { None };
    (rest.to_owned(), pid, true)
}

fn cant_start() -> PyException {
    PyException::builtin("RuntimeError", "can't start new thread")
}

fn k(s: &str) -> PyKey {
    PyKey::str(s)
}

fn s(v: &str) -> PyValue {
    PyValue::Str(v.to_owned())
}

fn opt_s(v: Option<&String>) -> PyValue {
    v.map_or(PyValue::None, |x| PyValue::Str(x.clone()))
}

/// `details.get(key, default)` for a `str` field.
fn get_opt_str(d: &PyDict, key: &str, default: &str) -> Option<String> {
    match d.get(&k(key)) {
        None => Some(default.to_owned()),
        Some(PyValue::Str(x)) => Some(x.clone()),
        // CATCH-ALL: the dicts built here only hold str or None in these keys.
        Some(_) => None,
    }
}

/// `details.get("return_code", -1)`.
fn get_opt_int(d: &PyDict, key: &str) -> Option<i64> {
    match d.get(&k(key)) {
        None => Some(-1),
        Some(PyValue::Int(i)) => Some(*i),
        // CATCH-ALL: None (a running task).
        Some(_) => None,
    }
}

/// `details.get("status", "unknown")`.
fn get_status(d: &PyDict) -> String {
    match d.get(&k("status")) {
        Some(PyValue::Str(x)) => x.clone(),
        None => "unknown".to_owned(),
        // CATCH-ALL: status values are always str.
        Some(other) => py_fmt::str(other),
    }
}

fn details_tuple(d: &PyDict) -> TaskDetails {
    TaskDetails::Tuple {
        stdout: get_opt_str(d, "stdout", ""),
        stderr: get_opt_str(d, "stderr", ""),
        return_code: get_opt_int(d, "return_code"),
        status: get_status(d),
    }
}

fn result_tuple(r: &TaskResult) -> TaskDetails {
    TaskDetails::Tuple {
        stdout: r.stdout.clone(),
        stderr: r.stderr.clone(),
        return_code: r.return_code,
        status: r.status.value().to_owned(),
    }
}

impl SshConnection {
    fn now(&self) -> f64 {
        self.b.sys.time()
    }

    /// Start `f` on a new daemon thread named `name` (Python's `thread.start()`).
    fn spawn_worker(
        &self,
        bt: &BackgroundTask,
        name: String,
        f: impl FnOnce(Arc<SshConnection>) + Send + 'static,
    ) -> Result<(), PyException> {
        let me = self.me.upgrade().ok_or_else(cant_start)?;
        let handle = std::thread::Builder::new().name(name).spawn(move || f(me)).map_err(|_| cant_start())?;
        *lock(&bt.thread) = Some(handle);
        Ok(())
    }

    /// The end of every worker: queue the result, signal, move the task to
    /// `completed_tasks` (one `with self.lock:` block).
    fn complete_task(&self, task_id: &str, result: &TaskResult) {
        let mut t = lock(&self.tasks);
        if let Some(bt) = t.background_tasks.get(task_id).cloned() {
            bt.result_queue.put(result.clone());
            bt.completed.set();
            t.background_tasks.shift_remove(task_id);
            t.completed_tasks.insert(task_id.to_owned(), result.clone());
        }
    }

    /// `task_id in self.background_tasks and self.background_tasks[task_id].terminated`
    /// (inside `with self.lock:`).
    fn task_terminated(&self, task_id: &str) -> bool {
        lock(&self.tasks).background_tasks.get(task_id).is_some_and(|bt| bt.is_terminated())
    }

    // ------------------------------------------------------------------ privileged background

    /// `_start_privileged_background(command, priv_mode, exec_mode, wait, timeout)`: a
    /// tracked background task in its own escalated PTY shell.
    /// Python reference: cpact/system_connections/ssh_tasks.py:65
    ///
    /// # Errors
    /// `RuntimeError` when the worker thread cannot start.
    pub fn start_privileged_background(
        &self,
        command: &str,
        priv_mode: &str,
        exec_mode: ExecutionMode,
        wait: bool,
        timeout: &PyValue,
    ) -> Result<Option<TaskResult>, PyException> {
        let task_id = self.b.sys.uuid4();
        let name = thread_name("_privileged_background_worker");
        let background_task = BackgroundTask::new(
            &task_id,
            command,
            TaskProcess::SshClient(self.ssh_client()),
            name.clone(),
            self.now(),
        );
        lock(&self.tasks).background_tasks.insert(task_id.clone(), Arc::clone(&background_task));
        // Python reference: cpact/system_connections/ssh_tasks.py:89
        self.logger.info(format!("Starting privileged ({priv_mode}) background task {task_id}"));
        let (tid, cmd, mode) = (task_id.clone(), command.to_owned(), priv_mode.to_owned());
        self.spawn_worker(&background_task, name, move |me| me.privileged_background_worker(&tid, &cmd, &mode))?;

        if exec_mode == ExecutionMode::BackgroundWait || (wait && !matches!(timeout, PyValue::None)) {
            return Ok(self.wait_for_task(&task_id, timeout));
        }
        let mut r = TaskResult::new(task_id, command, TaskStatus::Running);
        r.start_time = PyNum::Float(background_task.start_time);
        Ok(Some(r))
    }

    /// `_privileged_background_worker(task_id, command, priv_mode)`.
    /// Python reference: cpact/system_connections/ssh_tasks.py:101
    pub fn privileged_background_worker(&self, task_id: &str, command: &str, priv_mode: &str) {
        let start_time = self.now();
        let mut shell: Option<Arc<PrivilegedShell>> = None;
        let mut body = || -> Result<TaskResult, SshConnError> {
            let sh = self.open_privileged_shell(priv_mode)?;
            shell = Some(Arc::clone(&sh));
            let already_terminated = {
                let t = lock(&self.tasks);
                match t.background_tasks.get(task_id) {
                    Some(bt) => {
                        *lock(&bt.priv_shell) = Some(Arc::clone(&sh));
                        bt.is_terminated()
                    }
                    None => true,
                }
            };
            let (stdout, exit_code) = if already_terminated {
                (String::new(), -1)
            } else {
                // No client-side limit: wait_for_task()/terminate_task() bound it.
                sh.run(command, Some(f64::INFINITY))?
            };
            let status = if self.task_terminated(task_id) {
                TaskStatus::Terminated
            } else if exit_code == 0 {
                TaskStatus::Completed
            } else {
                TaskStatus::Failed
            };
            let mut r = TaskResult::new(task_id, command, status);
            r.return_code = Some(exit_code);
            r.stdout = Some(stdout);
            r.start_time = PyNum::Float(start_time);
            r.end_time = Some(PyNum::Float(self.now()));
            Ok(r)
        };
        let mut result = match body() {
            Ok(r) => r,
            Err(e) => {
                // Python reference: cpact/system_connections/ssh_tasks.py:135
                self.logger.error(format!("Privileged background task {task_id} failed: {e}"));
                let mut r = TaskResult::new(task_id, command, TaskStatus::Failed);
                r.return_code = Some(-1);
                r.stderr = Some(e.to_string());
                r.start_time = PyNum::Float(start_time);
                r.end_time = Some(PyNum::Float(self.now()));
                r
            }
        };
        if let Some(sh) = shell {
            sh.close();
        }
        result.set_execution_time();

        self.complete_task(task_id, &result);
        // Python reference: cpact/system_connections/ssh_tasks.py:159
        self.logger.info(format!("Privileged background task {task_id} completed with status: {}", result.status));
    }

    // ------------------------------------------------------------------ plain background

    /// `_execute_background(task_id, command)`: start the worker thread.
    /// Python reference: cpact/system_connections/ssh_tasks.py:163
    pub fn execute_background(&self, task_id: &str, command: &PyValue) {
        if let Err(e) = self.start_background(task_id, command) {
            self.logger.error(formatted_traceback(&e));
            // Python reference: cpact/system_connections/ssh_tasks.py:183
            self.logger.error(format!("Failed to start background task {task_id}: {e}"));
            let mut result = TaskResult::new(task_id, py_fmt::str(command), TaskStatus::Failed);
            result.stderr = Some(e.message.clone());
            result.return_code = Some(-1);
            result.start_time = PyNum::Float(self.now());
            lock(&self.tasks).completed_tasks.insert(task_id.to_owned(), result);
        }
    }

    fn start_background(&self, task_id: &str, command: &PyValue) -> Result<(), PyException> {
        let command_str = py_fmt::str(command);
        // Python reference: cpact/system_connections/ssh_tasks.py:167
        self.logger.info(format!("Starting background task {task_id}: {command_str}"));
        let name = thread_name("_background_worker");
        let background_task = BackgroundTask::new(
            task_id,
            &command_str,
            TaskProcess::SshClient(self.ssh_client()),
            name.clone(),
            self.now(),
        );
        lock(&self.tasks).background_tasks.insert(task_id.to_owned(), Arc::clone(&background_task));
        let (tid, cmd) = (task_id.to_owned(), command.clone());
        self.spawn_worker(&background_task, name, move |me| {
            let _result = me.background_worker(&tid, &cmd);
        })?;
        // Python reference: cpact/system_connections/ssh_tasks.py:177
        self.logger.info(format!("Started background task {task_id}"));
        Ok(())
    }

    /// `_background_worker(task_id, command)`. Python reference: cpact/system_connections/ssh_tasks.py:195
    pub fn background_worker(&self, task_id: &str, command: &PyValue) -> TaskResult {
        let start_time = self.now();
        let mut stdout_data = String::new();
        let mut stderr_data = String::new();
        let mut streams: Option<ExecStreams> = None;

        let outcome =
            self.background_worker_body(task_id, command, start_time, &mut stdout_data, &mut stderr_data, &mut streams);
        let result = match outcome {
            Ok(r) => r,
            Err(e) => {
                self.logger.error(formatted_traceback(&e.to_py()));
                // Python reference: cpact/system_connections/ssh_tasks.py:330
                self.logger.error(format!("Error in background worker for task {task_id}: {e}"));
                let mut r = TaskResult::new(task_id, py_fmt::str(command), TaskStatus::Failed);
                r.return_code = Some(-1);
                r.stdout = Some(stdout_data.clone()); // Return any partial stdout we collected
                r.stderr = Some(format!("{stderr_data}\nError: {e}")); // Include partial stderr + error
                r.start_time = PyNum::Float(start_time);
                r.end_time = Some(PyNum::Float(self.now()));
                r.set_execution_time();
                r
            }
        };

        // finally: always close channels to prevent resource leaks. The
        // `except Exception: debug("Error closing channels ...")` is unreachable
        // (the file `close()`s cannot fail at the boundary).
        // Python reference: cpact/system_connections/ssh_tasks.py:348-353
        if let Some(st) = &streams {
            st.stdin.close();
            st.stdout.close();
            st.stderr.close();
        }

        // Move task to completed tasks
        self.complete_task(task_id, &result);

        // Python reference: cpact/system_connections/ssh_tasks.py:366
        self.logger.info(format!("Background task {task_id} completed with status: {}", result.status));
        result
    }

    fn background_worker_body(
        &self,
        task_id: &str,
        command: &PyValue,
        start_time: f64,
        stdout_data: &mut String,
        stderr_data: &mut String,
        streams: &mut Option<ExecStreams>,
    ) -> Result<TaskResult, SshConnError> {
        let track_pid = self.track_remote_pid();
        let remote_command = if track_pid {
            PyValue::Str(format!("echo \"{PID_MARKER}$$\"; {}", py_fmt::str(command)))
        } else {
            command.clone()
        };
        let mut pid_pending = track_pid;

        // Execute command. Python reference: cpact/system_connections/ssh_tasks.py:211
        let st = self.exec_command_py(&remote_command, &PyValue::None)?;
        *streams = Some(st.clone());

        // Store channels in background task for potential termination
        {
            let t = lock(&self.tasks);
            if let Some(bt) = t.background_tasks.get(task_id) {
                *lock(&bt.channels) = Some(st.clone());
            }
        }

        stdout_data.clear();
        stderr_data.clear();

        let out_ch = Arc::clone(st.stdout.channel());
        let err_ch = Arc::clone(st.stderr.channel());
        // Python reference: cpact/system_connections/ssh_tasks.py:223-224
        out_ch.settimeout(Some(std::time::Duration::from_secs(1)));
        err_ch.settimeout(Some(std::time::Duration::from_secs(1)));

        loop {
            // Check if task was terminated
            {
                let t = lock(&self.tasks);
                if t.background_tasks.get(task_id).is_some_and(|bt| bt.is_terminated()) {
                    // Python reference: cpact/system_connections/ssh_tasks.py:233
                    self.logger.info(format!("Background task {task_id} was terminated"));
                    break;
                }
            }

            let mut poll = || -> Result<bool, SshConnError> {
                // Read available stdout. Python reference: cpact/system_connections/ssh_tasks.py:238
                if out_ch.recv_ready() {
                    let chunk = decode_utf8_ignore(&out_ch.recv(4096)?);
                    stdout_data.push_str(&chunk);
                    if pid_pending {
                        let (rest, pid, done) = extract_pid_marker(stdout_data);
                        *stdout_data = rest;
                        if done {
                            pid_pending = false;
                            if let Some(pid) = pid {
                                let t = lock(&self.tasks);
                                if let Some(bt) = t.background_tasks.get(task_id) {
                                    *lock(&bt.remote_pid) = Some(pid);
                                }
                            }
                        }
                    }
                }

                // Read available stderr
                if err_ch.recv_stderr_ready() {
                    let chunk = decode_utf8_ignore(&err_ch.recv_stderr(4096)?);
                    stderr_data.push_str(&chunk);
                }

                // Check if command finished
                if out_ch.exit_status_ready() {
                    // Read any remaining data
                    while out_ch.recv_ready() {
                        stdout_data.push_str(&decode_utf8_ignore(&out_ch.recv(4096)?));
                    }
                    while err_ch.recv_stderr_ready() {
                        stderr_data.push_str(&decode_utf8_ignore(&err_ch.recv_stderr(4096)?));
                    }
                    return Ok(true);
                }

                self.b.sys.sleep(0.1)?;
                Ok(false)
            };

            match poll() {
                Ok(true) => break,
                Ok(false) => {}
                Err(e) => {
                    self.logger.error(formatted_traceback(&e.to_py()));
                    // Check if it's a timeout (normal) or real error
                    if !py_lower(&e.to_string()).contains("timeout") {
                        // Python reference: cpact/system_connections/ssh_tasks.py:282
                        self.logger.warning(format!("Error reading from channels: {e}"));
                        break;
                    }
                }
            }
        }

        // Get exit code
        let mut exit_code = -1;
        if pid_pending {
            let (rest, _, _) = extract_pid_marker(stdout_data);
            *stdout_data = rest;
        }
        {
            // `recv_exit_status()` cannot fail at the boundary, so the
            // `except Exception: warning("Could not get exit status: ...")` is unreachable.
            let t = lock(&self.tasks);
            if t.background_tasks.get(task_id).is_some_and(|bt| !bt.is_terminated()) {
                // Python reference: cpact/system_connections/ssh_tasks.py:296
                exit_code = out_ch.recv_exit_status();
            }
        }

        // Determine final status
        let is_terminated = self.task_terminated(task_id);
        let status = if is_terminated {
            TaskStatus::Terminated
        } else if exit_code == 0 {
            TaskStatus::Completed
        } else {
            TaskStatus::Failed
        };

        let mut result = TaskResult::new(task_id, py_fmt::str(command), status);
        result.return_code = Some(exit_code);
        result.stdout = Some(stdout_data.clone());
        result.stderr = Some(stderr_data.clone());
        result.start_time = PyNum::Float(start_time);
        result.end_time = Some(PyNum::Float(self.now()));
        result.set_execution_time();
        Ok(result)
    }

    // ------------------------------------------------------------------ waiting

    /// `wait_for_task(task_id, timeout=None)`: the result, or (timeout) terminate and
    /// collect a partial/TIMEOUT result; `None` when the task is unknown.
    /// Python reference: cpact/system_connections/ssh_tasks.py:371
    #[must_use]
    pub fn wait_for_task(&self, task_id: &str, timeout: &PyValue) -> Option<TaskResult> {
        match self.wait_for_task_body(task_id, timeout) {
            Ok(r) => r,
            Err(e) => {
                self.logger.error(formatted_traceback(&e));
                // Python reference: cpact/system_connections/ssh_tasks.py:446
                self.logger.error(format!("Error waiting for task {task_id}: {e}"));
                // Even on error, try to return something useful
                let mut r = TaskResult::new(task_id, format!("Unknown command for {task_id}"), TaskStatus::Failed);
                r.return_code = Some(-1);
                r.stdout = Some(String::new());
                r.stderr = Some(format!("Error waiting for task: {e}"));
                r.start_time = PyNum::Float(self.now());
                r.end_time = Some(PyNum::Float(self.now()));
                r.execution_time = Some(PyNum::Int(0));
                Some(r)
            }
        }
    }

    fn wait_for_task_body(&self, task_id: &str, timeout: &PyValue) -> Result<Option<TaskResult>, PyException> {
        let background_task = {
            let t = lock(&self.tasks);
            if let Some(r) = t.completed_tasks.get(task_id) {
                return Ok(Some(r.clone()));
            }
            let Some(bt) = t.background_tasks.get(task_id) else {
                // Python reference: cpact/system_connections/ssh_tasks.py:392
                self.logger.warning(format!("Task {task_id} not found"));
                return Ok(None);
            };
            Arc::clone(bt)
        };

        // Wait for completion outside the lock
        if background_task.completed.wait_py(timeout)? {
            return Ok(match background_task.result_queue.get_nowait() {
                Some(r) => Some(r),
                // Check completed tasks again
                None => lock(&self.tasks).completed_tasks.get(task_id).cloned(),
            });
        }

        // Timeout occurred - terminate task and return partial results
        // Python reference: cpact/system_connections/ssh_tasks.py:407
        self.logger.warning(format!("Timeout waiting for task {task_id}, terminating and collecting results"));

        // Force terminate the task
        let _terminated = self.terminate_task(task_id);

        // Wait a bit for termination to complete
        background_task.completed.wait(Some(2.0))?;

        // Try to get the result from the queue or completed tasks
        if let Some(r) = background_task.result_queue.get_nowait() {
            return Ok(Some(r));
        }
        let mut t = lock(&self.tasks);
        if let Some(r) = t.completed_tasks.get(task_id) {
            return Ok(Some(r.clone()));
        }
        let mut result = TaskResult::new(task_id, background_task.command.clone(), TaskStatus::Timeout);
        result.return_code = Some(-1);
        result.stdout = Some(String::new());
        // Python reference: cpact/system_connections/ssh_tasks.py:433
        result.stderr = Some(format!("Task timed out after {} seconds", py_fmt::str(timeout)));
        result.start_time = PyNum::Float(background_task.start_time);
        result.end_time = Some(PyNum::Float(self.now()));
        result.set_execution_time();
        t.completed_tasks.insert(task_id.to_owned(), result.clone());
        Ok(Some(result))
    }

    /// `wait_for_all_tasks(timeout=None)`. Python reference: cpact/system_connections/ssh_tasks.py:465
    #[must_use]
    pub fn wait_for_all_tasks(&self, timeout: Option<PyNum>) -> IndexMap<String, TaskResult> {
        let start_time = self.now();
        let mut results: IndexMap<String, TaskResult> = IndexMap::new();

        // Get snapshot of current background tasks
        let task_ids: Vec<String> = {
            let t = lock(&self.tasks);
            let ids = t.background_tasks.keys().cloned().collect();
            // Also include already completed tasks
            results.extend(t.completed_tasks.iter().map(|(k, v)| (k.clone(), v.clone())));
            ids
        };

        for task_id in task_ids {
            let mut remaining_timeout = PyValue::None;
            if let Some(t) = timeout {
                let elapsed = self.now() - start_time;
                // `max(0, timeout - elapsed)`; `<= 0` breaks.
                let remaining = as_f64(t) - elapsed;
                if remaining.is_nan() || remaining <= 0.0 {
                    break;
                }
                remaining_timeout = PyValue::Float(remaining);
            }

            if let Some(result) = self.wait_for_task(&task_id, &remaining_timeout) {
                results.insert(task_id, result);
            }
        }
        results
    }

    /// `get_task_result_and_details(task_id)`. Python reference: cpact/system_connections/ssh_tasks.py:499
    #[must_use]
    pub fn get_task_result_and_details(&self, task_id: &str) -> Option<PyDict> {
        let t = lock(&self.tasks);
        // Check completed tasks first
        if let Some(result) = t.completed_tasks.get(task_id) {
            let mut d = PyDict::new();
            d.insert(k("task_id"), s(task_id));
            d.insert(k("command"), s(&result.command));
            d.insert(k("status"), s(result.status.value()));
            d.insert(k("return_code"), result.return_code.map_or(PyValue::None, PyValue::Int));
            d.insert(k("stdout"), opt_s(result.stdout.as_ref()));
            d.insert(k("stderr"), opt_s(result.stderr.as_ref()));
            d.insert(k("start_time"), num_value(result.start_time));
            d.insert(k("end_time"), result.end_time.map_or(PyValue::None, num_value));
            d.insert(k("execution_time"), result.execution_time.map_or(PyValue::None, num_value));
            d.insert(k("is_running"), PyValue::Bool(false));
            d.insert(k("has_result"), PyValue::Bool(true));
            return Some(d);
        }

        // Check running tasks
        if let Some(bt) = t.background_tasks.get(task_id) {
            let mut d = PyDict::new();
            d.insert(k("task_id"), s(task_id));
            d.insert(k("command"), s(&bt.command));
            d.insert(k("status"), s(TaskStatus::Running.value()));
            d.insert(k("return_code"), PyValue::None);
            d.insert(k("stdout"), s(""));
            d.insert(k("stderr"), s(""));
            d.insert(k("start_time"), PyValue::Float(bt.start_time));
            d.insert(k("end_time"), PyValue::None);
            d.insert(k("execution_time"), PyValue::None);
            d.insert(k("current_runtime"), PyValue::Float(self.now() - bt.start_time));
            d.insert(k("is_running"), PyValue::Bool(true));
            d.insert(k("has_result"), PyValue::Bool(false));
            return Some(d);
        }
        None
    }

    /// `wait_for_task_with_details(task_id, timeout=None, wait=True)` →
    /// `(stdout, stderr, exit_code, status)`, never `None`.
    /// Python reference: cpact/system_connections/ssh_tasks.py:554
    #[must_use]
    pub fn wait_for_task_with_details(&self, task_id: &str, timeout: &PyValue, wait: bool) -> TaskDetails {
        if !wait {
            if let Some(details) = self.get_task_result_and_details(task_id) {
                return details_tuple(&details);
            }
            // Return empty result instead of None
            return TaskDetails::Tuple {
                stdout: Some(String::new()),
                // Python reference: cpact/system_connections/ssh_tasks.py:584
                stderr: Some(format!("Task {task_id} not found")),
                return_code: Some(-1),
                status: "not_found".to_owned(),
            };
        }

        // Wait for task completion
        let Some(result) = self.wait_for_task(task_id, timeout) else {
            // Python reference: cpact/system_connections/ssh_tasks.py:593
            self.logger.warning(format!("Unexpected None result for task {task_id}"));
            return TaskDetails::Tuple {
                stdout: Some(String::new()),
                stderr: Some(format!("Task {task_id} returned None result")),
                return_code: Some(-1),
                status: "error".to_owned(),
            };
        };
        result_tuple(&result)
    }

    /// `get_all_tasks()`: task id → details dict (running first, then completed).
    /// The `except Exception` (traceback + `Error getting all tasks: ...`) is unreachable:
    /// nothing in the body can raise. Python reference: cpact/system_connections/ssh_tasks.py:599
    #[must_use]
    pub fn get_all_tasks(&self) -> PyDict {
        let mut all_tasks = PyDict::new();
        let t = lock(&self.tasks);
        // Add running tasks
        for (task_id, bt) in &t.background_tasks {
            let mut d = PyDict::new();
            d.insert(k("task_id"), s(task_id));
            d.insert(k("command"), s(&bt.command));
            d.insert(k("status"), s(TaskStatus::Running.value()));
            d.insert(k("start_time"), PyValue::Float(bt.start_time));
            d.insert(k("current_runtime"), PyValue::Float(self.now() - bt.start_time));
            d.insert(k("is_running"), PyValue::Bool(true));
            d.insert(k("has_result"), PyValue::Bool(false));
            all_tasks.insert(k(task_id), PyValue::Dict(d));
        }
        // Add completed tasks
        for (task_id, result) in &t.completed_tasks {
            let mut d = PyDict::new();
            d.insert(k("task_id"), s(task_id));
            d.insert(k("command"), s(&result.command));
            d.insert(k("status"), s(result.status.value()));
            d.insert(k("return_code"), result.return_code.map_or(PyValue::None, PyValue::Int));
            d.insert(k("stdout"), opt_s(result.stdout.as_ref()));
            d.insert(k("stderr"), opt_s(result.stderr.as_ref()));
            d.insert(k("start_time"), num_value(result.start_time));
            d.insert(k("end_time"), result.end_time.map_or(PyValue::None, num_value));
            d.insert(k("execution_time"), result.execution_time.map_or(PyValue::None, num_value));
            d.insert(k("is_running"), PyValue::Bool(false));
            d.insert(k("has_result"), PyValue::Bool(true));
            all_tasks.insert(k(task_id), PyValue::Dict(d));
        }
        all_tasks
    }

    // ------------------------------------------------------------------ remote PID tracking

    /// `_track_remote_pid()`: `<prefix>_track_remote_pid` when set, else the one-time
    /// POSIX-shell probe. Python reference: cpact/system_connections/ssh_tasks.py:641
    #[must_use]
    pub fn track_remote_pid(&self) -> bool {
        let value = match parse_optional_bool(&self.conn_config.track_remote_pid) {
            Ok(v) => v,
            Err(_) => {
                // Python reference: cpact/system_connections/ssh_tasks.py:652
                self.logger.warning(format!(
                    "Invalid track_remote_pid value {}; auto-detecting",
                    py_fmt::repr(&self.conn_config.track_remote_pid)
                ));
                None
            }
        };
        if let Some(v) = value {
            return v;
        }
        self.remote_shell_is_posix()
    }

    /// `_remote_shell_is_posix()`: probe (once per connection) for a POSIX shell.
    /// Python reference: cpact/system_connections/ssh_tasks.py:660
    #[must_use]
    pub fn remote_shell_is_posix(&self) -> bool {
        if let Some(v) = *lock(&self.posix_shell) {
            return v;
        }
        // Python reference: cpact/system_connections/ssh_tasks.py:666
        let probe = "echo \"__cpact_probe_$((6*7))_$$\"";
        let run = || -> Result<bool, SshConnError> {
            // Python reference: cpact/system_connections/ssh_tasks.py:669-670
            let st = self.client_for("exec_command")?.exec_command(probe, Some(15.0))?;
            let out = decode_utf8_ignore(&st.stdout.read()?);
            let out = py_str::strip(&out);
            let re = py_re::compile(r"__cpact_probe_42_\d+", py_re::Flags::NONE)
                .map_err(|e| PyException::builtin(e.python_type().unwrap_or("error"), e.to_string()))?;
            let m = re.fullmatch(out).map_err(|e| PyException::builtin(e.python_type().unwrap_or("error"), e.to_string()))?;
            Ok(m.is_some())
        };
        let is_posix = match run() {
            Ok(v) => v,
            Err(e) => {
                // Python reference: cpact/system_connections/ssh_tasks.py:673
                self.logger.warning(format!("POSIX shell probe failed ({e}); not wrapping commands"));
                false
            }
        };
        *lock(&self.posix_shell) = Some(is_posix);
        // Python reference: cpact/system_connections/ssh_tasks.py:675
        self.logger.info(format!(
            "Remote shell is {}; remote PID tracking {} for timeout/terminate",
            if is_posix { "POSIX" } else { "not POSIX" },
            if is_posix { "enabled" } else { "disabled" }
        ));
        is_posix
    }

    /// `_kill_remote_process_group(pid)`: best-effort TERM, then KILL.
    /// Python reference: cpact/system_connections/ssh_tasks.py:681
    pub fn kill_remote_process_group(&self, pid: i64) {
        // `kill -SIG -PGID` (no `--`): dash/BusyBox kill builtins reject `--`.
        // Python reference: cpact/system_connections/ssh_tasks.py:689
        let kill_cmd = format!(
            "kill -TERM -{pid} 2>/dev/null || kill -TERM {pid} 2>/dev/null; sleep 2; kill -0 -{pid} 2>/dev/null && kill \
             -KILL -{pid} 2>/dev/null; kill -0 {pid} 2>/dev/null && kill -KILL {pid} 2>/dev/null; true"
        );
        let run = || -> Result<(), SshConnError> {
            // Python reference: cpact/system_connections/ssh_tasks.py:696-697
            let st = self.client_for("exec_command")?.exec_command(&kill_cmd, Some(15.0))?;
            st.stdout.channel().recv_exit_status();
            Ok(())
        };
        match run() {
            // Python reference: cpact/system_connections/ssh_tasks.py:698
            Ok(()) => self.logger.info(format!("Killed remote process group {pid}")),
            // Python reference: cpact/system_connections/ssh_tasks.py:700
            Err(e) => self.logger.warning(format!("Could not kill remote process group {pid}: {e}")),
        }
    }

    // ------------------------------------------------------------------ termination

    /// `terminate_task(task_id)`. Python reference: cpact/system_connections/ssh_tasks.py:702
    #[must_use]
    pub fn terminate_task(&self, task_id: &str) -> bool {
        let background_task = {
            let t = lock(&self.tasks);
            let Some(bt) = t.background_tasks.get(task_id) else {
                // Python reference: cpact/system_connections/ssh_tasks.py:720
                self.logger.warning(format!("Task {task_id} not found or already completed"));
                return false;
            };
            // Mark as terminated - the background worker will detect this
            bt.set_terminated(true);
            Arc::clone(bt)
        };

        match self.terminate_body(&background_task) {
            Ok(()) => {
                // Python reference: cpact/system_connections/ssh_tasks.py:755
                self.logger.info(format!("Initiated termination for task {task_id}"));
                true
            }
            Err(e) => {
                self.logger.error(formatted_traceback(&e.to_py()));
                // Python reference: cpact/system_connections/ssh_tasks.py:762
                self.logger.error(format!("Failed to terminate task {task_id}: {e}"));

                // Even if termination failed, create a terminated result. (Building it
                // cannot fail, so the nested `except Exception as cleanup_error` is
                // unreachable.)
                let mut result = TaskResult::new(task_id, background_task.command.clone(), TaskStatus::Terminated);
                result.return_code = Some(-1);
                result.start_time = PyNum::Float(background_task.start_time);
                result.end_time = Some(PyNum::Float(self.now()));
                result.stdout = Some(String::new()); // No partial output available in this case
                result.stderr = Some(format!("Task termination failed: {e}"));
                result.set_execution_time();

                // Force move to completed tasks
                let mut t = lock(&self.tasks);
                t.background_tasks.shift_remove(task_id);
                t.completed_tasks.insert(task_id.to_owned(), result);
                false
            }
        }
    }

    fn terminate_body(&self, background_task: &BackgroundTask) -> Result<(), SshConnError> {
        let remote_pid = *lock(&background_task.remote_pid);
        if let Some(pid) = remote_pid.filter(|p| *p != 0) {
            self.kill_remote_process_group(pid);
        }

        let priv_shell = lock(&background_task.priv_shell).clone();
        if let Some(shell) = priv_shell {
            // Privileged task: Ctrl+C the PTY, then close it (SIGHUP) — try/finally.
            let interrupted = shell.interrupt(2.0);
            shell.close();
            interrupted?;
        }

        // Try to send Ctrl+C signal to the command if channels are available
        let channels = lock(&background_task.channels).clone();
        if let Some(st) = channels {
            let signal = || -> Result<(), SshConnError> {
                let ch = st.stdout.channel();
                if !ch.closed() {
                    // Python reference: cpact/system_connections/ssh_tasks.py:742
                    ch.send(b"\x03")?; // Send Ctrl+C
                    self.b.sys.sleep(0.1)?;
                }
                if !ch.closed() {
                    ch.close();
                }
                Ok(())
            };
            if let Err(e) = signal() {
                self.logger.error(formatted_traceback(&e.to_py()));
                // Python reference: cpact/system_connections/ssh_tasks.py:752
                self.logger.warning(format!("Could not send termination signal: {e}"));
            }
        }
        Ok(())
    }

    /// `terminate_all_tasks()` → the ids that were terminated.
    /// Python reference: cpact/system_connections/ssh_tasks.py:790
    #[must_use]
    pub fn terminate_all_tasks(&self) -> Vec<String> {
        let task_ids: Vec<String> = lock(&self.tasks).background_tasks.keys().cloned().collect();
        let mut terminated = Vec::new();
        for task_id in task_ids {
            if self.terminate_task(&task_id) {
                terminated.push(task_id);
            }
        }
        terminated
    }

    /// `get_task_output(task_id)`. Python reference: cpact/system_connections/ssh_tasks.py:807
    #[must_use]
    pub fn get_task_output(&self, task_id: &str) -> Option<TaskResult> {
        lock(&self.tasks).completed_tasks.get(task_id).cloned()
    }

    /// `close_task(task_id)`. Python reference: cpact/system_connections/ssh_tasks.py:820
    #[must_use]
    pub fn close_task(&self, task_id: &str) -> bool {
        let mut t = lock(&self.tasks);
        if t.completed_tasks.shift_remove(task_id).is_some() {
            // Python reference: cpact/system_connections/ssh_tasks.py:833
            self.logger.info(format!("Closed task {task_id}"));
            return true;
        }
        false
    }

    /// `close_all_completed_tasks()`. Python reference: cpact/system_connections/ssh_tasks.py:837
    #[must_use]
    pub fn close_all_completed_tasks(&self) -> Vec<String> {
        let closed_task_ids: Vec<String> = {
            let mut t = lock(&self.tasks);
            let ids = t.completed_tasks.keys().cloned().collect();
            t.completed_tasks.clear();
            ids
        };
        // Python reference: cpact/system_connections/ssh_tasks.py:849
        self.logger.info(format!("Closed {} completed tasks", closed_task_ids.len()));
        closed_task_ids
    }

    /// `get_task_result(task_id, wait=False, timeout=None, force_stop=False)`.
    /// Python reference: cpact/system_connections/ssh_tasks.py:855
    #[must_use]
    pub fn get_task_result(&self, task_id: &str, wait: bool, timeout: &PyValue, force_stop: bool) -> TaskDetails {
        if force_stop {
            let _terminated = self.terminate_task(task_id);
        }
        self.wait_for_task_with_details(task_id, timeout, wait)
    }

    /// `get_all_background_results(wait=True, timeout=None, force_stop_remaining=True)`.
    /// Python reference: cpact/system_connections/ssh_tasks.py:885
    #[must_use]
    pub fn get_all_background_results(
        &self,
        wait: bool,
        timeout: Option<PyNum>,
        force_stop_remaining: bool,
    ) -> IndexMap<String, TaskDetails> {
        let mut results: IndexMap<String, TaskDetails> = IndexMap::new();

        if wait {
            for (task_id, result) in self.wait_for_all_tasks(timeout) {
                results.insert(task_id, result_tuple(&result));
            }
        } else {
            // Just get current status of all tasks
            for (task_id, details) in self.get_all_tasks() {
                let id = match &task_id.0 {
                    PyValue::Str(x) => x.clone(),
                    // CATCH-ALL: keys are task id strings.
                    other => py_fmt::str(other),
                };
                let tuple = match &details {
                    PyValue::Dict(d) => details_tuple(d),
                    // CATCH-ALL: values are the dicts built by get_all_tasks.
                    _ => details_tuple(&PyDict::new()),
                };
                results.insert(id, tuple);
            }
        }

        if force_stop_remaining {
            let running_tasks: Vec<String> = results
                .iter()
                .filter(|(_, d)| matches!(d, TaskDetails::Tuple { status, .. } if status == "running"))
                .map(|(id, _)| id.clone())
                .collect();
            for task_id in running_tasks {
                let _terminated = self.terminate_task(&task_id);
            }
        }

        results
    }

    /// `cleanup_task(task_id)`. Python reference: cpact/system_connections/ssh_tasks.py:933
    #[must_use]
    pub fn cleanup_task(&self, task_id: &str) -> bool {
        self.close_task(task_id)
    }

    /// `cleanup_completed_tasks()`. Python reference: cpact/system_connections/ssh_tasks.py:943
    #[must_use]
    pub fn cleanup_completed_tasks(&self) -> i64 {
        i64::try_from(self.close_all_completed_tasks().len()).unwrap_or(i64::MAX)
    }

    /// `cleanup_all_tasks()`. Python reference: cpact/system_connections/ssh_tasks.py:947
    #[must_use]
    pub fn cleanup_all_tasks(&self) -> i64 {
        // First terminate any running tasks
        let terminated = self.terminate_all_tasks();
        // Clean up all tasks
        let closed = self.close_all_completed_tasks();
        i64::try_from(terminated.len().saturating_add(closed.len())).unwrap_or(i64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_marker_extraction() {
        assert_eq!(extract_pid_marker("__CPACT_RE"), ("__CPACT_RE".into(), None, false));
        assert_eq!(extract_pid_marker("hello"), ("hello".into(), None, true));
        assert_eq!(extract_pid_marker("__CPACT_REMOTE_PID__=12"), ("__CPACT_REMOTE_PID__=12".into(), None, false));
        assert_eq!(extract_pid_marker("__CPACT_REMOTE_PID__= 42 \nout\n"), ("out\n".into(), Some(42), true));
        assert_eq!(extract_pid_marker("__CPACT_REMOTE_PID__=$$\nx"), ("x".into(), None, true));
        assert_eq!(extract_pid_marker(""), (String::new(), None, false));
    }
}
