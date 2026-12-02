// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/utils/docker_executor.py` (`_quote_windows_arg`,
//! `validate_container_name`, `validate_image`, `quote_command`, `DockerExecutor`).
//!
//! Port notes:
//! * The module regexes go through `cpact_pyshim::py_re` (Python's `$` also matches
//!   before a trailing newline, so `"name\n"` is a valid container name, as in CPACT).
//! * Step values are recipe values ([`PyValue`]); validation reproduces the
//!   `isinstance(name, str)` checks and `{name!r}` texts. The connection name/type reach
//!   `ConnectionFactory.get_connection`; values that are not `str` raise what the factory
//!   would (`AttributeError: '<type>' object has no attribute 'lower'`).
//! * `docker.from_env()` is the injected [`DockerApi`]; `time.sleep` is the injected
//!   [`super::sys_api::SysApi`] (both from [`ConnectionFactory::default_boundaries`]
//!   unless given with [`DockerExecutor::with_boundaries`]).
//! * `duration` (`time.sleep(duration)`) is the recipe value as passed (`None` raises
//!   `TypeError`, [`super::sys_api::sleep_arg`]).

use std::sync::{Arc, Mutex, OnceLock};

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_re::{self, Flags, Regex};
use cpact_pyshim::py_str;
use cpact_pyshim::value::{PyDict, PyValue, StrKey};
use cpact_utils::logger_utils::TestLogger;

use super::base_connection::{ConnectionInterface, ExecKwargs, ExecResult};
use super::connection_factory::ConnectionFactory;
use super::constants::ExecutionMode;
use super::local_connection::LocalConnection;
use super::shlex;
use super::sys_api::{Boundaries, lock, sleep_arg};
use crate::docker::DockerApi;

/// `_CONTAINER_NAME_RE`. Python reference: cpact/utils/docker_executor.py:49
pub const CONTAINER_NAME_PATTERN: &str = r"^[A-Za-z0-9][A-Za-z0-9_.-]*$";
/// `_IMAGE_REF_RE`. Python reference: cpact/utils/docker_executor.py:51
pub const IMAGE_REF_PATTERN: &str = r"^[A-Za-z0-9][A-Za-z0-9._/:@-]*$";
/// `_SHELL_PATH_RE`. Python reference: cpact/utils/docker_executor.py:52
pub const SHELL_PATH_PATTERN: &str = r"^[A-Za-z0-9_./-]+$";
/// `_MANAGED_LABEL`. Python reference: cpact/utils/docker_executor.py:55
pub const MANAGED_LABEL: &str = "cpact.managed=true";
/// `_CMD_UNQUOTABLE_RE`. Python reference: cpact/utils/docker_executor.py:58
pub const CMD_UNQUOTABLE_PATTERN: &str = r#"["%\r\n]"#;
/// `_CMD_SAFE_ARG_RE`. Python reference: cpact/utils/docker_executor.py:59
pub const CMD_SAFE_ARG_PATTERN: &str = r"^[A-Za-z0-9_./:=,@+\\-]+$";
/// The trailing-backslash rule of `_quote_windows_arg`.
const TRAILING_BACKSLASHES: &str = r"(\\+)$";

