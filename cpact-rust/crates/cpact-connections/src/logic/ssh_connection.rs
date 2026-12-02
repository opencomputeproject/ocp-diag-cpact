// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/ssh_connection.py` (`_RECONNECT_EXCEPTIONS`,
//! `SSHConnection`). The background-task half of the class (`SSHBackgroundTaskMixin`) is
//! in [`super::ssh_tasks`].
//!
//! Port notes:
//! * **Dynamic dispatch.** Inside `SSHConnection`, `self.connect()`, `self.disconnect()`,
//!   `self.is_connected()`, `self._get_host()` and `self._get_ssh_port()` resolve to
//!   `TunnelConnection`'s overrides when the object is a `TunnelConnection`. The Rust
//!   `TunnelConnection` owns its `SshConnection` (the `super()` part) and registers itself
//!   as the "outer self" ([`SshOverrides`], a `Weak` set at construction). The inherent
//!   [`SshConnection::connect`], [`SshConnection::disconnect`],
//!   [`SshConnection::is_connected`], [`SshConnection::get_host`] and
//!   [`SshConnection::get_ssh_port`] are the *virtual* calls (outer self when present);
//!   `ssh_connect`, `ssh_disconnect`, `ssh_is_connected`, `ssh_get_host` and
//!   `ssh_get_ssh_port` are `SSHConnection`'s own bodies (what `super().x()` calls).
//! * **Locks** (P10/P24): `self.lock` guards the two task dicts ([`Tasks`]),
//!   `self.connection_lock` is a re-entrant lock (`connect` → `disconnect` re-enters),
//!   `self._priv_lock` guards the persistent shell state; scopes are Python's. Attributes
//!   Python reads without a lock (`ssh_client`, `_reconnecting`, `_posix_shell`) have a
//!   short-lived mutex/atomic of their own.
//! * **Exceptions.** Boundary calls raise [`SshError`]; CPACT's own and built-in
//!   exceptions are [`PyException`]s; [`SshConnError`] carries any of them where Python
//!   has `except Exception`. `traceback.format_exception` prints
//!   `Traceback (most recent call last):` + frames (accepted difference D11) + the
//!   class/message line (`PyException::format_traceback`).
//! * paramiko's `SSHClient.close()` / `Channel.close()` cannot fail at the boundary, so
//!   the `except Exception: pass` around them stay plain calls, and the watchdog's
//!   `error` list (`_close_client_bounded`) can only stay empty.

use std::any::Any;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::{Logger, RLock};
use cpact_pyshim::py_str;
use cpact_pyshim::value::{PyDict, PyValue};
use indexmap::IndexMap;

use crate::process::PyNum;
use crate::ssh::{
    CHANNEL_OPEN_TIMEOUT, ConnectParams, ExecStreams, SshChannel, SshClient, SshError, add_string_type_error,
    open_exec_channel,
};
use crate::tunnel::TunnelError;

use super::base_connection::{ConnectionInterface, ExecKwargs, ExecResult, TaskDetails};
use super::connection_config::{ConnectionConfig, PRIVILEGE_NONE, PRIVILEGE_SU, PRIVILEGE_SUDO, py_lower};
use super::constants::{BackgroundTask, ExecutionMode, TaskResult, TaskStatus, num_repr};
use super::privilege::{PrivError, PrivilegeEscalationError, PrivilegedShell, decode_utf8_ignore};
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_ops::int_c_long;
use super::retry::{RetryError, RetryOptions, retry_call};
use super::ssh_client::create_ssh_client;
use super::ssh_tasks::PID_MARKER;
use super::sys_api::{Boundaries, float_add, lock, timeout_operand};

// ---------------------------------------------------------------------------------------
// Exceptions
// ---------------------------------------------------------------------------------------

/// A boundary exception as the Python exception object (class + `str(e)`), for
/// `traceback.format_exception`.
#[must_use]
pub fn ssh_error_to_py(e: &SshError) -> PyException {
    if let SshError::SshExceptionInContext { message, context } = e {
        return PyException::new("paramiko.ssh_exception", "SSHException", message.clone())
            .with_context(ssh_error_to_py(context));
    }
    let t = e.python_type();
    match (e, t.rsplit_once('.')) {
        (_, Some((module, qualname))) => PyException::new(module, qualname, e.to_string()),
        (SshError::Os(os), None) => PyException::from(os),
        (_, None) => PyException::builtin(&t, e.to_string()),
    }
}

/// An sshtunnel exception as the Python exception object.
#[must_use]
pub fn tunnel_error_to_py(e: &TunnelError) -> PyException {
    let t = e.python_type();
    match t.rsplit_once('.') {
        Some((module, qualname)) => PyException::new(module, qualname, e.to_string()),
        None => PyException::builtin(t, e.to_string()),
    }
}

/// Any exception an `except Exception` in the SSH/tunnel classes can catch.
/// `Display` is `str(e)`.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SshConnError {
    /// paramiko / socket (boundary).
    #[error(transparent)]
    Ssh(SshError),
    /// `PrivilegeEscalationError`.
    #[error(transparent)]
    Escalation(PrivilegeEscalationError),
    /// sshtunnel (boundary).
    #[error(transparent)]
    Tunnel(TunnelError),
    /// A Python built-in or other CPACT exception.
    #[error("{}", .0.message)]
    Py(PyException),
}

impl SshConnError {
    /// The Python exception object.
    #[must_use]
    pub fn to_py(&self) -> PyException {
        match self {
            Self::Ssh(e) => ssh_error_to_py(e),
            Self::Escalation(e) => e.to_py(),
            Self::Tunnel(e) => tunnel_error_to_py(e),
            Self::Py(e) => e.clone(),
        }
    }

    /// `isinstance(e, socket.timeout)`.
    #[must_use]
    pub fn is_socket_timeout(&self) -> bool {
        match self {
            Self::Ssh(e) => e.is_socket_timeout(),
            Self::Py(e) => e.is("TimeoutError") && e.module == "builtins",
            // CATCH-ALL: CPACT's and sshtunnel's classes are not socket timeouts.
            _ => false,
        }
    }

    /// `isinstance(e, _RECONNECT_EXCEPTIONS)`.
    #[must_use]
    pub fn is_reconnect_exception(&self) -> bool {
        match self {
            Self::Ssh(e) => e.is_reconnect_exception(),
            Self::Py(e) => e.is_os_error() || (e.module == "builtins" && e.qualname == "EOFError"),
            // CATCH-ALL: not SSHException/EOFError/OSError subclasses.
            _ => false,
        }
    }
}

impl From<SshError> for SshConnError {
    fn from(e: SshError) -> Self {
        Self::Ssh(e)
    }
}

impl From<PyException> for SshConnError {
    fn from(e: PyException) -> Self {
        Self::Py(e)
    }
}

impl From<TunnelError> for SshConnError {
    fn from(e: TunnelError) -> Self {
        Self::Tunnel(e)
    }
}

impl From<PrivError> for SshConnError {
    fn from(e: PrivError) -> Self {
        match e {
            PrivError::Escalation(e) => Self::Escalation(e),
            PrivError::Ssh(e) => Self::Ssh(e),
            PrivError::Py(e) => Self::Py(e),
        }
    }
}

impl<E: Into<SshConnError>> From<RetryError<E>> for SshConnError {
    fn from(e: RetryError<E>) -> Self {
        match e {
            RetryError::Call(e) => e.into(),
            RetryError::Sleep(e) => Self::Py(e),
        }
    }
}

