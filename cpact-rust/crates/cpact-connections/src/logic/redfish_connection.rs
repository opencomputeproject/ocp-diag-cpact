// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/redfish_connection.py` (`RedfishConnection`;
//! `ServerHostnameAdapter` is the `http` boundary's
//! [`HttpSession::mount_server_hostname_adapter`], translated in Phase 2b).
//!
//! Port notes:
//! * Python's dynamic dispatch on `self`: `connect()` calls `self._get_host()`,
//!   `self._get_redfish_port()`, `self._configure_session(session)` (and, through
//!   `_get_tls_verify`, `self._get_host()` again); `health_check()` and
//!   `execute_command()` call `self.is_connected()`. `TunneledRedfishConnection`
//!   overrides those four. They are the hooks of [`RedfishDispatch`]; the methods that
//!   call them take the dispatching object explicitly (`connect_with(this)`,
//!   `health_check_with(this)`, `execute_command_with(this, ...)`), and each class's
//!   [`ConnectionInterface`] impl passes itself, which is what `self` is in Python. The
//!   `*_base` / plain inherent methods are the `RedfishConnection` implementations
//!   (`super()` from the subclass).
//! * `self.session` is a `Mutex<Option<Box<dyn HttpSession>>>`; every Python access of
//!   `self.session` locks it for that access only (a request holds it while it runs, so
//!   concurrent requests on one connection are serialized; Python's `requests.Session`
//!   would run them concurrently: timing only). Accessing `self.session.<attr>` after a
//!   concurrent `disconnect()` raises Python's
//!   `AttributeError: 'NoneType' object has no attribute '<attr>'`, which the
//!   surrounding `except Exception` handles, as in Python.
//! * `session.close()` cannot raise at the boundary ([`HttpSession::close`]), so the
//!   `except Exception: pass` around it in `connect()` has nothing to swallow, and
//!   `disconnect()` cannot raise.
//! * Config values Python formats into URLs/messages (`host`, `redfish_port`) stay
//!   [`PyValue`]s and are formatted with `str()`, so a `"443"` or `443.0` port prints as
//!   Python prints it.
//! * A non-`str` global `Connection.ca_bundle` is converted with `str()` before the
//!   `os.path.exists` check (`cpact_pyshim::py_os_path::exists`) and used as the CA
//!   bundle path (Python hands the object to `os.path.exists`/requests; UNVERIFIED, no
//!   CPACT config does this).

use std::any::Any;
use std::sync::{Arc, Mutex};

use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_str as pystr;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};

use crate::http::{BasicAuth, HttpError, HttpRequest, HttpSession, Method, Response, Verify};
use crate::process::PyNum;
use crate::ssh::SshError;
use crate::tunnel::TunnelError;

use super::base_connection::{ConnectionInterface, ExecKwargs, ExecResult, no_attribute};
use super::connection_config::{ConnectionConfig, RetryPolicy, parse_optional_bool};
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_ops::dict_get;
use cpact_pyshim::py_os_path;
use super::retry::{RetryError, RetryOptions, retry_call};
use super::sys_api::{Boundaries, lock};