fn compiled(slot: &'static OnceLock<Option<Regex>>, pattern: &str) -> Result<&'static Regex, PyException> {
    slot.get_or_init(|| Regex::new(pattern, Flags::NONE).ok())
        .as_ref()
        .ok_or_else(|| PyException::builtin("RuntimeError", format!("cannot compile {pattern}")))
}

/// `re.match(pattern, s) is not None`.
fn matches(slot: &'static OnceLock<Option<Regex>>, pattern: &str, s: &str) -> Result<bool, PyException> {
    compiled(slot, pattern)?.match_(s).map(|m| m.is_some()).map_err(|e| py_re::re_exception(&e))
}

static CONTAINER_NAME_RE: OnceLock<Option<Regex>> = OnceLock::new();
static IMAGE_REF_RE: OnceLock<Option<Regex>> = OnceLock::new();
static SHELL_PATH_RE: OnceLock<Option<Regex>> = OnceLock::new();
static CMD_UNQUOTABLE_RE: OnceLock<Option<Regex>> = OnceLock::new();
static CMD_SAFE_ARG_RE: OnceLock<Option<Regex>> = OnceLock::new();
static TRAILING_BACKSLASHES_RE: OnceLock<Option<Regex>> = OnceLock::new();

/// `_quote_windows_arg(arg)`. Python reference: cpact/utils/docker_executor.py:62
///
/// # Errors
/// `ValueError` for `"`, `%` and newlines.
pub fn quote_windows_arg(arg: &str) -> Result<String, PyException> {
    let unquotable = compiled(&CMD_UNQUOTABLE_RE, CMD_UNQUOTABLE_PATTERN)?
        .search(arg)
        .map_err(|e| py_re::re_exception(&e))?
        .is_some();
    if unquotable {
        // Python reference: cpact/utils/docker_executor.py:64
        return Err(PyException::builtin(
            "ValueError",
            format!(
                "Argument {} cannot be safely quoted for cmd.exe (double quotes, % and newlines are not supported)",
                py_fmt::str_repr(arg)
            ),
        ));
    }
    if matches(&CMD_SAFE_ARG_RE, CMD_SAFE_ARG_PATTERN, arg)? {
        return Ok(arg.to_owned());
    }
    // Inside "..." cmd.exe treats & | < > ^ ( ) literally; trailing backslashes must be
    // doubled so they don't escape the closing quote (MSVC rules).
    let doubled =
        compiled(&TRAILING_BACKSLASHES_RE, TRAILING_BACKSLASHES)?.sub(r"\1\1", arg, 0).map_err(|e| py_re::re_exception(&e))?;
    Ok(format!("\"{doubled}\""))
}

/// `validate_container_name(name)`. Python reference: cpact/utils/docker_executor.py:75
///
/// # Errors
/// `ValueError: Invalid container_name <repr>: must match [A-Za-z0-9][A-Za-z0-9_.-]*`.
pub fn validate_container_name(name: &PyValue) -> Result<String, PyException> {
    if let PyValue::Str(n) = name
        && matches(&CONTAINER_NAME_RE, CONTAINER_NAME_PATTERN, n)?
    {
        return Ok(n.clone());
    }
    Err(PyException::builtin(
        "ValueError",
        format!("Invalid container_name {}: must match [A-Za-z0-9][A-Za-z0-9_.-]*", py_fmt::repr(name)),
    ))
}

/// `validate_image(image)`. Python reference: cpact/utils/docker_executor.py:84
///
/// # Errors
/// `ValueError: Invalid container_image <repr>: only letters, digits and ._/:@- are allowed`.
pub fn validate_image(image: &PyValue) -> Result<String, PyException> {
    if let PyValue::Str(i) = image
        && matches(&IMAGE_REF_RE, IMAGE_REF_PATTERN, i)?
    {
        return Ok(i.clone());
    }
    Err(PyException::builtin(
        "ValueError",
        format!("Invalid container_image {}: only letters, digits and ._/:@- are allowed", py_fmt::repr(image)),
    ))
}

/// `quote_command(args, connection)`: `cmd.exe` quoting on a Windows
/// `LocalConnection`, `shlex.quote` otherwise. Python reference: cpact/utils/docker_executor.py:93
///
/// # Errors
/// `ValueError` from [`quote_windows_arg`].
pub fn quote_command(args: &[String], connection: &dyn ConnectionInterface) -> Result<String, PyException> {
    if LocalConnection::from_dyn(connection).is_some_and(LocalConnection::is_windows) {
        let quoted: Result<Vec<String>, PyException> = args.iter().map(|a| quote_windows_arg(a)).collect();
        return Ok(quoted?.join(" "));
    }
    Ok(args.iter().map(|a| shlex::quote(a)).collect::<Vec<_>>().join(" "))
}

/// A docker CLI command: an argument list (quoted for the target shell) or a string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerCommand {
    Str(String),
    List(Vec<String>),
}

/// `self.docker_steps.get(key, default)`.
fn step_get(steps: &PyDict, key: &str, default: PyValue) -> PyValue {
    steps.get(&StrKey(key)).cloned().unwrap_or(default)
}

fn s(v: &str) -> PyValue {
    PyValue::Str(v.to_owned())
}

/// The exception `ConnectionFactory.get_connection(name, type)` raises for non-`str`
/// arguments (`_resolve_type_key`: `connection_type.lower()` before
/// `connection_name.lower()`; `self.config.get(name)` first for an unhashable name).
fn non_str_connection_error(name: &PyValue, ctype: &PyValue) -> PyException {
    if !name.is_hashable() {
        return PyException::builtin("TypeError", format!("unhashable type: '{}'", name.tp_name()));
    }
    let culprit = if matches!(ctype, PyValue::Str(_)) { name } else { ctype };
    PyException::builtin("AttributeError", format!("'{}' object has no attribute 'lower'", culprit.tp_name()))
}

