// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/constants.py` (`ExecutionMode`, `TaskStatus`,
//! `TaskResult`, `BackgroundTask`).
//!
//! Port notes:
//! * `TaskResult` is a `@dataclass`: [`TaskResult::repr`] is its generated `__repr__`;
//!   `start_time` defaults to the `int` `0`, so time fields are [`PyNum`]s.
//! * `stdout`/`stderr` are `Option<String>`: `None` only where Python stores `None`
//!   (`Popen.communicate()` returning `None` for a stream whose reader thread died
//!   decoding it on Windows).
//! * `BackgroundTask.process` holds a `subprocess.Popen` (LocalConnection) or the
//!   `paramiko.SSHClient` (SSHConnection) → [`TaskProcess`]. The attributes Python mutates
//!   under the connection's lock (`terminated`, `channels`, `remote_pid`, `priv_shell`)
//!   have their own mutex here, since the task object is shared with its worker thread.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use cpact_pyshim::py_fmt::{float_repr, str_repr};
use cpact_pyshim::value::PyValue;

use crate::process::{Popen, PyNum};
use crate::ssh::{ExecStreams, SshClient};

use super::privilege::PrivilegedShell;
use super::sys_api::{PyEvent, PyQueue, lock};

/// `class ExecutionMode(Enum)`. Python reference: cpact/system_connections/constants.py:58
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExecutionMode {
    Synchronous,
    Background,
    BackgroundWait,
}

impl ExecutionMode {
    /// `mode.value`.
    #[must_use]
    pub fn value(self) -> &'static str {
        match self {
            Self::Synchronous => "synchronous",
            Self::Background => "background",
            Self::BackgroundWait => "background_wait",
        }
    }

    /// `mode.name`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Synchronous => "SYNCHRONOUS",
            Self::Background => "BACKGROUND",
            Self::BackgroundWait => "BACKGROUND_WAIT",
        }
    }

    /// `repr(mode)`: `<ExecutionMode.SYNCHRONOUS: 'synchronous'>`.
    #[must_use]
    pub fn repr(self) -> String {
        format!("<ExecutionMode.{}: {}>", self.name(), str_repr(self.value()))
    }
}

/// `str(mode)` / f-string: `ExecutionMode.SYNCHRONOUS`.
impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ExecutionMode.{}", self.name())
    }
}

/// `class TaskStatus(Enum)`. Python reference: cpact/system_connections/constants.py:64
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    Running,
    Completed,
    Failed,
    Timeout,
    Terminated,
}

impl TaskStatus {
    /// `status.value`.
    #[must_use]
    pub fn value(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
            Self::Terminated => "terminated",
        }
    }

    /// `status.name`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Running => "RUNNING",
            Self::Completed => "COMPLETED",
            Self::Failed => "FAILED",
            Self::Timeout => "TIMEOUT",
            Self::Terminated => "TERMINATED",
        }
    }

    /// `repr(status)`: `<TaskStatus.COMPLETED: 'completed'>`.
    #[must_use]
    pub fn repr(self) -> String {
        format!("<TaskStatus.{}: {}>", self.name(), str_repr(self.value()))
    }
}

/// `str(status)` / f-string: `TaskStatus.COMPLETED` (Python 3.11 `Enum.__str__`).
impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TaskStatus.{}", self.name())
    }
}

/// `repr()` of an `int`/`float`.
#[must_use]
pub fn num_repr(n: PyNum) -> String {
    match n {
        PyNum::Int(i) => i.to_string(),
        PyNum::Float(f) => float_repr(f),
    }
}

/// A number as a [`PyValue`].
#[must_use]
pub fn num_value(n: PyNum) -> PyValue {
    match n {
        PyNum::Int(i) => PyValue::Int(i),
        PyNum::Float(f) => PyValue::Float(f),
    }
}

/// An optional number as a [`PyValue`] (`None`).
#[must_use]
pub fn opt_num_value(n: Option<PyNum>) -> PyValue {
    n.map_or(PyValue::None, num_value)
}

/// An optional string as a [`PyValue`] (`None`).
#[must_use]
pub fn opt_str_value(s: Option<&str>) -> PyValue {
    s.map_or(PyValue::None, |s| PyValue::Str(s.to_owned()))
}

/// `a - b` for two numbers (`int - int` stays `int`; overflow goes to float, where
/// Python would produce a big int: unreachable for times).
#[must_use]
pub fn num_sub(a: PyNum, b: PyNum) -> PyNum {
    match (a, b) {
        (PyNum::Int(x), PyNum::Int(y)) => x.checked_sub(y).map_or_else(|| PyNum::Float(as_f64(a) - as_f64(b)), PyNum::Int),
        // CATCH-ALL: any float operand makes the result a float.
        _ => PyNum::Float(as_f64(a) - as_f64(b)),
    }
}

/// `float(n)`.
#[must_use]
pub fn as_f64(n: PyNum) -> f64 {
    match n {
        PyNum::Int(i) => cpact_pyshim::py_builtins::int_to_float(i),
        PyNum::Float(f) => f,
    }
}

/// `@dataclass class TaskResult`. Python reference: cpact/system_connections/constants.py:72
#[derive(Debug, Clone, PartialEq)]
pub struct TaskResult {
    pub task_id: String,
    pub command: String,
    pub status: TaskStatus,
    /// `return_code: Optional[int] = None`.
    pub return_code: Option<i64>,
    /// `stdout: str = ""`.
    pub stdout: Option<String>,
    /// `stderr: str = ""`.
    pub stderr: Option<String>,
    /// `start_time: float = 0`.
    pub start_time: PyNum,
    /// `end_time: Optional[float] = None`.
    pub end_time: Option<PyNum>,
    /// `execution_time: Optional[float] = None`.
    pub execution_time: Option<PyNum>,
}

