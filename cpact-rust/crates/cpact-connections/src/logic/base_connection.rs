// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/base_connection.py` (`ConnectionInterface`).
//!
//! The abstract base class becomes the object-safe trait [`ConnectionInterface`];
//! connections are shared as `Arc<dyn ConnectionInterface>` (the factory caches one
//! object per name/type and hands the same object to every caller, as in Python), so
//! every method takes `&self` and the implementations keep their mutable state behind
//! locks.
//!
//! Port notes:
//! * `execute_command(command, **kwargs)`: the keyword arguments CPACT passes to any
//!   connection class are the fields of [`ExecKwargs`] (`None` = not passed). A class
//!   that does not accept a passed keyword raises Python's
//!   `TypeError: X.execute_command() got an unexpected keyword argument 'k'`
//!   ([`ExecKwargs::reject_unexpected`]; fields checked in declaration order). The
//!   result is a `TaskResult`, `None` (SSH/Local) or a dict (Redfish) → [`ExecResult`].
//! * `command` and `timeout` are whatever Python value the caller passed (a recipe's
//!   `step_command` / `duration` reach the connection unconverted, as in Python); each
//!   connection class raises or catches where its Python code does (`command.strip()`,
//!   `time.time() + timeout`, `Event.wait(timeout)`, ...).
//! * `connect()` returns `bool` in Python except `LocalConnection.connect()`, which
//!   returns `None` (it calls the abstract base method) → `Option<bool>`; callers test
//!   truthiness.
//! * Methods that only some classes define (`download_file`, the task APIs) are trait
//!   methods whose default raises the `AttributeError` Python raises on the classes
//!   without them, so duck-typed callers (`log_analyzer`, `command_executor`) behave the
//!   same. Class-specific extras are inherent methods (downcast with
//!   [`ConnectionInterface::as_any`]).
//! * `task_id` parameters are the id string. Python also accepts a `TaskResult`
//!   (`hasattr(task_id, "task_id")`); every CPACT caller passes `result.task_id`, which
//!   behaves identically, so that form is not separately represented.

use std::any::Any;

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::value::{PyDict, PyValue};
use indexmap::IndexMap;

use crate::process::PyNum;

use super::constants::{ExecutionMode, TaskResult};

/// `AttributeError: '<Class>' object has no attribute '<attr>'`.
#[must_use]
pub fn no_attribute(class: &str, attr: &str) -> PyException {
    PyException::builtin("AttributeError", format!("'{class}' object has no attribute '{attr}'"))
}

/// `TypeError: <Class>.<method>() got an unexpected keyword argument '<k>'`.
#[must_use]
pub fn unexpected_kwarg(class: &str, method: &str, kwarg: &str) -> PyException {
    PyException::builtin("TypeError", format!("{class}.{method}() got an unexpected keyword argument '{kwarg}'"))
}

/// Keyword arguments of `execute_command(command, **kwargs)` (`None` = not passed).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecKwargs {
    /// `mode=` (Local, SSH).
    pub mode: Option<ExecutionMode>,
    /// `sudo_password=` (Local).
    pub sudo_password: Option<Option<String>>,
    /// `timeout=` (Local, SSH, Redfish): the Python value as passed (`PyValue::None` for
    /// `timeout=None`).
    pub timeout: Option<PyValue>,
    /// `wait=` (Local, SSH).
    pub wait: Option<bool>,
    /// `shell=` (Local).
    pub shell: Option<bool>,
    /// `use_sudo=` (Local, SSH; a recipe value, tested for truthiness).
    pub use_sudo: Option<PyValue>,
    /// `privilege_mode=` (SSH).
    pub privilege_mode: Option<Option<String>>,
    /// `method=` (Redfish).
    pub method: Option<PyValue>,
    /// `data=` (Redfish).
    pub data: Option<PyValue>,
}

impl ExecKwargs {
    /// Names of the passed keywords, in field order.
    #[must_use]
    pub fn passed(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.mode.is_some() {
            out.push("mode");
        }
        if self.sudo_password.is_some() {
            out.push("sudo_password");
        }
        if self.timeout.is_some() {
            out.push("timeout");
        }
        if self.wait.is_some() {
            out.push("wait");
        }
        if self.shell.is_some() {
            out.push("shell");
        }
        if self.use_sudo.is_some() {
            out.push("use_sudo");
        }
        if self.privilege_mode.is_some() {
            out.push("privilege_mode");
        }
        if self.method.is_some() {
            out.push("method");
        }
        if self.data.is_some() {
            out.push("data");
        }
        out
    }