// The exception each thread is currently handling (`sys.exc_info()`), innermost last:
// pushed where CPACT calls further code from inside an `except` block, so an exception
// raised (and formatted) in that code carries Python's implicit `__context__`.
thread_local! {
    static HANDLING: std::cell::RefCell<Vec<PyException>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Pops the [`handling`] entry on drop (the end of the `except` block).
pub(crate) struct HandlingGuard;

impl Drop for HandlingGuard {
    fn drop(&mut self) {
        HANDLING.with(|h| {
            h.borrow_mut().pop();
        });
    }
}

/// Enter an `except` block handling `e`.
pub(crate) fn handling(e: PyException) -> HandlingGuard {
    HANDLING.with(|h| h.borrow_mut().push(e));
    HandlingGuard
}

/// `e` as raised now: its `__context__` is the exception being handled, if any.
fn with_current_context(e: &PyException) -> PyException {
    if e.context.is_some() {
        return e.clone();
    }
    HANDLING.with(|h| match h.borrow().last() {
        Some(ctx) => e.clone().with_context(ctx.clone()),
        None => e.clone(),
    })
}

/// `f"Formatted traceback:\n{tb_str}"` for an exception caught by the `except` that logs
/// it (raised inside the matching `try`, so within the same handling scope).
#[must_use]
pub fn formatted_traceback(e: &PyException) -> String {
    format!("Formatted traceback:\n{}", with_current_context(e).format_traceback())
}

/// `AttributeError: 'NoneType' object has no attribute '<attr>'` (a call on
/// `self.ssh_client` while it is `None`).
#[must_use]
pub fn none_attr(attr: &str) -> SshError {
    SshError::Other { class: "AttributeError".to_owned(), message: format!("'NoneType' object has no attribute '{attr}'") }
}

/// `str(x)` of an optional number (`None` → `None`), as f-strings print a timeout.
#[must_use]
pub fn opt_num_str(n: Option<PyNum>) -> String {
    n.map_or_else(|| "None".to_owned(), num_repr)
}

/// Truthiness of a number.
#[must_use]
pub fn num_truthy(n: PyNum) -> bool {
    match n {
        PyNum::Int(i) => i != 0,
        PyNum::Float(f) => f != 0.0,
    }
}

// ---------------------------------------------------------------------------------------
// Dynamic dispatch (TunnelConnection overrides)
// ---------------------------------------------------------------------------------------

/// The methods a subclass (`TunnelConnection`) overrides and `SSHConnection` calls on
/// `self`. Implemented by the outer object, which owns the [`SshConnection`].
pub(crate) trait SshOverrides: Send + Sync {
    /// `self.connect()`.
    fn connect_override(&self) -> Result<bool, PyException>;
    /// `self.disconnect()`.
    fn disconnect_override(&self) -> Result<(), PyException>;
    /// `self.is_connected()`.
    fn is_connected_override(&self) -> bool;
    /// `self._get_host()` (the raw value).
    fn get_host_override(&self) -> Result<PyValue, PyException>;
    /// `self._get_ssh_port()` (the raw value).
    fn get_ssh_port_override(&self) -> Result<PyValue, PyException>;
}

// ---------------------------------------------------------------------------------------
// SSHConnection
// ---------------------------------------------------------------------------------------

/// `self.background_tasks` / `self.completed_tasks`, guarded by `self.lock`.
#[derive(Debug, Default)]
pub struct Tasks {
    pub background_tasks: IndexMap<String, Arc<BackgroundTask>>,
    pub completed_tasks: IndexMap<String, TaskResult>,
}

/// `self._priv_shell` / `self._priv_mode` / `self._priv_explicit`, guarded by `self._priv_lock`.
#[derive(Debug, Default)]
pub(crate) struct PrivState {
    pub(crate) shell: Option<Arc<PrivilegedShell>>,
    pub(crate) mode: Option<String>,
    pub(crate) explicit: bool,
}

/// What `__init__` computes before the object exists (fallible part).
pub(crate) struct SshParts {
    config: PyDict,
    conn_config: ConnectionConfig,
    logger: Logger,
    b: Boundaries,
}

/// `class SSHConnection(SSHBackgroundTaskMixin, ConnectionInterface)`.
/// Python reference: cpact/system_connections/ssh_connection.py:72
pub struct SshConnection {
    /// `self.config`.
    pub config: PyDict,
    /// `self.conn_config`.
    pub conn_config: ConnectionConfig,
    pub(crate) logger: Logger,
    pub(crate) b: Boundaries,
    /// This object (worker threads hold an `Arc`, as Python's bound-method targets do).
    pub(crate) me: Weak<SshConnection>,
    /// The overriding subclass object, if any.
    outer: Option<Weak<dyn SshOverrides>>,
    /// `self.ssh_client`.
    ssh_client: Mutex<Option<Arc<dyn SshClient>>>,
    /// `self.lock` + the dicts it guards.
    pub(crate) tasks: Mutex<Tasks>,
    /// `self.connection_lock` (`threading.RLock`).
    connection_lock: RLock,
    /// `self._priv_lock` + the state it guards.
    pub(crate) priv_state: Mutex<PrivState>,
    /// `self._reconnecting`.
    reconnecting: AtomicBool,
    /// `self._posix_shell`.
    pub(crate) posix_shell: Mutex<Option<bool>>,
}

impl std::fmt::Debug for SshConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshConnection").field("conn_config", &self.conn_config.repr()).finish_non_exhaustive()
    }
}

impl SshConnection {
    /// `SSHConnection(config)`. Python reference: cpact/system_connections/ssh_connection.py:75
    ///
    /// # Errors
    /// `TestLogger()` initialization and `ConnectionConfig.from_dict` failures.
    pub fn new(config: &PyDict, b: &Boundaries) -> Result<Arc<Self>, PyException> {
        let parts = Self::prepare(config, b)?;
        Ok(Arc::new_cyclic(|me| Self::assemble(parts, me.clone(), None)))
    }

    /// `ConnectionInterface.__init__` (logger) then `ConnectionConfig.from_dict(config)`.
    pub(crate) fn prepare(config: &PyDict, b: &Boundaries) -> Result<SshParts, PyException> {
        let logger = cpact_utils::logger_utils::TestLogger::instance()?.get_logger();
        let conn_config = ConnectionConfig::from_dict(Some(config), None)?;
        Ok(SshParts { config: config.clone(), conn_config, logger, b: b.clone() })
    }

    /// The object, with `outer` as the overriding subclass object.
    pub(crate) fn assemble(parts: SshParts, me: Weak<Self>, outer: Option<Weak<dyn SshOverrides>>) -> Self {
        Self {
            config: parts.config,
            conn_config: parts.conn_config,
            logger: parts.logger,
            b: parts.b,
            me,
            outer,
            ssh_client: Mutex::new(None),
            tasks: Mutex::new(Tasks::default()),
            connection_lock: RLock::new(),
            priv_state: Mutex::new(PrivState::default()),
            reconnecting: AtomicBool::new(false),
            posix_shell: Mutex::new(None),
        }
    }

    /// The `SshConnection` inside a connection object (`SSHConnection` or `TunnelConnection`).
    #[must_use]
    pub fn from_dyn(conn: &dyn ConnectionInterface) -> Option<&SshConnection> {
        let any = conn.as_any();
        if let Some(s) = any.downcast_ref::<SshConnection>() {
            return Some(s);
        }
        any.downcast_ref::<super::tunnel_connection::TunnelConnection>().map(|t| t.ssh().as_ref())
    }

    /// `self.logger`.
    #[must_use]
    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    /// `self.ssh_client`.
    #[must_use]
    pub fn ssh_client(&self) -> Option<Arc<dyn SshClient>> {
        lock(&self.ssh_client).clone()
    }