/// Any exception an `except Exception` in the Redfish classes can catch. `Display` is
/// `str(e)`.
#[derive(Debug, Clone, thiserror::Error)]
pub enum RedfishError {
    /// requests (boundary).
    #[error(transparent)]
    Http(#[from] HttpError),
    /// sshtunnel (boundary).
    #[error(transparent)]
    Tunnel(#[from] TunnelError),
    /// paramiko host keys (`load_known_host_key`).
    #[error(transparent)]
    Ssh(#[from] SshError),
    /// A Python built-in or other CPACT exception.
    #[error("{}", .0.message)]
    Py(PyException),
}

impl From<PyException> for RedfishError {
    fn from(e: PyException) -> Self {
        Self::Py(e)
    }
}

/// The `timeout=` value requests receives, as the [`HttpRequest`] number the `http`
/// boundary takes (`None`, `int`, `float`). Other Python values cannot reach the
/// boundary; for them this raises what requests/urllib3 2.x raise when they build the
/// connection timeouts (`urllib3.util.timeout.Timeout._validate_timeout` for
/// `connect`, then `socket.settimeout`), checked against the oracle. requests checks
/// the URL first, so a request with both an invalid URL and such a timeout reports the
/// timeout here instead of the URL error (UNVERIFIED: CPACT always builds
/// `{scheme}://{host}:{port}{endpoint}` URLs).
fn requests_timeout(timeout: &PyValue) -> Result<Option<PyNum>, RedfishError> {
    let value_error = |msg: String| RedfishError::Py(PyException::builtin("ValueError", msg));
    let invalid = || value_error(format!("Timeout value connect was {}, but it must be an int, float or None.", py_fmt::str(timeout)));
    match timeout {
        PyValue::None => Ok(None),
        PyValue::Int(i) => Ok(Some(PyNum::Int(*i))),
        PyValue::Float(f) => Ok(Some(PyNum::Float(*f))),
        PyValue::Bool(_) => {
            Err(value_error("Timeout cannot be a boolean value. It must be an int, float or None.".to_owned()))
        }
        PyValue::BigInt(digits) => {
            // `float(value)` (an `OverflowError` escapes urllib3's check), then `value <= 0`,
            // then `socket.settimeout(value)`.
            cpact_pyshim::py_builtins::float(timeout).map_err(|e| RedfishError::Py(e.to_py_exception()))?;
            if digits.starts_with('-') {
                return Err(value_error(format!(
                    "Attempted to set connect timeout to {digits}, but the timeout cannot be set to a value less \
                     than or equal to 0."
                )));
            }
            Err(RedfishError::Py(PyException::builtin("OverflowError", "timestamp too large to convert to C _PyTime_t")))
        }
        // `float(value)` succeeds for a numeric string, then `value <= 0` raises
        // `TypeError`; urllib3 reports both as this `ValueError`.
        // CATCH-ALL: str, list, tuple, dict, date.
        _ => Err(invalid()),
    }
}

impl From<RetryError<RedfishError>> for RedfishError {
    fn from(e: RetryError<RedfishError>) -> Self {
        match e {
            RetryError::Call(e) => e,
            RetryError::Sleep(e) => Self::Py(e),
        }
    }
}

/// The methods `RedfishConnection` calls on `self` that a subclass overrides
/// (`_get_host`, `_get_redfish_port`, `_configure_session`, `is_connected`). The
/// defaults are `RedfishConnection`'s own implementations.
pub trait RedfishDispatch: Send + Sync {
    /// The `RedfishConnection` part of `self`.
    fn redfish(&self) -> &RedfishConnection;

    /// `self._get_host()`.
    ///
    /// # Errors
    /// What an override raises.
    fn dispatch_get_host(&self) -> Result<PyValue, PyException> {
        Ok(self.redfish().get_host())
    }

    /// `self._get_redfish_port()`.
    ///
    /// # Errors
    /// What the implementation raises (`AttributeError` for a non-dict `Connection`).
    fn dispatch_get_redfish_port(&self) -> Result<PyValue, PyException> {
        self.redfish().get_redfish_port()
    }

    /// `self._configure_session(session)` (`None` when `self.session` is `None`).
    ///
    /// # Errors
    /// What an override raises.
    fn dispatch_configure_session(&self, session: Option<&mut dyn HttpSession>) -> Result<(), PyException> {
        RedfishConnection::configure_session(session);
        Ok(())
    }

    /// `self.is_connected()` (truthiness).
    fn dispatch_is_connected(&self) -> bool {
        self.redfish().is_connected_base()
    }
}

/// `class RedfishConnection(ConnectionInterface)`. Python reference: cpact/system_connections/redfish_connection.py:67
pub struct RedfishConnection {
    /// `self.config`.
    pub config: PyDict,
    /// `self.global_config`.
    pub global_config: PyDict,
    /// `self.conn_config`.
    pub conn_config: ConnectionConfig,
    /// `self.session` (`requests.Session` or `None`).
    session: Mutex<Option<Box<dyn HttpSession>>>,
    /// `self.base_url`.
    base_url: Mutex<Option<String>>,
    /// `self.logger`.
    logger: Logger,
    pub(crate) b: Boundaries,
}

impl std::fmt::Debug for RedfishConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedfishConnection")
            .field("conn_config", &self.conn_config.repr())
            .field("base_url", &*lock(&self.base_url))
            .field("connected", &self.is_connected_base())
            .finish_non_exhaustive()
    }
}

/// `str(x)` of an optional string attribute (`None` prints as `None`).
fn str_or_none(v: Option<&str>) -> String {
    v.map_or_else(|| "None".to_owned(), str::to_owned)
}

impl RedfishConnection {
    /// `RedfishConnection.__init__(config, global_config)` without the `Arc` (the
    /// subclass embeds it). Python reference: cpact/system_connections/redfish_connection.py:70
    ///
    /// # Errors
    /// `TestLogger()` initialization and `ConnectionConfig.from_dict` failures.
    pub fn build(config: &PyDict, global_config: &PyDict, b: &Boundaries) -> Result<Self, PyException> {
        // super().__init__(config): self.config, self.connection, self.logger
        let logger = cpact_utils::logger_utils::TestLogger::instance()?.get_logger();
        let conn_config = ConnectionConfig::from_dict(Some(config), None)?;
        Ok(Self {
            config: config.clone(),
            global_config: global_config.clone(),
            conn_config,
            session: Mutex::new(None),
            base_url: Mutex::new(None),
            logger,
            b: b.clone(),
        })
    }