    /// Python's argument binding: the first passed keyword not in `accepted` raises.
    ///
    /// # Errors
    /// `TypeError: <class>.execute_command() got an unexpected keyword argument '<k>'`.
    pub fn reject_unexpected(&self, class: &str, accepted: &[&str]) -> Result<(), PyException> {
        match self.passed().into_iter().find(|k| !accepted.contains(k)) {
            Some(k) => Err(unexpected_kwarg(class, "execute_command", k)),
            None => Ok(()),
        }
    }
}

/// What `execute_command` returns.
#[derive(Debug, Clone, PartialEq)]
pub enum ExecResult {
    /// `None` (SSH: not connected; Local: an unknown `mode`).
    None,
    /// A `TaskResult` (SSH, Local).
    Task(TaskResult),
    /// A dict (Redfish).
    Dict(PyDict),
}

/// What `wait_for_task_with_details` returns.
#[derive(Debug, Clone, PartialEq)]
pub enum TaskDetails {
    /// `wait=False`: `get_task_result_and_details(task_id)` (a dict or `None`).
    Details(Option<PyDict>),
    /// `(stdout, stderr, return_code, status_value)`.
    Tuple { stdout: Option<String>, stderr: Option<String>, return_code: Option<i64>, status: String },
}

/// `class ConnectionInterface(ABC)`. Python reference: cpact/system_connections/base_connection.py:37
///
/// Implementors: `LocalConnection`, `SSHConnection`, `TunnelConnection`,
/// `RedfishConnection`, `TunneledRedfishConnection`.
pub trait ConnectionInterface: Any + Send + Sync {
    /// `type(self).__name__`.
    fn class_name(&self) -> &'static str;