    fn set_ssh_client(&self, client: Option<Arc<dyn SshClient>>) {
        *lock(&self.ssh_client) = client;
    }

    /// `self.ssh_client` for a method call (`AttributeError` when `None`).
    pub(crate) fn client_for(&self, attr: &str) -> Result<Arc<dyn SshClient>, SshError> {
        self.ssh_client().ok_or_else(|| none_attr(attr))
    }

    fn outer(&self) -> Option<Arc<dyn SshOverrides>> {
        self.outer.as_ref().and_then(Weak::upgrade)
    }

    // ------------------------------------------------------------------ virtual calls

    /// `self.connect()` (the subclass override when there is one).
    ///
    /// # Errors
    /// What the override lets escape (`TunnelConnection`); `SSHConnection.connect` never raises.
    pub fn connect(&self) -> Result<bool, PyException> {
        match self.outer() {
            Some(o) => o.connect_override(),
            None => Ok(self.ssh_connect()),
        }
    }

    /// `self.disconnect()`.
    ///
    /// # Errors
    /// `time.sleep` / thread-start errors.
    pub fn disconnect(&self) -> Result<(), PyException> {
        match self.outer() {
            Some(o) => o.disconnect_override(),
            None => self.ssh_disconnect(),
        }
    }

    /// `self.is_connected()`.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        match self.outer() {
            Some(o) => o.is_connected_override(),
            None => self.ssh_is_connected(),
        }
    }

    /// `self._get_host()`.
    ///
    /// # Errors
    /// What the override raises.
    pub fn get_host(&self) -> Result<PyValue, PyException> {
        match self.outer() {
            Some(o) => o.get_host_override(),
            None => Ok(PyValue::Str(self.ssh_get_host())),
        }
    }

    /// `self._get_ssh_port()`.
    ///
    /// # Errors
    /// What the override raises.
    pub fn get_ssh_port(&self) -> Result<PyValue, PyException> {
        match self.outer() {
            Some(o) => o.get_ssh_port_override(),
            None => Ok(PyValue::Int(self.ssh_get_ssh_port())),
        }
    }

    // ------------------------------------------------------------------ connect

    /// `SSHConnection.connect()`. Python reference: cpact/system_connections/ssh_connection.py:94
    #[must_use]
    pub fn ssh_connect(&self) -> bool {
        let _guard = self.connection_lock.acquire();
        match self.connect_body() {
            Ok(()) => true,
            Err(e) => {
                let py = e.to_py();
                self.logger.error(formatted_traceback(&py));
                // Python reference: cpact/system_connections/ssh_connection.py:147
                self.logger.error(format!("SSH connection failed: {e}"));
                if let Some(client) = self.ssh_client() {
                    // Python reference: cpact/system_connections/ssh_connection.py:150
                    // (`try: close() except Exception: pass`; cannot fail).
                    client.close();
                    self.set_ssh_client(None);
                }
                false
            }
        }
    }

    fn connect_body(&self) -> Result<(), SshConnError> {
        if self.ssh_client().is_some() {
            self.disconnect()?;
        }
        *lock(&self.posix_shell) = None;

        let known_hosts = Some(self.conn_config.known_hosts_file.as_str()).filter(|s| !s.is_empty());
        // Python reference: cpact/system_connections/ssh_connection.py:103
        let client = create_ssh_client(self.b.ssh.as_ref(), known_hosts)?;
        self.set_ssh_client(Some(Arc::clone(&client)));

        let host = self.get_host()?;
        let port = self.get_ssh_port()?;
        let username = self.get_username();
        let password = self.get_password();

        let host_s = py_fmt::str(&host);
        let port_s = py_fmt::str(&port);
        // Python reference: cpact/system_connections/ssh_connection.py:112
        self.logger.info(format!("Connecting to {username}@{host_s}:{port_s}"));

        let retry = self.conn_config.retry;
        let description = format!("SSH connect to {host_s}:{port_s}");

        let do_connect = || -> Result<bool, SshError> {
            let params = ConnectParams {
                hostname: host_s.clone(),
                port: socket_port(&port)?,
                username: username.clone(),
                password: Some(password.clone()),
                timeout: Some(30.0),
                allow_agent: false,
                look_for_keys: false,
            };
            // Python reference: cpact/system_connections/ssh_connection.py:118
            client.connect(&params)?;
            Ok(true)
        };

        retry_call(
            do_connect,
            &RetryOptions {
                retries: retry.retry_count,
                delay: retry.retry_delay,
                logger: Some(&self.logger),
                description: &description,
                success_predicate: None,
            },
            SshError::is_reconnect_exception,
            SshError::is_host_key_error,
            self.b.sys.as_ref(),
        )?;

        // Python reference: cpact/system_connections/ssh_connection.py:139
        self.logger.info("SSH connection established successfully");
        Ok(())
    }

    // ------------------------------------------------------------------ files

    /// `download_file(remote_path, local_path)`. Python reference: cpact/system_connections/ssh_connection.py:155
    ///
    /// # Errors
    /// What an overriding `connect()` lets escape.
    pub fn download_file(&self, remote_path: &str, local_path: &str) -> Result<bool, PyException> {
        if !self.is_connected() && !self.connect()? {
            // Python reference: cpact/system_connections/ssh_connection.py:159
            self.logger.error("Failed to establish SSH connection for file download");
            return Ok(false);
        }
        let body = || -> Result<(), SshError> {
            // Python reference: cpact/system_connections/ssh_connection.py:166-168
            let sftp = self.client_for("open_sftp")?.open_sftp()?;
            sftp.get(remote_path, Path::new(local_path))?;
            sftp.close();
            Ok(())
        };
        match body() {
            Ok(()) => {
                // Python reference: cpact/system_connections/ssh_connection.py:169
                self.logger.info(format!("File downloaded successfully: {remote_path} -> {local_path}"));
                Ok(true)
            }
            Err(e) => {
                self.logger.error(formatted_traceback(&ssh_error_to_py(&e)));
                // Python reference: cpact/system_connections/ssh_connection.py:175
                self.logger.error(format!("Failed to download file: {e}"));
                Ok(false)
            }
        }
    }

    /// `upload_file(local_path, remote_path)`. Python reference: cpact/system_connections/ssh_connection.py:178
    ///
    /// # Errors
    /// What an overriding `connect()` lets escape.
    pub fn upload_file(&self, local_path: &str, remote_path: &str) -> Result<bool, PyException> {
        if !self.is_connected() && !self.connect()? {
            // Python reference: cpact/system_connections/ssh_connection.py:182
            self.logger.error("Failed to establish SSH connection for file upload");
            return Ok(false);
        }
        let body = || -> Result<(), SshError> {
            // Python reference: cpact/system_connections/ssh_connection.py:187-189
            let sftp = self.client_for("open_sftp")?.open_sftp()?;
            sftp.put(Path::new(local_path), remote_path)?;
            sftp.close();
            Ok(())
        };
        match body() {
            Ok(()) => {
                // Python reference: cpact/system_connections/ssh_connection.py:190
                self.logger.info(format!("File uploaded successfully: {local_path} -> {remote_path}"));
                Ok(true)
            }
            Err(e) => {
                self.logger.error(formatted_traceback(&ssh_error_to_py(&e)));
                // Python reference: cpact/system_connections/ssh_connection.py:196
                self.logger.error(format!("Failed to upload file: {e}"));
                Ok(false)
            }
        }
    }

    // ------------------------------------------------------------------ execute_command

    /// `execute_command(command, **kwargs)` for a `str` command ([`Self::execute_py`]).
    ///
    /// # Errors
    /// As [`Self::execute_py`].
    pub fn execute(&self, command: &str, kwargs: &ExecKwargs) -> Result<Option<TaskResult>, PyException> {
        self.execute_py(&PyValue::Str(command.to_owned()), kwargs)
    }

    /// `execute_command(command, **kwargs)` with Python's argument binding (accepted:
    /// `mode`, `timeout`, `wait`, `use_sudo`, `privilege_mode`); `command` and `timeout`
    /// are the Python values passed.
    /// Python reference: cpact/system_connections/ssh_connection.py:200
    ///
    /// # Errors
    /// `TypeError` for another keyword; what an overriding `connect()` lets escape;
    /// thread-start errors.
    pub fn execute_py(&self, command: &PyValue, kwargs: &ExecKwargs) -> Result<Option<TaskResult>, PyException> {
        // The method is defined on SSHConnection, so the message names it for subclasses too.
        kwargs.reject_unexpected("SSHConnection", &["mode", "timeout", "wait", "use_sudo", "privilege_mode"])?;
        let mode = kwargs.mode.unwrap_or(ExecutionMode::Synchronous);
        let timeout = kwargs.timeout.clone().unwrap_or(PyValue::None);
        let wait = kwargs.wait.unwrap_or(false);
        let use_sudo = kwargs.use_sudo.as_ref().is_some_and(PyValue::is_truthy);
        let privilege_mode = kwargs.privilege_mode.clone().flatten();
        self.execute_command_with(command, mode, &timeout, wait, use_sudo, privilege_mode.as_deref())
    }

    /// `execute_command(command, mode, timeout, wait, use_sudo, privilege_mode)`.
    ///
    /// # Errors
    /// As [`SshConnection::execute`].
    pub fn execute_command_with(
        &self,
        command: &PyValue,
        mode: ExecutionMode,
        timeout: &PyValue,
        wait: bool,
        use_sudo: bool,
        privilege_mode: Option<&str>,
    ) -> Result<Option<TaskResult>, PyException> {
        if !self.ensure_connected()? {
            // Python reference: cpact/system_connections/ssh_connection.py:236
            self.logger.error("Failed to establish SSH connection");
            return Ok(None);
        }

        let effective_mode = self.resolve_privilege_mode(use_sudo, privilege_mode);
        let is_background = matches!(mode, ExecutionMode::Background | ExecutionMode::BackgroundWait);

        // (1) An explicitly enabled persistent session runs everything elevated.
        let (explicit_session, session_mode) = {
            let st = lock(&self.priv_state);
            (st.explicit && st.shell.is_some(), st.mode.clone())
        };
        // The privileged paths only format the command into f-strings (`str(command)`).
        if explicit_session && privilege_mode != Some(PRIVILEGE_NONE) {
            if is_background {
                let m = session_mode.filter(|m| !m.is_empty()).unwrap_or_else(|| effective_mode.clone());
                return self.start_privileged_background(&py_fmt::str(command), &m, mode, wait, timeout);
            }
            return Ok(Some(self.execute_in_persistent_shell(&py_fmt::str(command), timeout)));
        }

        // (2) A privileged command reuses one elevated shell (opened once).
        if effective_mode == PRIVILEGE_SUDO || effective_mode == PRIVILEGE_SU {
            if is_background {
                return self.start_privileged_background(&py_fmt::str(command), &effective_mode, mode, wait, timeout);
            }
            return Ok(Some(self.execute_privileged_reused(&py_fmt::str(command), &effective_mode, timeout)));
        }

        // (3) Normal path.
        let task_id = self.b.sys.uuid4();

        match mode {
            ExecutionMode::Synchronous => Ok(Some(self.execute_synchronous(&task_id, command, timeout))),
            ExecutionMode::Background => {
                self.execute_background(&task_id, command);
                if wait && !matches!(timeout, PyValue::None) {
                    // Wait for the specified timeout, then return result
                    Ok(self.wait_for_task(&task_id, timeout))
                } else {
                    // Return task_id for tracking
                    let mut r = TaskResult::new(task_id, py_fmt::str(command), TaskStatus::Running);
                    r.start_time = PyNum::Float(self.b.sys.time());
                    Ok(Some(r))
                }
            }
            ExecutionMode::BackgroundWait => {
                self.execute_background(&task_id, command);
                // Always wait for completion in this mode
                Ok(self.wait_for_task(&task_id, timeout))
            }
        }
    }

    // ------------------------------------------------------------------ reliability

    /// `_ensure_connected()`: reconnect once if the transport dropped.
    /// Python reference: cpact/system_connections/ssh_connection.py:294
    ///
    /// # Errors
    /// What an overriding `connect()` lets escape (the flag is reset first, as `finally`).
    pub fn ensure_connected(&self) -> Result<bool, PyException> {
        if self.is_connected() {
            return Ok(true);
        }
        if self.reconnecting.load(Ordering::SeqCst) {
            return Ok(false);
        }
        self.reconnecting.store(true, Ordering::SeqCst);
        // Python reference: cpact/system_connections/ssh_connection.py:305
        self.logger.warning("SSH transport not active; attempting (re)connect");
        let r = self.connect();
        self.reconnecting.store(false, Ordering::SeqCst);
        r
    }

    /// `health_check()`: round-trips `echo health_check`.
    /// Python reference: cpact/system_connections/ssh_connection.py:310
    #[must_use]
    pub fn health_check(&self) -> bool {
        if !self.is_connected() {
            return false;
        }
        let probe = || -> Result<bool, SshError> {
            // Python reference: cpact/system_connections/ssh_connection.py:318
            let streams = self.client_for("exec_command")?.exec_command("echo health_check", Some(10.0))?;
            let out = decode_utf8_ignore(&streams.stdout.read()?);
            Ok(py_str::strip(&out) == "health_check")
        };
        match probe() {
            Ok(ok) => ok,
            Err(e) => {
                // Python reference: cpact/system_connections/ssh_connection.py:324
                self.logger.warning(format!("Health check failed: {e}"));
                false
            }
        }
    }

    // ------------------------------------------------------------------ privilege escalation

    /// `_resolve_privilege_mode(use_sudo, privilege_mode)`.
    /// Python reference: cpact/system_connections/ssh_connection.py:331
    #[must_use]
    pub fn resolve_privilege_mode(&self, use_sudo: bool, privilege_mode: Option<&str>) -> String {
        if let Some(pm) = privilege_mode {
            let mode = py_lower(pm);
            return if [PRIVILEGE_SUDO, PRIVILEGE_SU, PRIVILEGE_NONE].contains(&mode.as_str()) {
                mode
            } else {
                PRIVILEGE_NONE.to_owned()
            };
        }
        if use_sudo {
            return PRIVILEGE_SUDO.to_owned();
        }
        // Fall back to the configured default (may be "none").
        self.conn_config.privilege_mode.clone()
    }

    /// `_open_privileged_shell(mode)`: interactive PTY shell escalated to root.
    /// Python reference: cpact/system_connections/ssh_connection.py:342
    ///
    /// # Errors
    /// `PrivilegeEscalationError`, channel errors.
    pub fn open_privileged_shell(&self, mode: &str) -> Result<Arc<PrivilegedShell>, PrivError> {
        // Python reference: cpact/system_connections/ssh_connection.py:344-345
        let transport = self.client_for("get_transport")?.get_transport();
        let Some(transport) = transport.filter(|t| t.is_active()) else {
            return Err(PrivError::Escalation(PrivilegeEscalationError("SSH transport is not active".to_owned())));
        };

        // Python reference: cpact/system_connections/ssh_connection.py:348-350
        let channel = transport.open_session(None)?;
        channel.get_pty()?;
        channel.invoke_shell()?;

        let password = self.conn_config.privilege_password(Some(mode));
        let source = self.conn_config.privilege_password_source(Some(mode));
        // Python reference: cpact/system_connections/ssh_connection.py:354
        self.logger.info(format!("Opening privileged shell (mode={mode}, password source={source})"));
        if source == "login-fallback" {
            let prefix = if self.conn_config.prefix.is_empty() { "<section>" } else { &self.conn_config.prefix };
            // Python reference: cpact/system_connections/ssh_connection.py:358
            self.logger.info(format!(
                "No dedicated {mode} password configured; using the SSH login password. If your sudo/su password \
                 differs, set '{prefix}_{mode}_password' (or a bare '{mode}_password') in the config."
            ));
        }
        let shell = PrivilegedShell::new(channel, &password, self.logger.clone(), Arc::clone(&self.b.sys));
        if let Err(e) = shell.escalate(mode) {
            // Escalation failed: force this interactive channel closed immediately
            // (`try: shell.close() except Exception: pass`; close never raises).
            shell.close();
            return Err(e);
        }
        Ok(Arc::new(shell))
    }

    /// `_get_or_open_privileged_shell(mode)`: the connection's single elevated shell.
    /// Python reference: cpact/system_connections/ssh_connection.py:378
    ///
    /// # Errors
    /// As [`SshConnection::open_privileged_shell`] (nothing stored then).
    pub fn get_or_open_privileged_shell(&self, mode: &str) -> Result<Arc<PrivilegedShell>, PrivError> {
        let mut st = lock(&self.priv_state);
        if let Some(shell) = &st.shell
            && st.mode.as_deref() == Some(mode)
        {
            return Ok(Arc::clone(shell));
        }
        if let Some(shell) = st.shell.take() {
            // Mode changed — replace the shell (`try: close() except: pass`).
            shell.close();
            st.mode = None;
        }
        let shell = self.open_privileged_shell(mode)?; // may raise; nothing stored
        st.shell = Some(Arc::clone(&shell));
        st.mode = Some(mode.to_owned());
        Ok(shell)
    }

    fn new_running(&self, command: &str) -> TaskResult {
        let task_id = self.b.sys.uuid4();
        let start_time = self.b.sys.time();
        let mut r = TaskResult::new(task_id, command, TaskStatus::Running);
        r.start_time = PyNum::Float(start_time);
        r
    }

    fn finish(&self, result: &mut TaskResult) {
        result.end_time = Some(PyNum::Float(self.b.sys.time()));
        result.set_execution_time();
    }

    fn fail_privileged(&self, result: &mut TaskResult, e: &SshConnError) {
        let text = match e {
            // Python reference: cpact/system_connections/ssh_connection.py:419
            SshConnError::Escalation(_) => format!("Privilege escalation failed: {e}"),
            // Python reference: cpact/system_connections/ssh_connection.py:424
            // CATCH-ALL: every other exception class.
            _ => format!("Privileged command error: {e}"),
        };
        self.logger.error(text);
        result.status = TaskStatus::Failed;
        result.stderr = Some(e.to_string());
        result.return_code = Some(-1);
    }

    /// `_execute_privileged_reused(command, mode, timeout)`. Never closes the shell.
    /// Python reference: cpact/system_connections/ssh_connection.py:397
    #[must_use]
    pub fn execute_privileged_reused(&self, command: &str, mode: &str, timeout: &PyValue) -> TaskResult {
        let mut result = self.new_running(command);
        let body = || -> Result<(String, i64), SshConnError> {
            let shell = self.get_or_open_privileged_shell(mode)?;
            Ok(shell.run_py(command, timeout)?)
        };
        match body() {
            Ok((stdout, exit_code)) => Self::apply_privileged_result(&mut result, stdout, exit_code, timeout),
            Err(e) => self.fail_privileged(&mut result, &e),
        }
        self.finish(&mut result);
        result
    }

    /// `_execute_privileged_oneshot(command, mode, timeout)`: escalate, run one command,
    /// tear the shell down. (No CPACT caller.) Python reference: cpact/system_connections/ssh_connection.py:432
    #[must_use]
    pub fn execute_privileged_oneshot(&self, command: &str, mode: &str, timeout: &PyValue) -> TaskResult {
        let mut result = self.new_running(command);
        let mut shell: Option<Arc<PrivilegedShell>> = None;
        let mut body = || -> Result<(String, i64), SshConnError> {
            // Python reference: cpact/system_connections/ssh_connection.py:445
            self.logger.info(format!("Executing privileged ({mode}) command"));
            let s = self.open_privileged_shell(mode)?;
            shell = Some(Arc::clone(&s));
            Ok(s.run_py(command, timeout)?)
        };
        match body() {
            Ok((stdout, exit_code)) => Self::apply_privileged_result(&mut result, stdout, exit_code, timeout),
            Err(e) => self.fail_privileged(&mut result, &e),
        }
        if let Some(s) = shell {
            s.close();
        }
        self.finish(&mut result);
        result
    }

    /// `_execute_in_persistent_shell(command, timeout)`.
    /// Python reference: cpact/system_connections/ssh_connection.py:467
    #[must_use]
    pub fn execute_in_persistent_shell(&self, command: &str, timeout: &PyValue) -> TaskResult {
        let mut result = self.new_running(command);
        let body = || -> Result<(String, i64), SshConnError> {
            let st = lock(&self.priv_state);
            let Some(shell) = &st.shell else {
                // Python reference: cpact/system_connections/ssh_connection.py:482
                return Err(SshConnError::Escalation(PrivilegeEscalationError(
                    "no active privileged session".to_owned(),
                )));
            };
            Ok(shell.run_py(command, timeout)?)
        };
        match body() {
            Ok((stdout, exit_code)) => Self::apply_privileged_result(&mut result, stdout, exit_code, timeout),
            Err(e) => {
                // Python reference: cpact/system_connections/ssh_connection.py:486
                self.logger.error(format!("Privileged session command error: {e}"));
                result.status = TaskStatus::Failed;
                result.stderr = Some(e.to_string());
                result.return_code = Some(-1);
            }
        }
        self.finish(&mut result);
        result
    }

    /// `_apply_privileged_result(result, stdout, exit_code, timeout)`.
    /// Python reference: cpact/system_connections/ssh_connection.py:495
    pub fn apply_privileged_result(result: &mut TaskResult, stdout: String, exit_code: i64, timeout: &PyValue) {
        result.stdout = Some(stdout);
        result.return_code = Some(exit_code);
        if exit_code == -1 {
            result.status = TaskStatus::Timeout;
            // Python reference: cpact/system_connections/ssh_connection.py:504
            result.stderr =
                Some(format!("Command did not finish within {} seconds and was interrupted", py_fmt::str(timeout)));
        } else {
            result.status = if exit_code == 0 { TaskStatus::Completed } else { TaskStatus::Failed };
        }
    }

    /// `enable_privileged_mode(mode=None)`: persistent elevated shell.
    /// Python reference: cpact/system_connections/ssh_connection.py:511
    ///
    /// # Errors
    /// What an overriding `connect()` lets escape.
    pub fn enable_privileged_mode(&self, mode: Option<&str>) -> Result<bool, PyException> {
        if !self.ensure_connected()? {
            // Python reference: cpact/system_connections/ssh_connection.py:521
            self.logger.error("Cannot enable privileged mode: not connected");
            return Ok(false);
        }

        let chosen = [mode.unwrap_or_default(), self.conn_config.privilege_mode.as_str(), PRIVILEGE_SUDO]
            .into_iter()
            .find(|m| !m.is_empty())
            .unwrap_or(PRIVILEGE_SUDO);
        let mut mode = py_lower(chosen);
        if mode != PRIVILEGE_SUDO && mode != PRIVILEGE_SU {
            mode = PRIVILEGE_SUDO.to_owned();
        }

        let mut st = lock(&self.priv_state);
        if st.shell.is_some() {
            // Python reference: cpact/system_connections/ssh_connection.py:530
            self.logger.info("Privileged mode already enabled");
            return Ok(true);
        }
        match self.open_privileged_shell(&mode) {
            Ok(shell) => {
                st.shell = Some(shell);
                st.mode = Some(mode.clone());
                st.explicit = true;
                // Python reference: cpact/system_connections/ssh_connection.py:536
                self.logger.info(format!("Persistent privileged mode enabled ({mode})"));
                Ok(true)
            }
            Err(e) => {
                // Python reference: cpact/system_connections/ssh_connection.py:539
                self.logger.error(format!("Failed to enable privileged mode: {e}"));
                st.shell = None;
                st.mode = None;
                Ok(false)
            }
        }
    }

    /// `disable_privileged_mode()`: close the persistent/reused elevated shell.
    /// Python reference: cpact/system_connections/ssh_connection.py:544
    pub fn disable_privileged_mode(&self) {
        let mut st = lock(&self.priv_state);
        if let Some(shell) = st.shell.take() {
            // Python reference: cpact/system_connections/ssh_connection.py:548
            self.logger.info("Disabling persistent privileged mode");
            // `try: close() except Exception: pass` (close never raises).
            shell.close();
        }
        st.mode = None;
        st.explicit = false;
    }

    // ------------------------------------------------------------------ synchronous exec

    /// `_execute_synchronous(task_id, command, timeout)`: one reconnect-and-retry on a
    /// dropped transport; a read timeout maps to TIMEOUT (remote process group killed).
    /// Python reference: cpact/system_connections/ssh_connection.py:556
    #[must_use]
    pub fn execute_synchronous(&self, task_id: &str, command: &PyValue, timeout: &PyValue) -> TaskResult {
        let start_time = self.b.sys.time();
        let mut result = TaskResult::new(task_id, py_fmt::str(command), TaskStatus::Running);
        result.start_time = PyNum::Float(start_time);

        let attempts = 2; // initial try + one reconnect-and-retry
        for attempt in 0..attempts {
            let mut remote_pid: Option<i64> = None;
            let mut channel: Option<Arc<dyn SshChannel>> = None;
            match self.sync_attempt(command, timeout, start_time, &mut remote_pid, &mut channel) {
                Ok((exit_code, stdout_data, stderr_data)) => {
                    result.return_code = Some(exit_code);
                    result.stdout = Some(stdout_data);
                    result.stderr = Some(stderr_data);
                    result.status = if exit_code == 0 { TaskStatus::Completed } else { TaskStatus::Failed };
                    break; // success
                }
                Err(e) if e.is_socket_timeout() => {
                    // The step's duration was exceeded — not a transport failure.
                    let _handling = handling(e.to_py());
                    if let Some(pid) = remote_pid.filter(|p| *p != 0) {
                        self.kill_remote_process_group(pid);
                    }
                    if let Some(ch) = &channel {
                        // Python reference: cpact/system_connections/ssh_connection.py:618
                        // (`try: close() except Exception: pass`; cannot fail).
                        ch.close();
                    }
                    result.status = TaskStatus::Timeout;
                    // Python reference: cpact/system_connections/ssh_connection.py:622
                    result.stderr = Some(format!("Command timeout after {} seconds", py_fmt::str(timeout)));
                    result.return_code = Some(-1);
                    break;
                }
                Err(e) if e.is_reconnect_exception() => {
                    // Python reference: cpact/system_connections/ssh_connection.py:629
                    self.logger.warning(format!("SSH channel/transport error during exec ('{e}')."));
                    let reconnected = {
                        let _handling = handling(e.to_py());
                        attempt < attempts - 1 && self.force_reconnect()
                    };
                    if reconnected {
                        // Python reference: cpact/system_connections/ssh_connection.py:633
                        self.logger.info("Reconnected; retrying command once.");
                        continue;
                    }
                    result.status = TaskStatus::Failed;
                    result.stderr = Some(e.to_string());
                    result.return_code = Some(-1);
                    break;
                }
                Err(e) => {
                    self.logger.error(formatted_traceback(&e.to_py()));
                    // Python reference: cpact/system_connections/ssh_connection.py:645
                    self.logger.error(format!("Error executing synchronous command: {e}"));
                    result.status = TaskStatus::Failed;
                    result.stderr = Some(e.to_string());
                    result.return_code = Some(-1);
                    break;
                }
            }
        }

        self.finish(&mut result);

        // Python reference: cpact/system_connections/ssh_connection.py:654
        self.logger.info(format!("Synchronous command completed with status: {}", result.status));
        result
    }

    /// The `try:` body of one `_execute_synchronous` attempt.
    fn sync_attempt(
        &self,
        command: &PyValue,
        timeout: &PyValue,
        start_time: f64,
        remote_pid: &mut Option<i64>,
        channel: &mut Option<Arc<dyn SshChannel>>,
    ) -> Result<(i64, String, String), SshConnError> {
        // Python reference: cpact/system_connections/ssh_connection.py:583
        self.logger.info(format!("Executing synchronous command: {}", py_fmt::str(command)));
        let track_pid = self.track_remote_pid();
        let remote_command = if track_pid {
            PyValue::Str(format!("echo \"{PID_MARKER}$$\"; {}", py_fmt::str(command)))
        } else {
            command.clone()
        };
        // Python reference: cpact/system_connections/ssh_connection.py:587
        let streams = self.exec_command_py(&remote_command, timeout)?;
        let ch = Arc::clone(streams.stdout.channel());
        *channel = Some(Arc::clone(&ch));
        // `(start_time + timeout) if timeout else None`
        let deadline = if timeout.is_truthy() { Some(float_add(start_time, timeout)?) } else { None };

        let (stdout_data, stderr_data) = Self::collect_channel_output(
            ch.as_ref(),
            deadline,
            track_pid,
            &mut |pid| *remote_pid = Some(pid),
            self.b.sys.as_ref(),
        )?;
        // Python reference: cpact/system_connections/ssh_connection.py:600
        let exit_code = ch.recv_exit_status();
        Ok((exit_code, stdout_data, stderr_data))
    }

    /// `self.ssh_client.exec_command(command, timeout=timeout)` with the Python values
    /// CPACT passes (UNVERIFIED against a lab; derived from paramiko 4.0's source):
    /// * `timeout` reaches `Transport.open_channel`, which only adds it to its start time
    ///   (`start_ts + timeout < time.time()`) once the channel is still not open after the
    ///   first 0.1 s wait. A value that cannot be added (non-number, `int` beyond float)
    ///   therefore behaves like a zero timeout whose `Timeout opening channel.` is that
    ///   arithmetic exception instead; `chan.settimeout(timeout)` just stores it.
    /// * A non-`str` command opens the session, then `Channel.exec_command`'s
    ///   `Message.add_string(command)` raises `TypeError`
    ///   ([`crate::ssh::add_string_type_error`]); the channel stays open, as in Python.
    ///
    /// # Errors
    /// What paramiko raises (see above), `AttributeError` without a client.
    pub(crate) fn exec_command_py(&self, command: &PyValue, timeout: &PyValue) -> Result<ExecStreams, SshConnError> {
        let client = self.client_for("exec_command")?;
        let (secs, deferred) = match timeout {
            PyValue::None => (None, None),
            other => match timeout_operand(other) {
                Ok(s) => (Some(s), None),
                Err(e) => (Some(0.0), Some(e)),
            },
        };
        let opened = match command {
            PyValue::Str(cmd) => client.exec_command(cmd, secs),
            other => open_exec_channel(client.get_transport(), secs).and_then(|_| Err(add_string_type_error(other))),
        };
        match (opened, deferred) {
            (Ok(streams), _) => Ok(streams),
            (Err(SshError::SshException(m)), Some(e)) if m == CHANNEL_OPEN_TIMEOUT => Err(SshConnError::Py(e)),
            (Err(e), _) => Err(e.into()),
        }
    }

    /// `_collect_channel_output(channel, deadline, track_pid, on_pid)`: drain stdout and
    /// stderr together until the command exits. Python reference: cpact/system_connections/ssh_connection.py:659
    ///
    /// # Errors
    /// `SSHException("Channel closed")` when the channel dies, `socket.timeout(...)` past
    /// the deadline, the channel's own errors.
    pub fn collect_channel_output(
        channel: &dyn SshChannel,
        deadline: Option<f64>,
        track_pid: bool,
        on_pid: &mut dyn FnMut(i64),
        sys: &dyn super::sys_api::SysApi,
    ) -> Result<(String, String), SshConnError> {
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let mut pid_pending = track_pid;
        let marker = PID_MARKER.as_bytes();

        // Byte-level so a multi-byte character split across chunks is never altered.
        let mut take_marker = |out: &mut Vec<u8>, pid_pending: &mut bool, final_: bool| {
            if out.starts_with(marker) {
                let newline = out.iter().position(|b| *b == b'\n');
                if newline.is_none() && !final_ {
                    return;
                }
                let end = newline.unwrap_or(out.len());
                let value = trim_ascii_ws(out.get(marker.len()..end).unwrap_or_default());
                if !value.is_empty() && value.iter().all(u8::is_ascii_digit) {
                    // A PID beyond i64 (Python: a big int) is not tracked (UNVERIFIED edge).
                    if let Some(pid) = std::str::from_utf8(value).ok().and_then(|s| s.parse::<i64>().ok()) {
                        on_pid(pid);
                    }
                }
                *out = match newline {
                    Some(nl) => out.get(nl.saturating_add(1)..).unwrap_or_default().to_vec(),
                    None => Vec::new(),
                };
                *pid_pending = false;
            } else if final_ || out.len() >= marker.len() || !marker.starts_with(out) {
                *pid_pending = false;
            }
        };

        loop {
            let mut busy = false;
            // Python reference: cpact/system_connections/ssh_connection.py:692-698
            if channel.recv_ready() {
                out.extend_from_slice(&channel.recv(65536)?);
                busy = true;
                if pid_pending {
                    take_marker(&mut out, &mut pid_pending, false);
                }
            }
            if channel.recv_stderr_ready() {
                err.extend_from_slice(&channel.recv_stderr(65536)?);
                busy = true;
            }
            if !busy {
                // Python reference: cpact/system_connections/ssh_connection.py:701
                if channel.exit_status_ready() {
                    break;
                }
                if channel.closed() {
                    // Python reference: cpact/system_connections/ssh_connection.py:706
                    return Err(SshError::SshException("Channel closed".to_owned()).into());
                }
                if deadline.is_some_and(|d| sys.time() > d) {
                    // Python reference: cpact/system_connections/ssh_connection.py:708
                    return Err(SshError::socket_timeout("command exceeded its duration").into());
                }
                sys.sleep(0.05)?;
            }
        }
        if pid_pending {
            take_marker(&mut out, &mut pid_pending, true);
        }
        Ok((decode_utf8_ignore(&out), decode_utf8_ignore(&err)))
    }

    /// `_force_reconnect()`: tear down and re-establish the connection once.
    /// Python reference: cpact/system_connections/ssh_connection.py:713
    #[must_use]
    pub fn force_reconnect(&self) -> bool {
        if self.reconnecting.load(Ordering::SeqCst) {
            return false;
        }
        self.reconnecting.store(true, Ordering::SeqCst);
        // `try: self.disconnect() except Exception: pass`.
        if self.disconnect().is_err() {
            // swallowed, as in Python
        }
        let r = match self.connect() {
            Ok(ok) => ok,
            Err(e) => {
                // Python reference: cpact/system_connections/ssh_connection.py:731
                self.logger.error(format!("Reconnect failed: {e}"));
                false
            }
        };
        self.reconnecting.store(false, Ordering::SeqCst);
        r
    }

    // ------------------------------------------------------------------ disconnect

    /// `SSHConnection.disconnect()`. Python reference: cpact/system_connections/ssh_connection.py:737
    ///
    /// # Errors
    /// `time.sleep` errors; the watchdog thread failing to start.
    pub fn ssh_disconnect(&self) -> Result<(), PyException> {
        // Python reference: cpact/system_connections/ssh_connection.py:739
        self.logger.info("Disconnecting SSH connection...");

        // Close any persistent elevated shell first.
        self.disable_privileged_mode();

        // Terminate all running tasks
        let terminated = self.terminate_all_tasks();
        if !terminated.is_empty() {
            // Python reference: cpact/system_connections/ssh_connection.py:747
            self.logger.info(format!("Terminated {} running tasks", terminated.len()));
            self.b.sys.sleep(1.0)?;
        }

        // Close SSH connection
        let _guard = self.connection_lock.acquire();
        if let Some(client) = self.ssh_client() {
            let closed = self.close_client_bounded(&client, 5.0)?;
            if closed {
                // Python reference: cpact/system_connections/ssh_connection.py:765
                self.logger.info("SSH connection closed");
            } else {
                // Python reference: cpact/system_connections/ssh_connection.py:767
                self.logger.warning("SSH close did not complete within 5s; abandoning the connection to avoid a hang");
            }
            self.set_ssh_client(None);
        }
        Ok(())
    }

    /// `_close_client_bounded(client, timeout)`: `client.close()` on a daemon watchdog
    /// thread, never blocking longer than `timeout` seconds.
    /// Python reference: cpact/system_connections/ssh_connection.py:773
    ///
    /// # Errors
    /// `RuntimeError: can't start new thread`.
    pub fn close_client_bounded(&self, client: &Arc<dyn SshClient>, timeout: f64) -> Result<bool, PyException> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let c = Arc::clone(client);
        let closer = move || {
            // Proactively force any lingering channels down first.
            // Python reference: cpact/system_connections/ssh_connection.py:781-788
            if let Some(transport) = c.get_transport() {
                for chan in transport.channels() {
                    chan.close();
                }
            }
            c.close();
            // The receiver is gone when the caller gave up waiting; nothing to report then.
            if tx.send(()).is_err() {
                // abandoned watchdog, as in Python
            }
        };
        std::thread::Builder::new()
            .name("ssh-close-watchdog".to_owned())
            .spawn(closer)
            .map_err(|_| PyException::builtin("RuntimeError", "can't start new thread"))?;
        let wait = Duration::try_from_secs_f64(timeout).unwrap_or(Duration::ZERO);
        match rx.recv_timeout(wait) {
            // Finished (or the thread died): `t.is_alive()` is False.
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(true),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(false),
        }
    }

    /// `SSHConnection.is_connected()`. Python reference: cpact/system_connections/ssh_connection.py:808
    #[must_use]
    pub fn ssh_is_connected(&self) -> bool {
        let _guard = self.connection_lock.acquire();
        // Python reference: cpact/system_connections/ssh_connection.py:812-813
        self.ssh_client().and_then(|c| c.get_transport()).is_some_and(|t| t.is_active())
    }

    /// `close_connection()` (compatibility wrapper for `disconnect()`).
    /// Python reference: cpact/system_connections/ssh_connection.py:817
    ///
    /// # Errors
    /// As [`SshConnection::disconnect`].
    pub fn close_connection(&self) -> Result<(), PyException> {
        self.disconnect()
    }

    // ------------------------------------------------------------------ config helpers

    /// `SSHConnection._get_host()`. Python reference: cpact/system_connections/ssh_connection.py:827
    #[must_use]
    pub fn ssh_get_host(&self) -> String {
        self.conn_config.host.clone()
    }

    /// `SSHConnection._get_ssh_port()`. Python reference: cpact/system_connections/ssh_connection.py:831
    #[must_use]
    pub fn ssh_get_ssh_port(&self) -> i64 {
        self.conn_config.ssh_port
    }

    /// `_get_username()`. Python reference: cpact/system_connections/ssh_connection.py:835
    #[must_use]
    pub fn get_username(&self) -> String {
        self.conn_config.username.clone()
    }

    /// `_get_password()`. Python reference: cpact/system_connections/ssh_connection.py:839
    #[must_use]
    pub fn get_password(&self) -> String {
        self.conn_config.password.clone()
    }
}