    /// `RedfishConnection(config, global_config)`.
    ///
    /// # Errors
    /// As [`RedfishConnection::build`].
    pub fn new(config: &PyDict, global_config: &PyDict, b: &Boundaries) -> Result<Arc<Self>, PyException> {
        Ok(Arc::new(Self::build(config, global_config, b)?))
    }

    /// `self.logger`.
    #[must_use]
    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    /// `self.base_url`.
    #[must_use]
    pub fn base_url(&self) -> Option<String> {
        lock(&self.base_url).clone()
    }

    /// `self.global_config.get("Connection", {})`.
    fn connection_section(&self) -> PyValue {
        self.global_config.get(&StrKey("Connection")).cloned().unwrap_or_else(|| PyValue::Dict(PyDict::new()))
    }

    /// `self.session.<attr>` access: the session, or `AttributeError` on `None`.
    fn with_session<T>(
        &self,
        attr: &str,
        f: impl FnOnce(&mut dyn HttpSession) -> Result<T, RedfishError>,
    ) -> Result<T, RedfishError> {
        let mut guard = lock(&self.session);
        match guard.as_mut() {
            Some(s) => f(s.as_mut()),
            None => Err(RedfishError::Py(no_attribute("NoneType", attr))),
        }
    }

    /// `self.session.<verb>(url, ...)`.
    fn session_request(&self, attr: &str, req: &HttpRequest) -> Result<Response, RedfishError> {
        self.with_session(attr, |s| s.request(req).map_err(RedfishError::Http))
    }

    /// `RedfishConnection.connect()` with `self` = `this`: establish the session, probe
    /// the service root with retries. Python reference: cpact/system_connections/redfish_connection.py:78
    pub fn connect_with(&self, this: &dyn RedfishDispatch) -> bool {
        match self.connect_body(this) {
            Ok(()) => true,
            Err(e) => {
                // Python reference: cpact/system_connections/redfish_connection.py:117
                self.logger.error(format!("Redfish connection failed: {e}"));
                let mut guard = lock(&self.session);
                if let Some(mut session) = guard.take() {
                    // Python reference: cpact/system_connections/redfish_connection.py:118-122
                    // (`try: close() except Exception: pass`; the boundary's close cannot raise)
                    session.close();
                }
                false
            }
        }
    }