    /// `type(self).__module__` (the CPACT module defining the class). Port addition for
    /// `repr(connection)` in engine log lines; implementors outside CPACT's classes (test
    /// fakes) override it.
    fn py_module(&self) -> &'static str {
        match self.class_name() {
            "LocalConnection" => "cpact.system_connections.local_connection",
            "SSHConnection" => "cpact.system_connections.ssh_connection",
            "RedfishConnection" => "cpact.system_connections.redfish_connection",
            "TunnelConnection" | "TunneledRedfishConnection" => "cpact.system_connections.tunnel_connection",
            // CATCH-ALL: a class outside CPACT's connection modules.
            _ => "__main__",
        }
    }

    /// `repr(connection)` / `str(connection)`: no CPACT connection class defines
    /// `__repr__`/`__str__`, so it is `object.__repr__`, `<module.Class object at 0x…>`,
    /// with this object's address (decision D4).
    fn py_repr(&self) -> String {
        let addr = std::ptr::from_ref(self).cast::<u8>().addr();
        format!(
            "<{}.{} object at {}>",
            self.py_module(),
            self.class_name(),
            cpact_pyshim::py_sys::format_address(addr)
        )
    }

    /// `self` as `Any` (`isinstance` checks, class-specific methods).
    fn as_any(&self) -> &dyn Any;

    /// `self.logger` (`TestLogger().get_logger()`).
    fn logger(&self) -> &Logger;

    /// `connect()` (abstract). `Some(bool)`, or `None` where Python returns `None`.
    ///
    /// # Errors
    /// Exceptions Python lets escape.
    fn connect(&self) -> Result<Option<bool>, PyException>;

    /// `execute_command(command, **kwargs)` (abstract); `command` is the Python value
    /// passed (a `str` in every CPACT call except a non-`str` recipe `step_command`).
    ///
    /// # Errors
    /// Exceptions Python lets escape (unexpected keyword, not connected, `command.strip()`
    /// on a non-`str`, ...).
    fn execute_command(&self, command: &PyValue, kwargs: &ExecKwargs) -> Result<ExecResult, PyException>;

    /// `disconnect()` (abstract).
    ///
    /// # Errors
    /// Exceptions Python lets escape.
    fn disconnect(&self) -> Result<(), PyException>;

    /// `is_connected()` (abstract).
    fn is_connected(&self) -> bool;

    /// `enable_privileged_mode(mode=None)`. Base: warning, `False`; the base signature has
    /// no `mode`, so passing one raises `TypeError`.
    ///
    /// # Errors
    /// The `TypeError` for a `mode` on the base implementation.
    fn enable_privileged_mode(&self, mode: Option<&str>) -> Result<bool, PyException> {
        if mode.is_some() {
            return Err(PyException::builtin(
                "TypeError",
                "ConnectionInterface.enable_privileged_mode() takes 1 positional argument but 2 were given",
            ));
        }
        // Python reference: cpact/system_connections/base_connection.py:88
        self.logger().warning(format!("{} does not support privileged mode", self.class_name()));
        Ok(false)
    }

    /// `disable_privileged_mode()`. Base: no-op.
    fn disable_privileged_mode(&self) {}

    /// `health_check()`. Base: `is_connected()`.
    fn health_check(&self) -> bool {
        self.is_connected()
    }

    // ----------------------------------------------------------------------------------
    // Defined on some classes only (AttributeError elsewhere).
    // ----------------------------------------------------------------------------------

    /// `download_file(remote_path, local_path)` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn download_file(&self, _remote_path: &str, _local_path: &str) -> Result<bool, PyException> {
        Err(no_attribute(self.class_name(), "download_file"))
    }

    /// `upload_file(local_path, remote_path)` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn upload_file(&self, _local_path: &str, _remote_path: &str) -> Result<bool, PyException> {
        Err(no_attribute(self.class_name(), "upload_file"))
    }

    /// `wait_for_task(task_id, timeout=None)` (Local, SSH); `timeout` is the Python value
    /// passed (`PyValue::None` for `None`).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn wait_for_task(&self, _task_id: &str, _timeout: &PyValue) -> Result<Option<TaskResult>, PyException> {
        Err(no_attribute(self.class_name(), "wait_for_task"))
    }

    /// `wait_for_all_tasks(timeout=None)` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn wait_for_all_tasks(&self, _timeout: Option<PyNum>) -> Result<IndexMap<String, TaskResult>, PyException> {
        Err(no_attribute(self.class_name(), "wait_for_all_tasks"))
    }

    /// `get_task_result_and_details(task_id)` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn get_task_result_and_details(&self, _task_id: &str) -> Result<Option<PyDict>, PyException> {
        Err(no_attribute(self.class_name(), "get_task_result_and_details"))
    }

    /// `wait_for_task_with_details(task_id, timeout=None, wait=True)` (Local, SSH);
    /// `timeout` is the Python value passed.
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn wait_for_task_with_details(
        &self,
        _task_id: &str,
        _timeout: &PyValue,
        _wait: bool,
    ) -> Result<TaskDetails, PyException> {
        Err(no_attribute(self.class_name(), "wait_for_task_with_details"))
    }

    /// `get_all_tasks()` (Local, SSH): task id → details dict.
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn get_all_tasks(&self) -> Result<PyDict, PyException> {
        Err(no_attribute(self.class_name(), "get_all_tasks"))
    }

    /// `terminate_task(task_id)` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn terminate_task(&self, _task_id: &str) -> Result<bool, PyException> {
        Err(no_attribute(self.class_name(), "terminate_task"))
    }

    /// `terminate_all_tasks()` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn terminate_all_tasks(&self) -> Result<Vec<String>, PyException> {
        Err(no_attribute(self.class_name(), "terminate_all_tasks"))
    }

    /// `get_task_output(task_id)` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn get_task_output(&self, _task_id: &str) -> Result<Option<TaskResult>, PyException> {
        Err(no_attribute(self.class_name(), "get_task_output"))
    }

    /// `close_task(task_id)` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn close_task(&self, _task_id: &str) -> Result<bool, PyException> {
        Err(no_attribute(self.class_name(), "close_task"))
    }

    /// `close_all_completed_tasks()` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn close_all_completed_tasks(&self) -> Result<Vec<String>, PyException> {
        Err(no_attribute(self.class_name(), "close_all_completed_tasks"))
    }

    /// `cleanup_task(task_id)` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn cleanup_task(&self, _task_id: &str) -> Result<bool, PyException> {
        Err(no_attribute(self.class_name(), "cleanup_task"))
    }

    /// `cleanup_all_tasks()` (Local, SSH).
    ///
    /// # Errors
    /// `AttributeError` on classes without it.
    fn cleanup_all_tasks(&self) -> Result<i64, PyException> {
        Err(no_attribute(self.class_name(), "cleanup_all_tasks"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kwargs_binding() {
        let k = ExecKwargs { timeout: Some(PyValue::None), method: Some(PyValue::Str("GET".into())), ..ExecKwargs::default() };
        assert_eq!(k.passed(), vec!["timeout", "method"]);
        assert!(k.reject_unexpected("RedfishConnection", &["timeout", "method", "data"]).is_ok());
        let e = k.reject_unexpected("LocalConnection", &["mode", "timeout"]).unwrap_err();
        assert_eq!(e.final_line(), "TypeError: LocalConnection.execute_command() got an unexpected keyword argument 'method'");
    }
}
