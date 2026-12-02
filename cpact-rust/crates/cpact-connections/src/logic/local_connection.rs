// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/local_connection.py` (`LocalConnection`).
//!
//! Runs commands on the local machine through the `process` boundary
//! ([`crate::process::ProcessApi`]): synchronous commands write to temporary files,
//! background commands run on real `std::thread` workers (Python's
//! `threading.Thread(target=self._background_worker)`, named `Thread-N (_background_worker)`).
//!
//! Port notes:
//! * `platform.system().lower() == "windows"` is [`Boundaries::is_windows`].
//! * `execute_command(command, **kwargs)` is [`LocalConnection::execute`] (keyword binding,
//!   `TypeError` for an unexpected keyword); the typed entry point is
//!   [`LocalConnection::execute_command_with`]. `use_sudo` is accepted and ignored, as in
//!   Python (it is never evaluated).
//! * Python's `mode` can only be one of the three `ExecutionMode` members here, so the
//!   implicit `None` return for an unknown mode is unreachable; the API still returns
//!   `Option` because `wait_for_task` can.
//! * `self.connection = None` (set by `ConnectionInterface.__init__`) is never read by
//!   LocalConnection; it is not represented.
//! * `self.lock` + the two dicts it guards are [`LocalTasks`] behind one `Mutex`; every
//!   `with self.lock:` block is one guard scope (P10/P24). `del d[k]` keeps the order of
//!   the other keys → `IndexMap::shift_remove`.
//! * `os.makedirs`, `shutil.copy2`, `tempfile.mkdtemp`, `shutil.rmtree(ignore_errors=True)`
//!   and `os.path.exists` are `cpact_pyshim::{py_os, py_shutil, py_tempfile, py_os_path}`
//!   (CPython 3.11 `Lib/os.py`, `Lib/shutil.py`, `Lib/tempfile.py`, with CPython's error
//!   texts).
//! * `command` and `timeout` are the Python values the caller passed: a non-`str`
//!   command raises `AttributeError` at `command.strip()` (after `uuid4()`, outside any
//!   `try`); the timeout goes unconverted to `Popen.wait(timeout=...)` (whose deadline
//!   arithmetic the real process boundary reproduces, [`crate::process::cpython_wait_limit`];
//!   its `TypeError`/`OverflowError`/`ValueError` lands in `_execute_synchronous`'s
//!   `except Exception` after the child was spawned) and to `Event.wait(timeout)`
//!   ([`super::sys_api::PyEvent::wait_py`], inside `wait_for_task`'s `try`); f-strings print
//!   it with `str()` (`True`, exact `int` digits).
//! * Windows `Popen.communicate()` starts two `_readerthread` threads (stdout, stderr);
//!   their names advance Python's thread counter ([`thread_name`]), and a reader thread
//!   that dies decoding prints `threading.excepthook`'s text to `sys.stderr` (frames
//!   omitted, D11) while `communicate()` returns `None` for that stream.

use std::any::Any;
use std::fs::File;
use std::io::Read as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use cpact_pyshim::py_exception::{OsApi, PyException};
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_str;
use cpact_pyshim::py_sys;
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_pyshim::{py_fmt, py_ops, py_os, py_os_path, py_shutil, py_tempfile};
use indexmap::IndexMap;

use crate::process::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, OutputSpec, Popen, PopenArgs, PopenSpec, PyNum, RunSpec, Signal,
    StdinSpec, StreamName, WaitError,
};

use super::base_connection::{ConnectionInterface, ExecKwargs, ExecResult, TaskDetails};
use super::constants::{BackgroundTask, ExecutionMode, TaskProcess, TaskResult, TaskStatus, as_f64, num_value};
use super::shlex;
use super::sys_api::{Boundaries, lock, thread_name};

/// `_read_output_file(path, limit=50 * 1024 * 1024)`.
/// Python reference: cpact/system_connections/local_connection.py:331
pub const OUTPUT_FILE_LIMIT: u64 = 50 * 1024 * 1024;

/// `tempfile.mkdtemp(prefix="cpact_cmd_")`. Python reference: cpact/system_connections/local_connection.py:253
pub const TMP_PREFIX: &str = "cpact_cmd_";

// ---------------------------------------------------------------------------------------
// Python formatting helpers
// ---------------------------------------------------------------------------------------

/// `str(timeout)`, as the f-strings print it.
fn tstr(timeout: &PyValue) -> String {
    py_fmt::str(timeout)
}

/// `str(b)` of a bool.
fn py_bool(b: bool) -> &'static str {
    if b { "True" } else { "False" }
}

/// `sudo_password` when truthy (a non-empty string).
fn truthy(pw: Option<&str>) -> Option<&str> {
    pw.filter(|p| !p.is_empty())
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

fn opt_n(v: Option<PyNum>) -> PyValue {
    v.map_or(PyValue::None, num_value)
}

/// `RuntimeError: can't start new thread` (`Thread.start()` failing).
fn cant_start() -> String {
    "can't start new thread".to_owned()
}

/// `threading.excepthook` for a `Popen._readerthread` that died reading or decoding its
/// pipe: `Exception in thread <name>:` then the traceback (frames omitted, D11) on
/// `sys.stderr`.
fn print_reader_thread_error(name: &str, exc: &PyException) {
    let stderr = py_sys::stderr();
    let opts = py_sys::PrintOptions { file: Some(Arc::clone(&stderr)), flush: true, ..py_sys::PrintOptions::default() };
    // Python's threading falls back to sys.excepthook when the hook itself fails; the
    // capture streams cannot fail, so write errors are ignored.
    let _ = py_sys::print_with(&[&format!("Exception in thread {name}:")], &opts);
    let _ = py_sys::print_exception(exc, stderr.as_ref());
    let _ = stderr.flush();
}

// ---------------------------------------------------------------------------------------
// open(path, "wb")
// ---------------------------------------------------------------------------------------

/// `open(path, "wb")`.
fn open_wb(path: &str) -> Result<File, String> {
    File::create(path).map_err(|e| PyException::from_io(&e, Some(path), OsApi::Crt).message)
}

// ---------------------------------------------------------------------------------------
// LocalConnection
// ---------------------------------------------------------------------------------------

/// `self.background_tasks` / `self.completed_tasks`, guarded by `self.lock`.
#[derive(Debug, Default)]
pub struct LocalTasks {
    pub background_tasks: IndexMap<String, Arc<BackgroundTask>>,
    pub completed_tasks: IndexMap<String, TaskResult>,
}

/// `class LocalConnection(ConnectionInterface)`.
/// Python reference: cpact/system_connections/local_connection.py:58
pub struct LocalConnection {
    /// `self.config` (whatever the caller passed; the factory passes `config.get(name, {})`).
    pub config: PyValue,
    logger: Logger,
    b: Boundaries,
    /// This object (worker threads hold an `Arc`, as Python's bound-method targets do).
    me: Weak<LocalConnection>,
    /// `self.lock` + the dicts it guards.
    tasks: Mutex<LocalTasks>,
    /// `self.is_windows`.
    is_windows: bool,
}

impl std::fmt::Debug for LocalConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalConnection").field("is_windows", &self.is_windows).finish_non_exhaustive()
    }
}