    /// The `try:` body of `connect()`.
    fn connect_body(&self, this: &dyn RedfishDispatch) -> Result<(), RedfishError> {
        let host = py_fmt::str(&this.dispatch_get_host()?);
        let port = py_fmt::str(&this.dispatch_get_redfish_port()?);
        let use_ssl = dict_get(&self.connection_section(), "use_ssl")?.is_none_or(PyValue::is_truthy);

        let protocol = if use_ssl { "https" } else { "http" };
        *lock(&self.base_url) = Some(format!("{protocol}://{host}:{port}"));

        // Python reference: cpact/system_connections/redfish_connection.py:88 (requests.Session())
        *lock(&self.session) = Some(self.b.http.session());
        let verify = self.get_tls_verify(this)?;
        // Python reference: cpact/system_connections/redfish_connection.py:89 (session.verify = ...)
        self.with_session("verify", |s| {
            s.set_verify(verify);
            Ok(())
        })?;
        {
            let mut guard = lock(&self.session);
            let session: Option<&mut dyn HttpSession> = match guard.as_mut() {
                Some(s) => Some(s.as_mut()),
                None => None,
            };
            this.dispatch_configure_session(session)?;
        }

        let username = self.get_username();
        let password = self.get_password();

        if !username.is_empty() && !password.is_empty() {
            // Python reference: cpact/system_connections/redfish_connection.py:96 (HTTPBasicAuth)
            let auth = BasicAuth { username: username.to_owned(), password: password.to_owned() };
            self.with_session("auth", |s| {
                s.set_auth(Some(auth));
                Ok(())
            })?;
        }

        let retry = RetryPolicy::from_config(&self.connection_section())?;

        let probe = || -> Result<Response, RedfishError> {
            let url = format!("{}/redfish/v1/", str_or_none(lock(&self.base_url).as_deref()));
            let req = HttpRequest { method: Method::Get, url, json: None, timeout: Some(PyNum::Int(30)) };
            // Python reference: cpact/system_connections/redfish_connection.py:101
            let response = self.session_request("get", &req)?;
            // Python reference: cpact/system_connections/redfish_connection.py:104
            response.raise_for_status()?;
            Ok(response)
        };

        // Python reference: cpact/system_connections/redfish_connection.py:107-113
        let description = format!("Redfish connect to {host}:{port}");
        retry_call(
            probe,
            &RetryOptions {
                retries: retry.retry_count,
                delay: retry.retry_delay,
                logger: Some(&self.logger),
                description: &description,
                success_predicate: None,
            },
            |_| true,
            |_| false,
            self.b.sys.as_ref(),
        )?;
        // Python reference: cpact/system_connections/redfish_connection.py:114
        self.logger.info(format!("Redfish connection established to {host}:{port}"));
        Ok(())
    }

    /// `RedfishConnection.health_check()` with `self` = `this`: probe the service root;
    /// `True` only on a 2xx response. Python reference: cpact/system_connections/redfish_connection.py:126
    pub fn health_check_with(&self, this: &dyn RedfishDispatch) -> bool {
        if !this.dispatch_is_connected() {
            return false;
        }
        let url = format!("{}/redfish/v1/", str_or_none(lock(&self.base_url).as_deref()));
        let req = HttpRequest { method: Method::Get, url, json: None, timeout: Some(PyNum::Int(10)) };
        // Python reference: cpact/system_connections/redfish_connection.py:131
        match self.session_request("get", &req) {
            Ok(resp) => resp.ok(),
            Err(e) => {
                // Python reference: cpact/system_connections/redfish_connection.py:134
                self.logger.warning(format!("Redfish health check failed: {e}"));
                false
            }
        }
    }

    /// `RedfishConnection.execute_command(command, **kwargs)` with `self` = `this`.
    /// Python reference: cpact/system_connections/redfish_connection.py:137
    ///
    /// # Errors
    /// `ConnectionError("Redfish connection not established")`; every later failure is
    /// returned as the `{"success": False, "error": ..., "status_code": ...}` dict.
    pub fn execute_command_with(
        &self,
        this: &dyn RedfishDispatch,
        command: &PyValue,
        kwargs: &ExecKwargs,
    ) -> Result<PyDict, PyException> {
        if !this.dispatch_is_connected() {
            // Python reference: cpact/system_connections/redfish_connection.py:140
            return Err(PyException::builtin("ConnectionError", "Redfish connection not established"));
        }

        match self.execute_body(command, kwargs) {
            Ok(result) => Ok(result),
            Err(e) => {
                // e.response (when present) is a requests.Response, which has no
                // .get(); read its numeric .status_code attribute instead.
                let status_code = match &e {
                    RedfishError::Http(h) => h.response().map_or(-1, |r| i64::from(r.status_code)),
                    // CATCH-ALL: only requests exceptions carry `.response`.
                    _ => -1,
                };
                let mut out = PyDict::new();
                out.insert(PyKey::str("success"), PyValue::Bool(false));
                out.insert(PyKey::str("error"), PyValue::Str(e.to_string()));
                out.insert(PyKey::str("status_code"), PyValue::Int(status_code));
                Ok(out)
            }
        }
    }