/// `class DockerExecutor`. Python reference: cpact/utils/docker_executor.py:104
pub struct DockerExecutor {
    /// `self.docker_steps`.
    pub docker_steps: PyDict,
    /// `self.docker_index`.
    pub docker_index: PyValue,
    /// `self.container_id` (`None` until `load_docker`).
    container_id: Mutex<Option<String>>,
    /// `self.use_sudo` (the step value).
    use_sudo: Mutex<PyValue>,
    logger: Logger,
    docker: Arc<dyn DockerApi>,
    boundaries: Boundaries,
}

impl std::fmt::Debug for DockerExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DockerExecutor").field("docker_index", &self.docker_index).finish_non_exhaustive()
    }
}

impl DockerExecutor {
    /// `DockerExecutor(step_data, step_index)`. Python reference: cpact/utils/docker_executor.py:105
    ///
    /// # Errors
    /// `TestLogger()` initialization failures.
    pub fn new(step_data: &PyDict, step_index: PyValue) -> Result<Self, PyException> {
        Self::with_boundaries(step_data, step_index, ConnectionFactory::default_boundaries())
    }

    /// [`DockerExecutor::new`] with explicit boundaries (`docker`, `sys`).
    ///
    /// # Errors
    /// `TestLogger()` initialization failures.
    pub fn with_boundaries(step_data: &PyDict, step_index: PyValue, b: Boundaries) -> Result<Self, PyException> {
        Ok(Self {
            docker_steps: step_data.clone(),
            docker_index: step_index,
            container_id: Mutex::new(None),
            use_sudo: Mutex::new(PyValue::Bool(false)),
            logger: TestLogger::instance()?.get_logger(),
            docker: Arc::clone(&b.docker),
            boundaries: b,
        })
    }

    /// `self.container_id`.
    #[must_use]
    pub fn container_id(&self) -> Option<String> {
        lock(&self.container_id).clone()
    }

    /// `self.use_sudo`.
    #[must_use]
    pub fn use_sudo(&self) -> PyValue {
        lock(&self.use_sudo).clone()
    }

    /// `self.logger`.
    #[must_use]
    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    /// `load_docker()`: start the container (`docker run -dit --label … --name … image`).
    /// Python reference: cpact/utils/docker_executor.py:120
    ///
    /// # Errors
    /// `ValueError` from validation, `RuntimeError("Failed to start container: …")`, and
    /// what `execute` lets escape.
    pub fn load_docker(&self) -> Result<(), PyException> {
        let container_name = validate_container_name(&step_get(&self.docker_steps, "container_name", s("prime95-test")))?;
        let container_image = validate_image(&step_get(&self.docker_steps, "container_image", s("prime95-stress")))?;
        let connection_name = step_get(&self.docker_steps, "connection", s("Inband"));
        let connection_type = step_get(&self.docker_steps, "connection_type", s("ssh"));
        let container_location = step_get(&self.docker_steps, "container_location", s("local"));
        let use_sudo = step_get(&self.docker_steps, "use_sudo", PyValue::Bool(false));
        *lock(&self.use_sudo) = use_sudo.clone();
        // Python reference: cpact/utils/docker_executor.py:143
        self.logger.info(format!("\n\u{1f680} Starting container: {container_name}"));
        let start_cmd: Vec<String> = ["docker", "run", "-dit", "--label", MANAGED_LABEL, "--name"]
            .iter()
            .map(|a| (*a).to_owned())
            .chain([container_name, container_image])
            .collect();
        self.logger.info(format!("Executing command to start container: {}", start_cmd.join(" ")));
        let (container_id, err) =
            self.execute(&DockerCommand::List(start_cmd), &container_location, &connection_name, &connection_type, &use_sudo)?;
        *lock(&self.container_id) = Some(container_id.clone());
        self.logger.info(format!("Container ID: {container_id}"));
        let err_text = err.clone().unwrap_or_else(|| "None".to_owned());
        if err.as_deref().is_some_and(|e| !e.is_empty()) || container_id.is_empty() {
            // Python reference: cpact/utils/docker_executor.py:159
            self.logger.error(format!("Failed to start container: {err_text}"));
            return Err(PyException::builtin("RuntimeError", format!("Failed to start container: {err_text}")));
        }
        self.logger.info(format!("Container started with ID: {container_id}"));
        Ok(())
    }