/// The `subprocess.Popen` a LocalConnection task holds (always `Popen`; the SSH variant
/// cannot occur here).
fn task_popen(bt: &BackgroundTask) -> Option<&Arc<dyn Popen>> {
    match &bt.process {
        TaskProcess::Popen(p) => Some(p),
        TaskProcess::SshClient(_) => None,
    }
}

impl LocalConnection {
    /// `LocalConnection(config)`. Python reference: cpact/system_connections/local_connection.py:59
    ///
    /// # Errors
    /// `TestLogger()` initialization failures (`ConnectionInterface.__init__`).
    pub fn new(config: &PyValue, b: &Boundaries) -> Result<Arc<Self>, PyException> {
        let logger = cpact_utils::logger_utils::TestLogger::instance()?.get_logger();
        Ok(Arc::new_cyclic(|me| Self {
            config: config.clone(),
            logger,
            b: b.clone(),
            me: me.clone(),
            tasks: Mutex::new(LocalTasks::default()),
            is_windows: b.is_windows,
        }))
    }

    /// The `LocalConnection` behind a connection object, if it is one
    /// (`isinstance(connection, LocalConnection)`).
    #[must_use]
    pub fn from_dyn(conn: &dyn ConnectionInterface) -> Option<&LocalConnection> {
        conn.as_any().downcast_ref::<LocalConnection>()
    }

    /// `self.is_windows`.
    #[must_use]
    pub fn is_windows(&self) -> bool {
        self.is_windows
    }