    /// The `try:` body of `execute_command`.
    fn execute_body(&self, command: &PyValue, kwargs: &ExecKwargs) -> Result<PyDict, RedfishError> {
        let method = match &kwargs.method {
            None => "GET".to_owned(),
            Some(PyValue::Str(m)) => cpact_pyshim::py_str::upper(m),
            Some(other) => return Err(RedfishError::Py(no_attribute(other.tp_name(), "upper"))),
        };
        let endpoint = command; // For Redfish, command is typically an endpoint
        let data = match &kwargs.data {
            None | Some(PyValue::None) => None,
            Some(v) => Some(v.clone()),
        };

        let url = format!("{}{}", str_or_none(lock(&self.base_url).as_deref()), py_fmt::str(endpoint));
        // `kwargs.get("timeout", 30)`: the value reaches requests as passed.
        let timeout = kwargs.timeout.clone().unwrap_or(PyValue::Int(30));

        // Python reference: cpact/system_connections/redfish_connection.py:149-164
        let (verb, attr, json) = match method.as_str() {
            "GET" => (Method::Get, "get", None),
            "POST" => (Method::Post, "post", data),
            "PUT" => (Method::Put, "put", data),
            "PATCH" => (Method::Patch, "patch", data),
            "DELETE" => (Method::Delete, "delete", None),
            // CATCH-ALL: any other verb.
            _ => {
                // Python reference: cpact/system_connections/redfish_connection.py:166
                return Err(RedfishError::Py(PyException::builtin(
                    "ValueError",
                    format!("Unsupported HTTP method: {method}"),
                )));
            }
        };
        // `self.session.<verb>(...)`: the attribute lookup, then requests' timeout checks.
        let response = self.with_session(attr, |s| {
            let timeout = requests_timeout(&timeout)?;
            s.request(&HttpRequest { method: verb, url, json, timeout }).map_err(RedfishError::Http)
        })?;

        // Python reference: cpact/system_connections/redfish_connection.py:168-171
        let body = if response.content.0.is_empty() {
            PyValue::Dict(PyDict::new())
        } else {
            match response.json() {
                Ok(v) => v,
                Err(e) if e.is_value_error() => {
                    let mut raw = PyDict::new();
                    raw.insert(PyKey::str("raw"), PyValue::Str(response.text()));
                    PyValue::Dict(raw)
                }
                Err(e) => return Err(RedfishError::Py(PyException::builtin("RecursionError", e.to_string()))),
            }
        };

        let headers: PyDict =
            response.headers().into_iter().map(|(k, v)| (PyKey::str(k), PyValue::Str(v))).collect();
        let mut result = PyDict::new();
        result.insert(PyKey::str("success"), PyValue::Bool(response.ok()));
        result.insert(PyKey::str("status_code"), PyValue::Int(i64::from(response.status_code)));
        result.insert(PyKey::str("response"), body);
        result.insert(PyKey::str("headers"), PyValue::Dict(headers));
        if !response.ok() {
            // Python reference: cpact/system_connections/redfish_connection.py:180
            let text = format!("HTTP {} {}", response.status_code, response.reason);
            result.insert(PyKey::str("error"), PyValue::Str(pystr::strip(&text).to_owned()));
        }
        Ok(result)
    }

    /// `RedfishConnection.disconnect()`: close the session.
    /// Python reference: cpact/system_connections/redfish_connection.py:193
    pub fn disconnect_base(&self) {
        let mut guard = lock(&self.session);
        if let Some(mut session) = guard.take() {
            // Python reference: cpact/system_connections/redfish_connection.py:196
            session.close();
        }
    }

    /// `RedfishConnection.is_connected()`: `self.session is not None`.
    /// Python reference: cpact/system_connections/redfish_connection.py:199
    #[must_use]
    pub fn is_connected_base(&self) -> bool {
        lock(&self.session).is_some()
    }

    /// `RedfishConnection._get_host()`. Python reference: cpact/system_connections/redfish_connection.py:203
    #[must_use]
    pub fn get_host(&self) -> PyValue {
        PyValue::Str(self.conn_config.host.clone())
    }