impl TaskResult {
    /// `TaskResult(task_id=..., command=..., status=...)` with every other field at its
    /// default.
    #[must_use]
    pub fn new(task_id: impl Into<String>, command: impl Into<String>, status: TaskStatus) -> Self {
        Self {
            task_id: task_id.into(),
            command: command.into(),
            status,
            return_code: None,
            stdout: Some(String::new()),
            stderr: Some(String::new()),
            start_time: PyNum::Int(0),
            end_time: None,
            execution_time: None,
        }
    }

    /// `result.execution_time = result.end_time - result.start_time` (every CPACT site
    /// sets `end_time` first).
    pub fn set_execution_time(&mut self) {
        self.execution_time = self.end_time.map(|end| num_sub(end, self.start_time));
    }

    /// The dataclass `__repr__`.
    #[must_use]
    pub fn repr(&self) -> String {
        let opt_s = |s: &Option<String>| s.as_deref().map_or_else(|| "None".to_owned(), str_repr);
        let opt_n = |n: Option<PyNum>| n.map_or_else(|| "None".to_owned(), num_repr);
        format!(
            "TaskResult(task_id={}, command={}, status={}, return_code={}, stdout={}, stderr={}, start_time={}, \
             end_time={}, execution_time={})",
            str_repr(&self.task_id),
            str_repr(&self.command),
            self.status.repr(),
            self.return_code.map_or_else(|| "None".to_owned(), |c| c.to_string()),
            opt_s(&self.stdout),
            opt_s(&self.stderr),
            num_repr(self.start_time),
            opt_n(self.end_time),
            opt_n(self.execution_time),
        )
    }
}

/// What `BackgroundTask.process` holds.
#[derive(Clone)]
pub enum TaskProcess {
    /// LocalConnection: the `subprocess.Popen`.
    Popen(Arc<dyn Popen>),
    /// SSHConnection: `self.ssh_client` at task start (may be `None`).
    SshClient(Option<Arc<dyn SshClient>>),
}

impl fmt::Debug for TaskProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Popen(p) => write!(f, "Popen(pid={})", p.pid()),
            Self::SshClient(c) => write!(f, "SshClient({})", if c.is_some() { "Some" } else { "None" }),
        }
    }
}

/// `class BackgroundTask`. Python reference: cpact/system_connections/constants.py:85
pub struct BackgroundTask {
    pub task_id: String,
    pub command: String,
    pub process: TaskProcess,
    /// `self.thread` (the worker; its default Python name is kept in `thread_name`).
    pub thread: Mutex<Option<JoinHandle<()>>>,
    pub thread_name: String,
    /// `time.time()` in `__init__`.
    pub start_time: f64,
    pub result_queue: PyQueue<TaskResult>,
    pub completed: PyEvent,
    pub terminated: Mutex<bool>,
    /// `self.channels = (stdin, stdout, stderr)` (SSH).
    pub channels: Mutex<Option<ExecStreams>>,
    /// PID of the remote shell (process-group leader) for SSH tasks, if known.
    pub remote_pid: Mutex<Option<i64>>,
    /// Dedicated escalated shell for privileged SSH background tasks.
    pub priv_shell: Mutex<Option<Arc<PrivilegedShell>>>,
}

impl fmt::Debug for BackgroundTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundTask")
            .field("task_id", &self.task_id)
            .field("command", &self.command)
            .field("process", &self.process)
            .finish_non_exhaustive()
    }
}

impl BackgroundTask {
    /// `BackgroundTask(task_id, command, process, thread)`; `start_time` is the caller's
    /// `time.time()` (taken inside `__init__` in Python).
    #[must_use]
    pub fn new(task_id: &str, command: &str, process: TaskProcess, thread_name: String, start_time: f64) -> Arc<Self> {
        Arc::new(Self {
            task_id: task_id.to_owned(),
            command: command.to_owned(),
            process,
            thread: Mutex::new(None),
            thread_name,
            start_time,
            result_queue: PyQueue::new(),
            completed: PyEvent::new(),
            terminated: Mutex::new(false),
            channels: Mutex::new(None),
            remote_pid: Mutex::new(None),
            priv_shell: Mutex::new(None),
        })
    }

    /// `task.terminated`.
    #[must_use]
    pub fn is_terminated(&self) -> bool {
        *lock(&self.terminated)
    }

    /// `task.terminated = value`.
    pub fn set_terminated(&self, value: bool) {
        *lock(&self.terminated) = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_forms() {
        assert_eq!(TaskStatus::Completed.to_string(), "TaskStatus.COMPLETED");
        assert_eq!(TaskStatus::Timeout.repr(), "<TaskStatus.TIMEOUT: 'timeout'>");
        assert_eq!(ExecutionMode::BackgroundWait.value(), "background_wait");
        assert_eq!(ExecutionMode::Synchronous.repr(), "<ExecutionMode.SYNCHRONOUS: 'synchronous'>");
    }

    #[test]
    fn task_result_repr() {
        let mut r = TaskResult::new("t1", "echo 'x'", TaskStatus::Running);
        assert_eq!(
            r.repr(),
            "TaskResult(task_id='t1', command=\"echo 'x'\", status=<TaskStatus.RUNNING: 'running'>, return_code=None, \
             stdout='', stderr='', start_time=0, end_time=None, execution_time=None)"
        );
        r.start_time = PyNum::Float(1.5);
        r.end_time = Some(PyNum::Float(3.0));
        r.set_execution_time();
        assert_eq!(r.execution_time, Some(PyNum::Float(1.5)));
    }
}