    /// `execute_command(command, shell="/bin/bash", container_name="",
    /// container_location="local", connection_name=None, connection_type=None,
    /// duration=30, use_sudo=False)` → `(output, ok, message)`.
    /// Python reference: cpact/utils/docker_executor.py:164
    ///
    /// # Errors
    /// `TypeError` for a non-`str` shell, `time.sleep` errors and what `execute` lets
    /// escape.
    #[expect(clippy::too_many_arguments, reason = "mirrors the Python signature")]
    pub fn execute_command(
        &self,
        command: &str,
        shell: &PyValue,
        container_name: &PyValue,
        container_location: &PyValue,
        connection_name: &PyValue,
        connection_type: &PyValue,
        duration: &PyValue,
        use_sudo: &PyValue,
    ) -> Result<(String, bool, String), PyException> {
        let shell_text = match shell {
            PyValue::Str(x) => x.clone(),
            PyValue::None => String::new(),
            other if !other.is_truthy() => String::new(),
            other => {
                return Err(PyException::builtin(
                    "TypeError",
                    format!("expected string or bytes-like object, got '{}'", other.tp_name()),
                ));
            }
        };
        if !matches(&SHELL_PATH_RE, SHELL_PATH_PATTERN, &shell_text)? {
            return Ok((String::new(), false, format!("Invalid shell {}", py_fmt::repr(shell))));
        }
        let container_name = match validate_container_name(container_name) {
            Ok(n) => n,
            Err(e) => return Ok((String::new(), false, e.message)),
        };

        let args: Vec<String> =
            vec!["docker".to_owned(), "exec".to_owned(), container_name, shell_text, "-c".to_owned(), command.to_owned()];
        let (output, error) =
            self.execute(&DockerCommand::List(args.clone()), container_location, connection_name, connection_type, use_sudo)?;
        if let Some(error) = error.filter(|e| !e.is_empty()) {
            // Python reference: cpact/utils/docker_executor.py:195
            self.logger.error(format!("Error executing command: {error}"));
            return Ok((String::new(), false, format!("Error executing command: {error}")));
        }
        // `time.sleep(duration)` (a recipe value; `None` raises `TypeError`).
        self.boundaries.sys.sleep(sleep_arg(duration)?)?;
        self.logger.info(format!("Command executed successfully: {}", args.join(" ")));
        self.logger.debug(format!("Command output: {output}"));
        Ok((output, true, "Command executed successfully".to_owned()))
    }

    /// `stop_container()`: `docker stop` then `docker rm`.
    /// Python reference: cpact/utils/docker_executor.py:202
    ///
    /// # Errors
    /// `ValueError` from validation and what `execute` lets escape.
    pub fn stop_container(&self) -> Result<(), PyException> {
        let container_name = validate_container_name(&step_get(&self.docker_steps, "container_name", s("prime95-test")))?;
        let connection_name = step_get(&self.docker_steps, "connection", s("Inband"));
        let connection_type = step_get(&self.docker_steps, "connection_type", s("ssh"));
        let container_location = step_get(&self.docker_steps, "container_location", s("local"));
        let use_sudo = self.use_sudo();
        let cid = self.container_id().unwrap_or_else(|| "None".to_owned());
        // Python reference: cpact/utils/docker_executor.py:210
        self.logger.info(format!("\u{1f6d1} Stopping container: {cid}"));
        self.execute(
            &DockerCommand::List(vec!["docker".to_owned(), "stop".to_owned(), container_name.clone()]),
            &container_location,
            &connection_name,
            &connection_type,
            &use_sudo,
        )?;
        self.logger.info(format!("Container {container_name} stopped."));
        self.execute(
            &DockerCommand::List(vec!["docker".to_owned(), "rm".to_owned(), container_name.clone()]),
            &container_location,
            &connection_name,
            &connection_type,
            &use_sudo,
        )?;
        self.logger.info(format!("Container {container_name} removed."));
        Ok(())
    }

    /// `stop_all_containers()`: stop and remove every CPACT-labelled container through
    /// the Docker SDK. Python reference: cpact/utils/docker_executor.py:228
    ///
    /// # Errors
    /// `RuntimeError(f"Error stopping containers: {e}")` for any SDK exception.
    pub fn stop_all_containers(&self) -> Result<(), PyException> {
        // Python reference: cpact/utils/docker_executor.py:230
        self.logger.info("\u{1f6d1} Stopping all CPACT-managed containers.");
        let run = || -> Result<(), crate::docker::DockerError> {
            // Python reference: cpact/utils/docker_executor.py:232 (docker.from_env())
            let client = self.docker.from_env()?;
            // filters={"label": _MANAGED_LABEL}
            for container in client.list(&[("label".to_owned(), MANAGED_LABEL.to_owned())])? {
                self.logger.info(format!("Stopping container: {}", container.name));
                client.stop(&container)?;
                client.remove(&container)?;
                self.logger.info(format!("Container {} stopped and removed.", container.name));
            }
            Ok(())
        };
        run().map_err(|e| {
            // Python reference: cpact/utils/docker_executor.py:239
            self.logger.error(format!("Error stopping containers: {e}"));
            PyException::builtin("RuntimeError", format!("Error stopping containers: {e}"))
        })
    }