    /// `_get_tls_verify()` with `self` = `this`: `False`, `True` or the CA bundle path.
    /// Per-section `<prefix>_verify_ssl` / `<prefix>_ca_bundle` override the global
    /// `Connection.verify_ssl` / `Connection.ca_bundle`; verification is on by default.
    /// Python reference: cpact/system_connections/redfish_connection.py:207
    ///
    /// # Errors
    /// `ValueError` (invalid boolean), `AttributeError` (non-dict `Connection`),
    /// `FileNotFoundError` (missing CA bundle), what `this._get_host()` raises.
    pub fn get_tls_verify(&self, this: &dyn RedfishDispatch) -> Result<Verify, PyException> {
        let section = self.connection_section();
        let global_conn = if section.is_truthy() { section } else { PyValue::Dict(PyDict::new()) };
        let mut verify = parse_optional_bool(&self.conn_config.verify_ssl)?;
        if verify.is_none() {
            verify = parse_optional_bool(dict_get(&global_conn, "verify_ssl")?.unwrap_or(&PyValue::None))?;
        }
        let verify = verify.unwrap_or(true);

        if !verify {
            let host = py_fmt::str(&this.dispatch_get_host()?);
            // Python reference: cpact/system_connections/redfish_connection.py:223-227
            self.logger.warning(format!(
                "TLS certificate verification is DISABLED for Redfish host {host} (verify_ssl=false). Credentials \
                 sent to this host can be intercepted; configure ca_bundle instead where possible."
            ));
            return Ok(Verify::Bool(false));
        }

        let ca_bundle = if self.conn_config.ca_bundle.is_empty() {
            dict_get(&global_conn, "ca_bundle")?.cloned().unwrap_or_else(|| PyValue::Str(String::new()))
        } else {
            PyValue::Str(self.conn_config.ca_bundle.clone())
        };
        if ca_bundle.is_truthy() {
            let path = py_fmt::str(&ca_bundle);
            if !py_os_path::exists(&path) {
                // Python reference: cpact/system_connections/redfish_connection.py:233
                return Err(PyException::builtin("FileNotFoundError", format!("Redfish ca_bundle not found: {path}")));
            }
            return Ok(Verify::Path(path));
        }
        Ok(Verify::Bool(true))
    }

    /// `RedfishConnection._configure_session(session)`: hook for subclasses to customise
    /// the session before the first request (no-op here).
    /// Python reference: cpact/system_connections/redfish_connection.py:237
    pub fn configure_session(_session: Option<&mut dyn HttpSession>) {}

    /// `RedfishConnection._get_redfish_port()`: the section's `<prefix>_redfish_port`,
    /// else `Connection.redfish_port` (raw value), else 443.
    /// Python reference: cpact/system_connections/redfish_connection.py:240
    ///
    /// # Errors
    /// `AttributeError` for a non-dict `Connection`.
    pub fn get_redfish_port(&self) -> Result<PyValue, PyException> {
        let prefix = &self.conn_config.prefix;
        if !prefix.is_empty() && self.config.get(&StrKey(&format!("{prefix}_redfish_port"))).is_some() {
            return Ok(PyValue::Int(self.conn_config.redfish_port));
        }
        Ok(dict_get(&self.connection_section(), "redfish_port")?.cloned().unwrap_or(PyValue::Int(443)))
    }

    /// `RedfishConnection._get_username()`. Python reference: cpact/system_connections/redfish_connection.py:246
    #[must_use]
    pub fn get_username(&self) -> &str {
        &self.conn_config.username
    }

    /// `RedfishConnection._get_password()`. Python reference: cpact/system_connections/redfish_connection.py:250
    #[must_use]
    pub fn get_password(&self) -> &str {
        &self.conn_config.password
    }
}

impl RedfishDispatch for RedfishConnection {
    fn redfish(&self) -> &RedfishConnection {
        self
    }
}

impl ConnectionInterface for RedfishConnection {
    fn class_name(&self) -> &'static str {
        "RedfishConnection"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn logger(&self) -> &Logger {
        &self.logger
    }

    fn connect(&self) -> Result<Option<bool>, PyException> {
        Ok(Some(self.connect_with(self)))
    }

    fn execute_command(&self, command: &PyValue, kwargs: &ExecKwargs) -> Result<ExecResult, PyException> {
        self.execute_command_with(self, command, kwargs).map(ExecResult::Dict)
    }

    fn disconnect(&self) -> Result<(), PyException> {
        self.disconnect_base();
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.is_connected_base()
    }

    fn health_check(&self) -> bool {
        self.health_check_with(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_display_is_python_str() {
        let e = RedfishError::Py(PyException::builtin("KeyError", "'nodemanager_host'"));
        assert_eq!(e.to_string(), "'nodemanager_host'");
        let e: RedfishError = RetryError::Sleep(PyException::builtin("ValueError", "x")).into();
        assert_eq!(e.to_string(), "x");
        assert_eq!(str_or_none(None), "None");
    }
}