    /// `self.logger`.
    #[must_use]
    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    /// `with self.lock:` (the task dicts).
    pub fn tasks(&self) -> MutexGuard<'_, LocalTasks> {
        lock(&self.tasks)
    }

    fn now(&self) -> f64 {
        self.b.sys.time()
    }

    /// `connect()`: `super().connect()`, the abstract base method's `None`.
    /// Python reference: cpact/system_connections/local_connection.py:66
    #[must_use]
    pub fn connect(&self) -> Option<bool> {
        None
    }

    /// `download_file(remote_path, local_path)` (a local copy).
    /// Python reference: cpact/system_connections/local_connection.py:69
    #[must_use]
    pub fn download_file(&self, remote_path: &str, local_path: &str) -> bool {
        if !py_os_path::exists(remote_path) {
            // Python reference: cpact/system_connections/local_connection.py:72
            self.logger.error(format!("Remote file {remote_path} does not exist."));
            return false;
        }
        match py_os::makedirs(&py_os_path::dirname(local_path), true).and_then(|()| py_shutil::copy2(remote_path, local_path)) {
            Ok(_) => true,
            Err(e) => {
                // Python reference: cpact/system_connections/local_connection.py:80
                self.logger.error(format!("Failed to download file: {e}"));
                false
            }
        }
    }

    /// `upload_file(local_path, remote_path)` (a local copy).
    /// Python reference: cpact/system_connections/local_connection.py:83
    #[must_use]
    pub fn upload_file(&self, local_path: &str, remote_path: &str) -> bool {
        if !py_os_path::exists(local_path) {
            // Python reference: cpact/system_connections/local_connection.py:86
            self.logger.error(format!("Local file {local_path} does not exist."));
            return false;
        }
        match py_os::makedirs(&py_os_path::dirname(remote_path), true).and_then(|()| py_shutil::copy2(local_path, remote_path)) {
            Ok(_) => true,
            Err(e) => {
                // Python reference: cpact/system_connections/local_connection.py:94
                self.logger.error(format!("Failed to upload file: {e}"));
                false
            }
        }
    }

    /// `disconnect()`: nothing to do. Python reference: cpact/system_connections/local_connection.py:97
    pub fn disconnect(&self) {}

    /// `is_connected()`: always `True`. Python reference: cpact/system_connections/local_connection.py:102
    #[must_use]
    pub fn is_connected(&self) -> bool {
        true
    }

    /// `_prepare_command(command, is_sudo, sudo_password, shell)` → `(args, use_shell)`.
    /// Python reference: cpact/system_connections/local_connection.py:107
    ///
    /// # Errors
    /// `shlex.split`'s `ValueError` (POSIX, `shell=False`).
    pub fn prepare_command(
        &self,
        command: &str,
        is_sudo: bool,
        sudo_password: Option<&str>,
        shell: bool,
    ) -> Result<(PopenArgs, bool), PyException> {
        if self.is_windows {
            if is_sudo {
                // Python reference: cpact/system_connections/local_connection.py:124
                self.logger.warning("Sudo commands are not supported on Windows. Running as regular command.");
            }
            if shell && (command.contains("&&") || command.contains("||") || command.contains('|')) {
                // Explicit cmd.exe invocation for complex shell operations.
                // Python reference: cpact/system_connections/local_connection.py:130
                return Ok((PopenArgs::Str(format!("cmd /c \"{command}\"")), false));
            }
            return Ok((PopenArgs::Str(command.to_owned()), false));
        }
        // Unix/Linux handling
        if is_sudo && truthy(sudo_password).is_some() {
            if !shell {
                // Python reference: cpact/system_connections/local_connection.py:137
                let mut argv = vec!["sudo".to_owned(), "-S".to_owned(), "--".to_owned()];
                argv.extend(shlex::split(command)?);
                return Ok((PopenArgs::List(argv), false));
            }
            // Python reference: cpact/system_connections/local_connection.py:140
            return Ok((PopenArgs::Str(format!("sudo -S {command}")), true));
        }
        if !shell {
            return Ok((PopenArgs::List(shlex::split(command)?), false));
        }
        Ok((PopenArgs::Str(command.to_owned()), true))
    }

    /// `execute_command(command, **kwargs)` for a `str` command
    /// ([`Self::execute_py`]).
    ///
    /// # Errors
    /// As [`Self::execute_py`].
    pub fn execute(&self, command: &str, kwargs: &ExecKwargs) -> Result<Option<TaskResult>, PyException> {
        self.execute_py(&PyValue::Str(command.to_owned()), kwargs)
    }

    /// `execute_command(command, **kwargs)`: Python's keyword binding, then
    /// [`Self::execute_command_with`].
    ///
    /// # Errors
    /// `TypeError` for a keyword LocalConnection does not accept; as
    /// [`Self::execute_command_with`].
    pub fn execute_py(&self, command: &PyValue, kwargs: &ExecKwargs) -> Result<Option<TaskResult>, PyException> {
        kwargs.reject_unexpected("LocalConnection", &["mode", "sudo_password", "timeout", "wait", "shell", "use_sudo"])?;
        let sudo_password = kwargs.sudo_password.clone().flatten();
        self.execute_command_with(
            command,
            kwargs.mode.unwrap_or(ExecutionMode::Synchronous),
            sudo_password.as_deref(),
            kwargs.timeout.as_ref().unwrap_or(&PyValue::None),
            kwargs.wait.unwrap_or(false),
            kwargs.shell.unwrap_or(true),
        )
    }

    /// `execute_command(command, mode, sudo_password, timeout, wait, shell, use_sudo)`
    /// (`use_sudo` is ignored by Python, so it is not a parameter).
    /// Python reference: cpact/system_connections/local_connection.py:147
    ///
    /// * `Synchronous`: the finished `TaskResult` (FAILED/TIMEOUT included).
    /// * `Background`: a RUNNING `TaskResult` for the task id; with `wait` and a
    ///   `timeout`, `wait_for_task(task_id, timeout)` instead.
    /// * `BackgroundWait`: `wait_for_task(task_id, timeout)`.
    ///
    /// # Errors
    /// `AttributeError` for a non-`str` command (`command.strip()`), `shlex.split`'s
    /// `ValueError` (POSIX, `shell=False`) and `tempfile.mkdtemp`'s `OSError` (synchronous
    /// mode), which Python lets escape.
    pub fn execute_command_with(
        &self,
        command: &PyValue,
        mode: ExecutionMode,
        sudo_password: Option<&str>,
        timeout: &PyValue,
        wait: bool,
        shell: bool,
    ) -> Result<Option<TaskResult>, PyException> {
        let task_id = self.b.sys.uuid4();

        // Process command and determine if it needs sudo
        // Python reference: cpact/system_connections/local_connection.py:179
        let PyValue::Str(command) = command else {
            return Err(py_ops::attribute_error(command, "strip"));
        };
        let is_sudo_command = py_str::strip(command).starts_with("sudo");
        let actual_command = if is_sudo_command && truthy(sudo_password).is_some() {
            // Remove 'sudo' from command (`command[4:].strip()`, code points)
            let rest: String = command.chars().skip(4).collect();
            py_str::strip(&rest).to_owned()
        } else {
            command.to_owned()
        };

        // Prepare command for the current OS
        let (prepared_command, use_shell) =
            self.prepare_command(&actual_command, is_sudo_command, sudo_password, shell)?;
        // Python reference: cpact/system_connections/local_connection.py:190
        self.logger.debug(format!(
            "Prepared command: {prepared_command}, use_shell: {}, timeout: {}",
            py_bool(use_shell),
            tstr(timeout)
        ));

        match mode {
            ExecutionMode::Synchronous => Ok(Some(self.execute_synchronous(
                &task_id,
                &prepared_command,
                timeout,
                use_shell,
                is_sudo_command,
                sudo_password,
            )?)),
            ExecutionMode::Background => {
                self.execute_background(&task_id, &prepared_command, use_shell, is_sudo_command, sudo_password);
                if wait && !matches!(timeout, PyValue::None) {
                    // Wait for the specified timeout, then return result
                    return Ok(self.wait_for_task(&task_id, timeout));
                }
                // Return task_id for tracking
                let mut r = TaskResult::new(&task_id, command.as_str(), TaskStatus::Running);
                r.start_time = PyNum::Float(self.now());
                Ok(Some(r))
            }
            ExecutionMode::BackgroundWait => {
                self.execute_background(&task_id, &prepared_command, use_shell, is_sudo_command, sudo_password);
                // Always wait for completion in this mode
                Ok(self.wait_for_task(&task_id, timeout))
            }
        }
    }

    /// `_execute_synchronous(task_id, command, timeout, shell, is_sudo, sudo_password)`.
    /// Python reference: cpact/system_connections/local_connection.py:227
    ///
    /// # Errors
    /// `tempfile.mkdtemp`'s `OSError` (outside Python's `try`).
    pub fn execute_synchronous(
        &self,
        task_id: &str,
        command: &PopenArgs,
        timeout: &PyValue,
        shell: bool,
        is_sudo: bool,
        sudo_password: Option<&str>,
    ) -> Result<TaskResult, PyException> {
        let start_time = self.now();
        let mut result = TaskResult::new(task_id, command.to_string(), TaskStatus::Running);
        result.start_time = PyNum::Float(start_time);

        // Python reference: cpact/system_connections/local_connection.py:253
        let tmp_dir = py_tempfile::mkdtemp(TMP_PREFIX, None)?;
        let stdout_path = py_os_path::join(&tmp_dir, &["stdout.log"]);
        let stderr_path = py_os_path::join(&tmp_dir, &["stderr.log"]);
        let mut process: Option<Arc<dyn Popen>> = None;

        let outcome = self.synchronous_body(
            &mut result,
            &mut process,
            command,
            timeout,
            shell,
            is_sudo,
            sudo_password,
            (&stdout_path, &stderr_path),
        );
        if let Err(e) = outcome {
            // Python reference: cpact/system_connections/local_connection.py:316
            self.logger.error(format!("Failed to execute command {command}: {e}"));
            if let Some(p) = &process {
                self.kill_process_tree(p.as_ref());
            }
            result.status = TaskStatus::Failed;
            result.stderr = Some(e);
            result.return_code = Some(-1);
        }
        // `finally: shutil.rmtree(tmp_dir, ignore_errors=True)`
        // Python reference: cpact/system_connections/local_connection.py:323
        py_shutil::rmtree_ignore_errors(&tmp_dir);

        result.end_time = Some(PyNum::Float(self.now()));
        result.set_execution_time();
        Ok(result)
    }

    /// The `try:` block of `_execute_synchronous`; `Err` is `str(e)` of the exception the
    /// `except Exception` clause catches.
    #[expect(clippy::too_many_arguments, reason = "mirrors the Python locals the try block uses")]
    fn synchronous_body(
        &self,
        result: &mut TaskResult,
        process_slot: &mut Option<Arc<dyn Popen>>,
        command: &PopenArgs,
        timeout: &PyValue,
        shell: bool,
        is_sudo: bool,
        sudo_password: Option<&str>,
        (stdout_path, stderr_path): (&str, &str),
    ) -> Result<(), String> {
        let out_f = open_wb(stdout_path)?;
        let err_f = open_wb(stderr_path)?;
        // Keep stdin open so the sudo password can be injected (POSIX sudo only); never
        // inherit the parent's stdin otherwise.
        let password = truthy(sudo_password).filter(|_| is_sudo && !self.is_windows);
        let spec = PopenSpec {
            args: command.clone(),
            shell,
            stdin: if password.is_some() { StdinSpec::Pipe } else { StdinSpec::DevNull },
            stdout: OutputSpec::File { path: PathBuf::from(stdout_path), file: out_f },
            stderr: OutputSpec::File { path: PathBuf::from(stderr_path), file: err_f },
            text: password.is_some(),
            // Own process group, so the whole tree can be killed later.
            creationflags: if self.is_windows { CREATE_NEW_PROCESS_GROUP } else { 0 },
            start_new_session: !self.is_windows,
        };
        // Python reference: cpact/system_connections/local_connection.py:281
        let process = self.b.process.popen(spec).map_err(|e| e.to_string())?;
        *process_slot = Some(Arc::clone(&process));

        if let Some(pw) = password
            && process.has_stdin()
        {
            // `try: write; flush` / `finally: close` (the `finally` error wins).
            let written = process.stdin_write(&format!("{pw}\n"));
            let closed = process.stdin_close();
            closed.map_err(|e| e.to_string())?;
            written.map_err(|e| e.to_string())?;
        }

        // Python reference: cpact/system_connections/local_connection.py:291
        match process.wait(timeout) {
            Ok(rc) => {
                result.return_code = Some(rc);
                result.status = if rc == 0 { TaskStatus::Completed } else { TaskStatus::Failed };
            }
            // Not `subprocess.TimeoutExpired`: the outer `except Exception` handles it.
            Err(WaitError::Py(e)) => return Err(e.message),
            Err(WaitError::Timeout { .. }) => {
                // Python reference: cpact/system_connections/local_connection.py:298
                self.logger.error(format!(
                    "Command timed out after {}s, killing process tree: {command}",
                    tstr(timeout)
                ));
                self.kill_process_tree(process.as_ref());
                result.status = TaskStatus::Timeout;
                result.return_code = Some(-1);
            }
        }

        result.stdout = Some(Self::read_output_file(stdout_path, OUTPUT_FILE_LIMIT));
        let stderr = Self::read_output_file(stderr_path, OUTPUT_FILE_LIMIT);
        result.stderr = Some(if result.status == TaskStatus::Timeout {
            // Python reference: cpact/system_connections/local_connection.py:311
            py_str::strip(&format!(
                "{stderr}\n[cpact] Command exceeded the step 'duration' of {}s and its process tree was terminated.",
                tstr(timeout)
            ))
            .to_owned()
        } else {
            stderr
        });
        Ok(())
    }

    /// `_read_output_file(path, limit)`: at most `limit` bytes, decoded as UTF-8 with
    /// `errors="replace"`; `""` on `OSError`.
    /// Python reference: cpact/system_connections/local_connection.py:331
    #[must_use]
    pub fn read_output_file(path: &str, limit: u64) -> String {
        let Ok(f) = File::open(path) else {
            return String::new();
        };
        let mut data = Vec::new();
        if f.take(limit).read_to_end(&mut data).is_err() {
            return String::new();
        }
        // CPython's "replace" handler and `from_utf8_lossy` both substitute one U+FFFD per
        // maximal invalid subpart (checked against the oracle).
        String::from_utf8_lossy(&data).into_owned()
    }

    /// `_kill_process_tree(process)`: the process and every process it spawned.
    /// Python reference: cpact/system_connections/local_connection.py:340
    pub fn kill_process_tree(&self, process: &dyn Popen) {
        if process.poll().is_some() {
            return;
        }
        let pid = process.pid();

        let killed: Result<(), String> = if self.is_windows {
            // Python reference: cpact/system_connections/local_connection.py:352
            self.b
                .process
                .run(RunSpec {
                    args: PopenArgs::List(vec![
                        "taskkill".to_owned(),
                        "/F".to_owned(),
                        "/T".to_owned(),
                        "/PID".to_owned(),
                        pid.to_string(),
                    ]),
                    stdout: OutputSpec::DevNull,
                    stderr: OutputSpec::DevNull,
                    timeout: Some(PyNum::Int(30)),
                })
                .map(|_| ())
                .map_err(|e| e.to_string())
        } else {
            // Python reference: cpact/system_connections/local_connection.py:360
            match self.b.process.getpgid(pid) {
                // Never signal our own group: that would kill CPACT itself.
                Ok(pgid) if pgid != self.b.process.getpgrp() => {
                    // Python reference: cpact/system_connections/local_connection.py:363
                    self.b.process.killpg(pgid, Signal::Kill).map_err(|e| e.to_string())
                }
                Ok(_) => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        };
        if let Err(e) = killed {
            // Python reference: cpact/system_connections/local_connection.py:365
            self.logger.warning(format!("Process tree kill failed for pid {pid}: {e}"));
        }

        // Make sure the direct child is gone and reaped either way.
        // `except Exception: pass`
        let _ = process.kill();
        if process.wait(&PyValue::Int(10)).is_err() {
            // Python reference: cpact/system_connections/local_connection.py:375
            self.logger.warning(format!("Process {pid} did not exit after kill"));
        }
    }

    /// `_execute_background(task_id, command, shell, is_sudo, sudo_password)`.
    /// Python reference: cpact/system_connections/local_connection.py:377
    fn execute_background(
        &self,
        task_id: &str,
        command: &PopenArgs,
        shell: bool,
        is_sudo: bool,
        sudo_password: Option<&str>,
    ) {
        if let Err(e) = self.start_background(task_id, command, shell, is_sudo, sudo_password) {
            // Python reference: cpact/system_connections/local_connection.py:432
            self.logger.error(format!("Failed to start background task {task_id}: {e}"));
            let mut result = TaskResult::new(task_id, command.to_string(), TaskStatus::Failed);
            result.stderr = Some(e);
            result.return_code = Some(-1);
            result.start_time = PyNum::Float(self.now());
            lock(&self.tasks).completed_tasks.insert(task_id.to_owned(), result);
        }
    }

    /// The `try:` block of `_execute_background`; `Err` is `str(e)`.
    fn start_background(
        &self,
        task_id: &str,
        command: &PopenArgs,
        shell: bool,
        is_sudo: bool,
        sudo_password: Option<&str>,
    ) -> Result<(), String> {
        let password = truthy(sudo_password).filter(|_| is_sudo && !self.is_windows).map(str::to_owned);
        // Python reference: cpact/system_connections/local_connection.py:396 (sudo), 407 (regular)
        let spec = PopenSpec {
            args: command.clone(),
            shell,
            stdin: if password.is_some() { StdinSpec::Pipe } else { StdinSpec::DevNull },
            stdout: OutputSpec::Pipe,
            stderr: OutputSpec::Pipe,
            text: true,
            // Own process group/session, so _kill_process_tree() can stop the whole tree.
            creationflags: if self.is_windows { CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP } else { 0 },
            start_new_session: !self.is_windows,
        };
        let process = self.b.process.popen(spec).map_err(|e| e.to_string())?;

        // Python reference: cpact/system_connections/local_connection.py:417
        let name = thread_name("_background_worker");
        let command_str = command.to_string();
        let background_task = BackgroundTask::new(
            task_id,
            &command_str,
            TaskProcess::Popen(Arc::clone(&process)),
            name.clone(),
            self.now(),
        );

        lock(&self.tasks).background_tasks.insert(task_id.to_owned(), Arc::clone(&background_task));

        // Python reference: cpact/system_connections/local_connection.py:428
        let me = self.me.upgrade().ok_or_else(cant_start)?;
        let tid = task_id.to_owned();
        let handle = std::thread::Builder::new()
            .name(name)
            .spawn(move || me.background_worker(&tid, &command_str, &process, password.as_deref()))
            .map_err(|_| cant_start())?;
        *lock(&background_task.thread) = Some(handle);
        // Python reference: cpact/system_connections/local_connection.py:429
        self.logger.info(format!("Started background task {task_id}: {command}"));
        Ok(())
    }

    /// `_background_worker(task_id, command, process, is_sudo, sudo_password)`;
    /// `sudo_password` is `Some` only for a POSIX sudo command (stdin is a pipe).
    /// Python reference: cpact/system_connections/local_connection.py:444
    fn background_worker(&self, task_id: &str, command: &str, process: &Arc<dyn Popen>, sudo_password: Option<&str>) {
        let start_time = self.now();

        // Windows `communicate()` reads each pipe on its own `_readerthread` (stdout first).
        let reader_names =
            self.is_windows.then(|| (thread_name("_readerthread"), thread_name("_readerthread")));
        let communicated = match sudo_password {
            // For sudo commands on Unix/Linux, send password via stdin
            // Python reference: cpact/system_connections/local_connection.py:458
            Some(pw) => process.communicate(Some(&format!("{pw}\n"))),
            // For regular commands or Windows
            // Python reference: cpact/system_connections/local_connection.py:461
            None => process.communicate(None),
        };

        let mut result = match communicated {
            Ok(c) => {
                if let Some((out_name, err_name)) = &reader_names {
                    for failure in &c.reader_thread_errors {
                        let name = match failure.stream {
                            StreamName::Stdout => out_name,
                            StreamName::Stderr => err_name,
                        };
                        print_reader_thread_error(name, &failure.error);
                    }
                }
                let rc = process.returncode();
                let status = if rc == Some(0) { TaskStatus::Completed } else { TaskStatus::Failed };
                let mut r = TaskResult::new(task_id, command, status);
                r.return_code = rc;
                r.stdout = c.stdout;
                r.stderr = c.stderr;
                r
            }
            Err(e) => {
                let mut r = TaskResult::new(task_id, command, TaskStatus::Failed);
                r.return_code = Some(-1);
                r.stderr = Some(e.to_string());
                r
            }
        };
        result.start_time = PyNum::Float(start_time);
        result.end_time = Some(PyNum::Float(self.now()));
        result.set_execution_time();

        // Move task to completed tasks
        {
            let mut t = lock(&self.tasks);
            if let Some(bt) = t.background_tasks.get(task_id).cloned() {
                bt.result_queue.put(result.clone());
                bt.completed.set();
                t.background_tasks.shift_remove(task_id);
                t.completed_tasks.insert(task_id.to_owned(), result.clone());
            }
        }

        // Python reference: cpact/system_connections/local_connection.py:500
        self.logger.info(format!("Background task {task_id} completed with status: {}", result.status));
    }

    /// `wait_for_task(task_id, timeout=None)`: the result; on timeout the process tree is
    /// killed and a TIMEOUT result returned; `None` when the task is unknown.
    /// Python reference: cpact/system_connections/local_connection.py:504
    #[must_use]
    pub fn wait_for_task(&self, task_id: &str, timeout: &PyValue) -> Option<TaskResult> {
        match self.wait_for_task_body(task_id, timeout) {
            Ok(r) => r,
            Err(e) => {
                // Python reference: cpact/system_connections/local_connection.py:583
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
                // Python reference: cpact/system_connections/local_connection.py:528
                self.logger.warning(format!("Task {task_id} not found"));
                return Ok(None);
            };
            Arc::clone(bt)
        };

        // Wait for completion outside the lock
        if background_task.completed.wait_py(timeout)? {
            return Ok(match background_task.result_queue.get_nowait() {
                Some(r) => Some(r),
                // `queue.Empty`: check completed tasks again
                None => lock(&self.tasks).completed_tasks.get(task_id).cloned(),
            });
        }

        // Timed out: stop the process tree and keep whatever output it produced.
        // Python reference: cpact/system_connections/local_connection.py:544
        self.logger.error(format!("Background task {task_id} exceeded {}s, killing process tree", tstr(timeout)));
        if let Some(p) = task_popen(&background_task) {
            self.kill_process_tree(p.as_ref());
        }
        background_task.completed.wait(Some(15.0))?;
        {
            let mut t = lock(&self.tasks);
            // The stored result object is updated in place, as in Python.
            if let Some(result) = t.completed_tasks.get_mut(task_id) {
                result.status = TaskStatus::Timeout;
                result.return_code = Some(-1);
                // Python reference: cpact/system_connections/local_connection.py:555
                let stderr = format!(
                    "{}\n[cpact] Task exceeded {}s and its process tree was terminated.",
                    result.stderr.as_deref().unwrap_or(""),
                    tstr(timeout)
                );
                result.stderr = Some(py_str::strip(&stderr).to_owned());
                return Ok(Some(result.clone()));
            }
        }
        if let Some(r) = background_task.result_queue.get_nowait() {
            return Ok(Some(r));
        }
        let mut t = lock(&self.tasks);
        if let Some(r) = t.completed_tasks.get(task_id) {
            return Ok(Some(r.clone()));
        }
        // Worker never finished: record a timeout result and stop tracking it.
        t.background_tasks.shift_remove(task_id);
        let mut result = TaskResult::new(task_id, background_task.command.clone(), TaskStatus::Timeout);
        result.return_code = Some(-1);
        result.stdout = Some(String::new());
        // Python reference: cpact/system_connections/local_connection.py:574
        result.stderr = Some(format!("Task timed out after {} seconds", tstr(timeout)));
        result.start_time = PyNum::Float(background_task.start_time);
        result.end_time = Some(PyNum::Float(self.now()));
        result.set_execution_time();
        t.completed_tasks.insert(task_id.to_owned(), result.clone());
        Ok(Some(result))
    }

    /// `wait_for_all_tasks(timeout=None)`. Python reference: cpact/system_connections/local_connection.py:600
    #[must_use]
    pub fn wait_for_all_tasks(&self, timeout: Option<PyNum>) -> IndexMap<String, TaskResult> {
        let start_time = self.now();
        let mut results: IndexMap<String, TaskResult> = IndexMap::new();

        // Get snapshot of current background tasks
        let task_ids: Vec<String> = {
            let t = lock(&self.tasks);
            let ids = t.background_tasks.keys().cloned().collect();
            // Also include already completed tasks
            results.extend(t.completed_tasks.iter().map(|(id, r)| (id.clone(), r.clone())));
            ids
        };

        for task_id in task_ids {
            let mut remaining_timeout = PyValue::None;
            if let Some(t) = timeout {
                let elapsed = self.now() - start_time;
                // `max(0, timeout - elapsed)` (a float; NaN → 0); `<= 0` breaks.
                let remaining = as_f64(t) - elapsed;
                if remaining.is_nan() || remaining <= 0.0 {
                    break;
                }
                remaining_timeout = PyValue::Float(remaining);
            }

            // `if result:` (a TaskResult is always truthy)
            if let Some(result) = self.wait_for_task(&task_id, &remaining_timeout) {
                results.insert(task_id, result);
            }
        }
        results
    }

    /// The details dict of a completed task (key order as Python's literal).
    fn completed_details(task_id: &str, result: &TaskResult) -> PyDict {
        let mut d = PyDict::new();
        d.insert(k("task_id"), s(task_id));
        d.insert(k("command"), s(&result.command));
        d.insert(k("status"), s(result.status.value()));
        d.insert(k("return_code"), result.return_code.map_or(PyValue::None, PyValue::Int));
        d.insert(k("stdout"), opt_s(result.stdout.as_ref()));
        d.insert(k("stderr"), opt_s(result.stderr.as_ref()));
        d.insert(k("start_time"), num_value(result.start_time));
        d.insert(k("end_time"), opt_n(result.end_time));
        d.insert(k("execution_time"), opt_n(result.execution_time));
        d.insert(k("is_running"), PyValue::Bool(false));
        d.insert(k("has_result"), PyValue::Bool(true));
        d
    }

    /// `get_task_result_and_details(task_id)`: details dict, or `None` when unknown.
    /// Python reference: cpact/system_connections/local_connection.py:635
    #[must_use]
    pub fn get_task_result_and_details(&self, task_id: &str) -> Option<PyDict> {
        let t = lock(&self.tasks);
        // Check completed tasks first
        if let Some(result) = t.completed_tasks.get(task_id) {
            return Some(Self::completed_details(task_id, result));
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

    /// `wait_for_task_with_details(task_id, timeout=None, wait=True)`: with `wait=False`
    /// the details dict (or `None`); else `(stdout, stderr, return_code, status_value)`.
    /// Python reference: cpact/system_connections/local_connection.py:687
    #[must_use]
    pub fn wait_for_task_with_details(&self, task_id: &str, timeout: &PyValue, wait: bool) -> TaskDetails {
        if !wait {
            return TaskDetails::Details(self.get_task_result_and_details(task_id));
        }

        // Wait for task completion
        let Some(result) = self.wait_for_task(task_id, timeout) else {
            // Task didn't complete within timeout: Python fetches the details and marks a
            // local copy (`details["timeout_exceeded"] = True`), which is then dropped.
            let _details = self.get_task_result_and_details(task_id);
            return TaskDetails::Tuple {
                stdout: Some(String::new()),
                // Python reference: cpact/system_connections/local_connection.py:716
                stderr: Some(format!("Task {task_id} returned None result")),
                return_code: Some(-1),
                status: "error".to_owned(),
            };
        };

        // Return result as tuple
        TaskDetails::Tuple {
            stdout: result.stdout,
            stderr: result.stderr,
            return_code: result.return_code,
            status: result.status.value().to_owned(),
        }
    }

    /// `get_all_tasks()`: task id → details dict (running tasks first).
    /// Python reference: cpact/system_connections/local_connection.py:724
    ///
    /// Python wraps the body in `except Exception` (log `Error getting all tasks: {e}`);
    /// nothing in it can raise, so that branch is unreachable.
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
            all_tasks.insert(k(task_id), PyValue::Dict(Self::completed_details(task_id, result)));
        }
        all_tasks
    }

    /// `terminate_task(task_id)`: `True` once the task is stopped and recorded as
    /// TERMINATED; `False` when unknown/finished or when stopping it failed.
    /// Python reference: cpact/system_connections/local_connection.py:762
    #[must_use]
    pub fn terminate_task(&self, task_id: &str) -> bool {
        let background_task = {
            let t = lock(&self.tasks);
            let Some(bt) = t.background_tasks.get(task_id) else {
                // Python reference: cpact/system_connections/local_connection.py:778
                self.logger.warning(format!("Task {task_id} not found or already completed"));
                return false;
            };
            Arc::clone(bt)
        };

        match self.terminate_body(task_id, &background_task) {
            Ok(()) => {
                // Python reference: cpact/system_connections/local_connection.py:811
                self.logger.info(format!("Terminated task {task_id}"));
                true
            }
            Err(e) => {
                // Python reference: cpact/system_connections/local_connection.py:815
                self.logger.error(format!("Failed to terminate task {task_id}: {e}"));

                // Even if termination failed, create a terminated result. (Python's
                // `except Exception as cleanup_error` around this is unreachable.)
                let mut result = TaskResult::new(task_id, background_task.command.clone(), TaskStatus::Terminated);
                result.return_code = Some(-1);
                result.start_time = PyNum::Float(background_task.start_time);
                result.end_time = Some(PyNum::Float(self.now()));
                result.stdout = Some(String::new());
                // Python reference: cpact/system_connections/local_connection.py:827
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

    /// The `try:` block of `terminate_task`; `Err` is `str(e)`.
    fn terminate_body(&self, task_id: &str, background_task: &BackgroundTask) -> Result<(), String> {
        let process = task_popen(background_task);
        if let Some(p) = process {
            self.kill_process_tree(p.as_ref());
        }
        // Give it a moment to terminate gracefully
        // Python reference: cpact/system_connections/local_connection.py:788
        self.b.sys.sleep(0.1).map_err(|e| e.to_string())?;

        if let Some(p) = process
            && p.poll().is_none()
        {
            // Force kill if still running
            // Python reference: cpact/system_connections/local_connection.py:792
            p.kill().map_err(|e| e.to_string())?;
        }

        // Create termination result
        let mut result = TaskResult::new(task_id, background_task.command.clone(), TaskStatus::Terminated);
        result.return_code = Some(-1);
        result.start_time = PyNum::Float(background_task.start_time);
        result.end_time = Some(PyNum::Float(self.now()));
        // Python reference: cpact/system_connections/local_connection.py:802
        result.stderr = Some("Task was terminated".to_owned());
        result.set_execution_time();

        let mut t = lock(&self.tasks);
        t.background_tasks.shift_remove(task_id);
        t.completed_tasks.insert(task_id.to_owned(), result);
        Ok(())
    }

    /// `terminate_all_tasks()`: ids of the tasks terminated.
    /// Python reference: cpact/system_connections/local_connection.py:844
    #[must_use]
    pub fn terminate_all_tasks(&self) -> Vec<String> {
        let task_ids: Vec<String> = lock(&self.tasks).background_tasks.keys().cloned().collect();
        task_ids.into_iter().filter(|task_id| self.terminate_task(task_id)).collect()
    }

    /// `get_task_output(task_id)`. Python reference: cpact/system_connections/local_connection.py:861
    #[must_use]
    pub fn get_task_output(&self, task_id: &str) -> Option<TaskResult> {
        lock(&self.tasks).completed_tasks.get(task_id).cloned()
    }

    /// `close_task(task_id)`: drop a completed task. Python reference: cpact/system_connections/local_connection.py:878
    #[must_use]
    pub fn close_task(&self, task_id: &str) -> bool {
        let mut t = lock(&self.tasks);
        if t.completed_tasks.shift_remove(task_id).is_some() {
            // Logged while holding the lock, as in Python.
            // Python reference: cpact/system_connections/local_connection.py:891
            self.logger.info(format!("Closed task {task_id}"));
            return true;
        }
        false
    }

    /// `close_all_completed_tasks()`: ids of the completed tasks dropped.
    /// Python reference: cpact/system_connections/local_connection.py:895
    #[must_use]
    pub fn close_all_completed_tasks(&self) -> Vec<String> {
        let closed_task_ids: Vec<String> = {
            let mut t = lock(&self.tasks);
            let ids = t.completed_tasks.keys().cloned().collect();
            t.completed_tasks.clear();
            ids
        };
        // Python reference: cpact/system_connections/local_connection.py:906
        self.logger.info(format!("Closed {} completed tasks", closed_task_ids.len()));
        closed_task_ids
    }

    /// `cleanup_task(task_id)` (compatibility): `close_task`.
    /// Python reference: cpact/system_connections/local_connection.py:909
    #[must_use]
    pub fn cleanup_task(&self, task_id: &str) -> bool {
        self.close_task(task_id)
    }

    /// `cleanup_all_tasks()` (compatibility): terminate running tasks, drop completed ones;
    /// the number of both. Python reference: cpact/system_connections/local_connection.py:919
    #[must_use]
    pub fn cleanup_all_tasks(&self) -> i64 {
        let terminated = self.terminate_all_tasks();
        let closed = self.close_all_completed_tasks();
        i64::try_from(terminated.len().saturating_add(closed.len())).unwrap_or(i64::MAX)
    }
}

impl ConnectionInterface for LocalConnection {
    fn class_name(&self) -> &'static str {
        "LocalConnection"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn logger(&self) -> &Logger {
        &self.logger
    }

    fn connect(&self) -> Result<Option<bool>, PyException> {
        Ok(LocalConnection::connect(self))
    }

    fn execute_command(&self, command: &PyValue, kwargs: &ExecKwargs) -> Result<ExecResult, PyException> {
        Ok(match self.execute_py(command, kwargs)? {
            Some(r) => ExecResult::Task(r),
            None => ExecResult::None,
        })
    }

    fn disconnect(&self) -> Result<(), PyException> {
        LocalConnection::disconnect(self);
        Ok(())
    }

    fn is_connected(&self) -> bool {
        LocalConnection::is_connected(self)
    }

    fn download_file(&self, remote_path: &str, local_path: &str) -> Result<bool, PyException> {
        Ok(LocalConnection::download_file(self, remote_path, local_path))
    }

    fn upload_file(&self, local_path: &str, remote_path: &str) -> Result<bool, PyException> {
        Ok(LocalConnection::upload_file(self, local_path, remote_path))
    }

    fn wait_for_task(&self, task_id: &str, timeout: &PyValue) -> Result<Option<TaskResult>, PyException> {
        Ok(LocalConnection::wait_for_task(self, task_id, timeout))
    }

    fn wait_for_all_tasks(&self, timeout: Option<PyNum>) -> Result<IndexMap<String, TaskResult>, PyException> {
        Ok(LocalConnection::wait_for_all_tasks(self, timeout))
    }

    fn get_task_result_and_details(&self, task_id: &str) -> Result<Option<PyDict>, PyException> {
        Ok(LocalConnection::get_task_result_and_details(self, task_id))
    }

    fn wait_for_task_with_details(
        &self,
        task_id: &str,
        timeout: &PyValue,
        wait: bool,
    ) -> Result<TaskDetails, PyException> {
        Ok(LocalConnection::wait_for_task_with_details(self, task_id, timeout, wait))
    }

    fn get_all_tasks(&self) -> Result<PyDict, PyException> {
        Ok(LocalConnection::get_all_tasks(self))
    }

    fn terminate_task(&self, task_id: &str) -> Result<bool, PyException> {
        Ok(LocalConnection::terminate_task(self, task_id))
    }

    fn terminate_all_tasks(&self) -> Result<Vec<String>, PyException> {
        Ok(LocalConnection::terminate_all_tasks(self))
    }

    fn get_task_output(&self, task_id: &str) -> Result<Option<TaskResult>, PyException> {
        Ok(LocalConnection::get_task_output(self, task_id))
    }

    fn close_task(&self, task_id: &str) -> Result<bool, PyException> {
        Ok(LocalConnection::close_task(self, task_id))
    }

    fn close_all_completed_tasks(&self) -> Result<Vec<String>, PyException> {
        Ok(LocalConnection::close_all_completed_tasks(self))
    }

    fn cleanup_task(&self, task_id: &str) -> Result<bool, PyException> {
        Ok(LocalConnection::cleanup_task(self, task_id))
    }

    fn cleanup_all_tasks(&self) -> Result<i64, PyException> {
        Ok(LocalConnection::cleanup_all_tasks(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_replace_matches_cpython() {
        // Expected text from CPython 3.11: bytes.decode("utf-8", "replace").
        let data = b"ok \xff\xfe bad \xed\xa0\x80 x \xf0\x9f\x98 end \xc0\xaf \xf4\x90\x80\x80 \xe0\x80\x80 \xe2\x82";
        let dir = std::env::temp_dir().join(format!("cpact_local_utf8_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("out.log");
        std::fs::write(&p, data).unwrap();
        let text = LocalConnection::read_output_file(p.to_str().unwrap(), OUTPUT_FILE_LIMIT);
        let r = "\u{fffd}";
        let expected = format!(
            "ok {r}{r} bad {r}{r}{r} x {r} end {r}{r} {r}{r}{r}{r} {r}{r}{r} {r}"
        );
        assert_eq!(text, expected);
        assert_eq!(LocalConnection::read_output_file(p.to_str().unwrap(), 4), "ok \u{fffd}");
        assert_eq!(LocalConnection::read_output_file(dir.join("missing").to_str().unwrap(), 10), "");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}