    /// `execute(command, container_location="local", connection_name=None,
    /// connection_type=None, use_sudo=False)` → `(stdout, error)`; `error` is `None` on
    /// success. Python reference: cpact/utils/docker_executor.py:242
    ///
    /// # Errors
    /// What `ConnectionFactory.get_connection`, `connect` and `execute_command` raise.
    pub fn execute(
        &self,
        command: &DockerCommand,
        _container_location: &PyValue,
        connection_name: &PyValue,
        connection_type: &PyValue,
        use_sudo: &PyValue,
    ) -> Result<(String, Option<String>), PyException> {
        // Python reference: cpact/utils/docker_executor.py:256
        self.logger.info(format!(
            "Using connection: {} of type {}",
            py_fmt::str(connection_name),
            py_fmt::str(connection_type)
        ));
        let factory = ConnectionFactory::instance();
        let (PyValue::Str(name), PyValue::Str(ctype)) = (connection_name, connection_type) else {
            return Err(non_str_connection_error(connection_name, connection_type));
        };
        let connection = factory.get_connection(name, ctype)?;
        // `if not connection:` — connection objects are always truthy.
        if !connection.is_connected() {
            self.logger.info(format!("Connecting to {name} of type {ctype}."));
            if !connection.connect()?.unwrap_or(false) {
                let msg = format!("Failed to connect to {name} of type {ctype}.");
                self.logger.error(&msg);
                return Ok((String::new(), Some(msg)));
            }
        }

        let command = match command {
            DockerCommand::Str(c) => c.clone(),
            DockerCommand::List(args) => match quote_command(args, connection.as_ref()) {
                Ok(c) => c,
                Err(e) => {
                    self.logger.error(&e.message);
                    return Ok((String::new(), Some(e.message)));
                }
            },
        };
        self.logger.info(format!("Executing docker command: {command}"));
        let kwargs =
            ExecKwargs { mode: Some(ExecutionMode::Synchronous), use_sudo: Some(use_sudo.clone()), ..ExecKwargs::default() };
        let result = connection.execute_command(&PyValue::Str(command), &kwargs)?;
        // getattr(result, "stdout", "") / getattr(result, "return_code", None)
        let (stdout, return_code, stderr) = match &result {
            ExecResult::Task(t) => (t.stdout.clone().unwrap_or_default(), t.return_code, t.stderr.clone().unwrap_or_default()),
            ExecResult::None | ExecResult::Dict(_) => (String::new(), None, String::new()),
        };
        let stdout = py_str::strip(&stdout).to_owned();
        if let Some(rc) = return_code.filter(|rc| *rc != 0) {
            let stderr = py_str::strip(&stderr).to_owned();
            return Ok((stdout, Some(if stderr.is_empty() { format!("exit code {rc}") } else { stderr })));
        }
        Ok((stdout, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_quoting() {
        assert_eq!(quote_windows_arg("abc-1.2").unwrap(), "abc-1.2");
        assert_eq!(quote_windows_arg("a b\\\\").unwrap(), "\"a b\\\\\\\\\"");
        assert_eq!(quote_windows_arg("a&b").unwrap(), "\"a&b\"");
        assert_eq!(
            quote_windows_arg("50%").unwrap_err().message,
            "Argument '50%' cannot be safely quoted for cmd.exe (double quotes, % and newlines are not supported)"
        );
    }

    #[test]
    fn validation() {
        assert_eq!(validate_container_name(&s("ok_1.2-x")).unwrap(), "ok_1.2-x");
        assert_eq!(validate_container_name(&s("ok\n")).unwrap(), "ok\n");
        assert_eq!(
            validate_container_name(&PyValue::Int(3)).unwrap_err().message,
            "Invalid container_name 3: must match [A-Za-z0-9][A-Za-z0-9_.-]*"
        );
        assert!(validate_image(&s("reg:5000/repo/img:tag@sha256:abc")).is_ok());
        assert!(validate_image(&s("img;rm")).is_err());
    }
}