/// `bytes.strip()` (ASCII whitespace).
fn trim_ascii_ws(b: &[u8]) -> &[u8] {
    let ws = |c: &u8| matches!(*c, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c');
    let start = b.iter().position(|c| !ws(c)).unwrap_or(b.len());
    let end = b.iter().rposition(|c| !ws(c)).map_or(start, |e| e.saturating_add(1));
    b.get(start..end).unwrap_or_default()
}

/// The `port` paramiko hands to `socket.getaddrinfo`/`connect`. An `int` outside 0-65535
/// raises CPython's `OverflowError` (UNVERIFIED against paramiko: message from
/// `socket.getsockaddrarg`); a non-`int` config value goes through `int()` (Python passes
/// it through to `getaddrinfo`, which accepts numeric strings; UNVERIFIED edge).
fn socket_port(port: &PyValue) -> Result<u16, SshError> {
    let n = match port {
        PyValue::Int(i) => *i,
        PyValue::Bool(b) => i64::from(*b),
        // CATCH-ALL: other config values go through int().
        other => int_c_long(other).map_err(|e| SshError::Other { class: e.qualified_name(), message: e.message })?,
    };
    u16::try_from(n).map_err(|_| SshError::Other {
        class: "OverflowError".to_owned(),
        message: "getsockaddrarg: port must be 0-65535.".to_owned(),
    })
}

// ---------------------------------------------------------------------------------------
// ConnectionInterface
// ---------------------------------------------------------------------------------------

impl ConnectionInterface for SshConnection {
    fn class_name(&self) -> &'static str {
        "SSHConnection"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn logger(&self) -> &Logger {
        &self.logger
    }

    fn connect(&self) -> Result<Option<bool>, PyException> {
        SshConnection::connect(self).map(Some)
    }

    fn execute_command(&self, command: &PyValue, kwargs: &ExecKwargs) -> Result<ExecResult, PyException> {
        Ok(match self.execute_py(command, kwargs)? {
            Some(r) => ExecResult::Task(r),
            None => ExecResult::None,
        })
    }

    fn disconnect(&self) -> Result<(), PyException> {
        SshConnection::disconnect(self)
    }

    fn is_connected(&self) -> bool {
        SshConnection::is_connected(self)
    }

    fn enable_privileged_mode(&self, mode: Option<&str>) -> Result<bool, PyException> {
        SshConnection::enable_privileged_mode(self, mode)
    }

    fn disable_privileged_mode(&self) {
        SshConnection::disable_privileged_mode(self);
    }

    fn health_check(&self) -> bool {
        SshConnection::health_check(self)
    }

    fn download_file(&self, remote_path: &str, local_path: &str) -> Result<bool, PyException> {
        SshConnection::download_file(self, remote_path, local_path)
    }

    fn upload_file(&self, local_path: &str, remote_path: &str) -> Result<bool, PyException> {
        SshConnection::upload_file(self, local_path, remote_path)
    }

    fn wait_for_task(&self, task_id: &str, timeout: &PyValue) -> Result<Option<TaskResult>, PyException> {
        Ok(SshConnection::wait_for_task(self, task_id, timeout))
    }

    fn wait_for_all_tasks(&self, timeout: Option<PyNum>) -> Result<IndexMap<String, TaskResult>, PyException> {
        Ok(SshConnection::wait_for_all_tasks(self, timeout))
    }

    fn get_task_result_and_details(&self, task_id: &str) -> Result<Option<PyDict>, PyException> {
        Ok(SshConnection::get_task_result_and_details(self, task_id))
    }

    fn wait_for_task_with_details(&self, task_id: &str, timeout: &PyValue, wait: bool) -> Result<TaskDetails, PyException> {
        Ok(SshConnection::wait_for_task_with_details(self, task_id, timeout, wait))
    }

    fn get_all_tasks(&self) -> Result<PyDict, PyException> {
        Ok(SshConnection::get_all_tasks(self))
    }

    fn terminate_task(&self, task_id: &str) -> Result<bool, PyException> {
        Ok(SshConnection::terminate_task(self, task_id))
    }

    fn terminate_all_tasks(&self) -> Result<Vec<String>, PyException> {
        Ok(SshConnection::terminate_all_tasks(self))
    }

    fn get_task_output(&self, task_id: &str) -> Result<Option<TaskResult>, PyException> {
        Ok(SshConnection::get_task_output(self, task_id))
    }

    fn close_task(&self, task_id: &str) -> Result<bool, PyException> {
        Ok(SshConnection::close_task(self, task_id))
    }

    fn close_all_completed_tasks(&self) -> Result<Vec<String>, PyException> {
        Ok(SshConnection::close_all_completed_tasks(self))
    }

    fn cleanup_task(&self, task_id: &str) -> Result<bool, PyException> {
        Ok(SshConnection::cleanup_task(self, task_id))
    }

    fn cleanup_all_tasks(&self) -> Result<i64, PyException> {
        Ok(SshConnection::cleanup_all_tasks(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exception_classes() {
        let e = SshError::SshException("Channel closed".into());
        assert_eq!(ssh_error_to_py(&e).final_line(), "paramiko.ssh_exception.SSHException: Channel closed");
        let t = SshError::socket_timeout("");
        assert_eq!(ssh_error_to_py(&t).final_line(), "TimeoutError");
        let c = SshConnError::from(t);
        assert!(c.is_socket_timeout() && c.is_reconnect_exception());
        let p = SshConnError::Escalation(PrivilegeEscalationError("x".into()));
        assert_eq!(p.to_py().final_line(), "cpact.system_connections.privilege.PrivilegeEscalationError: x");
        assert!(formatted_traceback(&p.to_py()).starts_with("Formatted traceback:\nTraceback (most recent call last):\n"));
    }

    #[test]
    fn ports_and_bytes() {
        assert_eq!(socket_port(&PyValue::Int(22)).unwrap(), 22);
        assert!(socket_port(&PyValue::Int(70000)).is_err());
        assert_eq!(trim_ascii_ws(b" 12\r\n"), b"12");
        assert_eq!(opt_num_str(Some(PyNum::Float(5.0))), "5.0");
        assert_eq!(opt_num_str(None), "None");
    }
}
