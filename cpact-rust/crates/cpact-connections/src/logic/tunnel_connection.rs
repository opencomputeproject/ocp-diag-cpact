// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/tunnel_connection.py`, class
//! `TunnelConnection` (`TunneledRedfishConnection` is in
//! [`super::tunneled_redfish_connection`]).
//!
//! `TunnelConnection(SSHConnection)` owns its [`SshConnection`] (the `super()` part) and
//! registers itself as that object's overriding "outer self" ([`SshOverrides`]), so
//! `SSHConnection`'s internal `self.connect()` / `self.disconnect()` /
//! `self.is_connected()` / `self._get_host()` / `self._get_ssh_port()` reach the
//! overrides here, as Python's method resolution does. Everything not overridden
//! (`execute_command`, the task APIs, privileged mode, files, `health_check`) is the
//! `SshConnection`'s.
//!
//! Port notes:
//! * `SSHTunnelForwarder(...)` is the sshtunnel boundary ([`TunnelApi::forwarder`]). Its
//!   constructor's address checks (`check_address`: `IP is not a string (...)`,
//!   `PORT is not a number`, `PORT < 0 (...)`) run here on the raw config values before
//!   the boundary call, because the boundary takes typed `(String, u16)` addresses. A
//!   port above 65535 is UNVERIFIED (sshtunnel accepts it; the bind/connect fails later).
//! * The tunnel `stop()` cannot fail at the boundary, so the
//!   `except Exception as e: warning("Error stopping ... tunnel: {e}")` blocks are
//!   unreachable.

use std::any::Any;
use std::sync::{Arc, Mutex, Weak};

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use indexmap::IndexMap;

use crate::process::PyNum;
use crate::ssh::PKey;
use crate::tunnel::{ForwarderParams, TunnelApi, TunnelError, TunnelForwarder};

use super::base_connection::{ConnectionInterface, ExecKwargs, ExecResult, TaskDetails};
use super::connection_config::{RetryPolicy, TunnelAgentConfig};
use super::constants::TaskResult;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_ops::{dict_get, int_c_long};
use super::retry::{RetryOptions, retry_call};
use super::ssh_client::load_known_host_key;
use super::ssh_connection::{SshConnError, SshConnection, SshOverrides};
use super::sys_api::{Boundaries, lock};

/// sshtunnel 0.5.1 `check_host(host)`: `assert isinstance(host, string_types), 'IP is not a
/// string ({type(host).__name__})'`.
///
/// # Errors
/// That `AssertionError`.
pub(crate) fn check_host(host: &PyValue) -> Result<String, PyException> {
    match host {
        PyValue::Str(h) => Ok(h.clone()),
        // CATCH-ALL: not a str.
        other => Err(PyException::builtin("AssertionError", format!("IP is not a string ({})", other.type_name()))),
    }
}

/// sshtunnel 0.5.1 `check_port(port)`: `assert isinstance(port, int), 'PORT is not a
/// number'`, `assert port >= 0, 'PORT < 0 ({port})'` (any Python int; oracle:
/// `check_port(10**20)` passes, `check_port(-10**20)` raises `PORT < 0
/// (-100000000000000000000)`), then the typed boundary's 16-bit range.
///
/// # Errors
/// The `AssertionError`s; `OverflowError` for a port above 65535, which sshtunnel accepts
/// and the later `bind`/`connect` rejects (UNVERIFIED text and timing).
pub(crate) fn check_port(port: &PyValue) -> Result<u16, PyException> {
    let negative = match port {
        PyValue::Int(i) => *i < 0,
        PyValue::BigInt(d) => d.starts_with('-'),
        PyValue::Bool(_) => false,
        // CATCH-ALL: `isinstance(port, int)` is false.
        _ => return Err(PyException::builtin("AssertionError", "PORT is not a number")),
    };
    if negative {
        return Err(PyException::builtin("AssertionError", format!("PORT < 0 ({})", py_fmt::str(port))));
    }
    let n = match port {
        PyValue::Int(i) => u16::try_from(*i).ok(),
        PyValue::Bool(b) => Some(u16::from(*b)),
        // CATCH-ALL: a big int.
        _ => None,
    };
    n.ok_or_else(|| PyException::builtin("OverflowError", "getsockaddrarg: port must be 0-65535."))
}

/// sshtunnel's `check_address((host, port))`.
///
/// # Errors
/// As [`check_host`] / [`check_port`].
pub(crate) fn check_address(host: &PyValue, port: &PyValue) -> Result<(String, u16), PyException> {
    let h = check_host(host)?;
    let p = check_port(port)?;
    Ok((h, p))
}

/// `SSHTunnelForwarder(ssh_address_or_host=(agent.host, agent.ssh_port), ...,
/// local_bind_address=(agent.local_host, local_port), remote_bind_address=remote, ...)`
/// as CPACT builds it: the constructor's `create_logger()`, then its address checks on
/// the raw values (ssh, remote, local), then the boundary (password check).
///
/// # Errors
/// The checks' `AssertionError`/`OverflowError`; the boundary's `ValueError`.
pub(crate) fn build_forwarder(
    api: &dyn TunnelApi,
    agent: &TunnelAgentConfig,
    host_key: &PKey,
    local_port: &PyValue,
    remote: (&PyValue, &PyValue),
) -> Result<Arc<dyn TunnelForwarder>, ForwarderBuildError> {
    api.create_logger();
    let ssh_address_or_host = check_address(&agent.host, &agent.ssh_port)?;
    let remote_bind_address = check_address(remote.0, remote.1)?;
    let local_bind_address = check_address(&agent.local_host, local_port)?;
    let params = ForwarderParams {
        ssh_address_or_host,
        ssh_host_key: Some(host_key.clone()),
        // Truthy (`agent.valid`); a non-str username/password is passed as text here
        // (Python hands the object to paramiko: UNVERIFIED).
        ssh_username: py_fmt::str(&agent.username),
        ssh_password: Some(py_fmt::str(&agent.password)),
        local_bind_address,
        remote_bind_address,
        // `set_keepalive=agent.keepalive` (a Python int; one beyond the float range
        // saturates: UNVERIFIED, paramiko adds it to its clock).
        set_keepalive: cpact_pyshim::py_builtins::float(&agent.keepalive).unwrap_or(f64::MAX),
    };
    Ok(api.forwarder(&params)?)
}

/// What constructing an `SSHTunnelForwarder` raises ([`build_forwarder`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ForwarderBuildError {
    /// An address check (`AssertionError`, `OverflowError`).
    Check(PyException),
    /// The boundary (`ValueError`).
    Tunnel(TunnelError),
}

impl From<PyException> for ForwarderBuildError {
    fn from(e: PyException) -> Self {
        Self::Check(e)
    }
}

impl From<TunnelError> for ForwarderBuildError {
    fn from(e: TunnelError) -> Self {
        Self::Tunnel(e)
    }
}

impl From<ForwarderBuildError> for SshConnError {
    fn from(e: ForwarderBuildError) -> Self {
        match e {
            ForwarderBuildError::Check(e) => Self::Py(e),
            ForwarderBuildError::Tunnel(e) => Self::Tunnel(e),
        }
    }
}

impl From<ForwarderBuildError> for super::redfish_connection::RedfishError {
    fn from(e: ForwarderBuildError) -> Self {
        match e {
            ForwarderBuildError::Check(e) => Self::Py(e),
            ForwarderBuildError::Tunnel(e) => Self::Tunnel(e),
        }
    }
}

/// `agent.known_hosts_file or None` (a non-str value as its text: UNVERIFIED).
pub(crate) fn known_hosts_arg(agent: &TunnelAgentConfig) -> Option<String> {
    agent.known_hosts_file.is_truthy().then(|| py_fmt::str(&agent.known_hosts_file))
}
/// `class TunnelConnection(SSHConnection)`. Python reference: cpact/system_connections/tunnel_connection.py:61
pub struct TunnelConnection {
    /// The `SSHConnection` part (`super()`).
    ssh: Arc<SshConnection>,
    /// `self.connection_config`.
    pub connection_config: PyDict,
    /// `self.tunnel_config`.
    pub tunnel_config: PyValue,
    /// `self.ssh_tunnel`.
    ssh_tunnel: Mutex<Option<Arc<dyn TunnelForwarder>>>,
    /// `self.redfish_tunnel`.
    redfish_tunnel: Mutex<Option<Arc<dyn TunnelForwarder>>>,
    /// `self._tunnel_lock`.
    tunnel_lock: Mutex<()>,
    /// `self.total_config` (the global configuration, for tunnel agent access).
    pub total_config: PyDict,
    b: Boundaries,
}

impl std::fmt::Debug for TunnelConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelConnection").field("ssh", &self.ssh).finish_non_exhaustive()
    }
}

impl TunnelConnection {
    /// `TunnelConnection(config, connection_config, tunnel_config)`.
    /// Python reference: cpact/system_connections/tunnel_connection.py:64
    ///
    /// # Errors
    /// `SSHConnection.__init__` failures.
    pub fn new(
        config: &PyDict,
        connection_config: &PyDict,
        tunnel_config: &PyValue,
        b: &Boundaries,
    ) -> Result<Arc<Self>, PyException> {
        let parts = SshConnection::prepare(connection_config, b)?;
        Ok(Arc::new_cyclic(|outer: &Weak<TunnelConnection>| {
            let outer_dyn: Weak<dyn SshOverrides> = outer.clone();
            let ssh = Arc::new_cyclic(|me| SshConnection::assemble(parts, me.clone(), Some(outer_dyn)));
            Self {
                ssh,
                connection_config: connection_config.clone(),
                tunnel_config: tunnel_config.clone(),
                ssh_tunnel: Mutex::new(None),
                redfish_tunnel: Mutex::new(None),
                tunnel_lock: Mutex::new(()),
                total_config: config.clone(),
                b: b.clone(),
            }
        }))
    }

    /// The `SSHConnection` part (task APIs, privileged mode, files, ...).
    #[must_use]
    pub fn ssh(&self) -> &Arc<SshConnection> {
        &self.ssh
    }

    fn logger(&self) -> &Logger {
        self.ssh.logger()
    }

    fn cfg_get(&self, key: &str) -> Option<&PyValue> {
        self.connection_config.get(&StrKey(key))
    }

    /// `self.connection_config.get("nodemanager_tunnel")` truthiness.
    fn tunnel_wanted(&self) -> bool {
        self.cfg_get("nodemanager_tunnel").is_some_and(PyValue::is_truthy)
    }

    /// `self.connection_config[key]`.
    fn cfg_index(&self, key: &str) -> Result<PyValue, PyException> {
        self.cfg_get(key)
            .cloned()
            .ok_or_else(|| PyException::builtin("KeyError", cpact_pyshim::py_fmt::str_repr(key)))
    }

    /// `self.ssh_tunnel and self.ssh_tunnel.is_active`.
    fn ssh_tunnel_active(&self) -> bool {
        lock(&self.ssh_tunnel).as_ref().is_some_and(|t| t.is_active())
    }

    /// `TunnelConnection.connect()`: tunnels first, then `SSHConnection.connect()`.
    /// Python reference: cpact/system_connections/tunnel_connection.py:73
    ///
    /// # Errors
    /// What `_create_tunnels` lets escape (agent config `int()` errors, a missing
    /// `nodemanager_*` key) and `time.sleep` errors.
    pub fn connect(&self) -> Result<bool, PyException> {
        if self.tunnel_wanted() {
            if !self.create_tunnels()? {
                return Ok(false);
            }
            // Wait a moment for tunnels to establish
            self.b.sys.sleep(1.0)?;
        }
        Ok(self.ssh.ssh_connect())
    }

    /// `_create_tunnels()`: SSH and Redfish forwarders through the tunnel agent.
    /// Python reference: cpact/system_connections/tunnel_connection.py:84
    ///
    /// # Errors
    /// The exceptions raised before its `try:` (agent config, `connection_config[...]`,
    /// `RetryPolicy.from_config`).
    pub fn create_tunnels(&self) -> Result<bool, PyException> {
        let agent = TunnelAgentConfig::from_config(&self.tunnel_config, &PyValue::Dict(self.total_config.clone()))?;

        if !agent.valid {
            let gaps = agent.missing().join(", ");
            // Python reference: cpact/system_connections/tunnel_connection.py:97
            self.logger().error(format!(
                "Cannot create tunnels: missing tunnel agent credentials ({gaps}). Provide \
                 tunnel_agent_host/username/password on the NodeManagerTunnel section, or a valid \
                 nodemanager_tunnel_agent pointing at a configured section."
            ));
            return Ok(false);
        }

        let target_host = self.cfg_index("nodemanager_host")?;
        let target_ssh_port = self.cfg_index("nodemanager_ssh_port")?;
        let target_redfish_port = self.cfg_index("nodemanager_redfish_port")?;

        let retry = RetryPolicy::from_config(&self.tunnel_config)?;

        let body = || -> Result<(), SshConnError> {
            let known_hosts = known_hosts_arg(&agent);
            // Python reference: cpact/system_connections/tunnel_connection.py:138
            let host_key = load_known_host_key(&py_fmt::str(&agent.host), &agent.ssh_port, known_hosts.as_deref())?;

            let build_and_start = || -> Result<bool, SshConnError> {
                // A previous attempt may have started one tunnel before failing.
                self.cleanup_tunnels();
                // Python reference: cpact/system_connections/tunnel_connection.py:114
                let ssh_tunnel = build_forwarder(
                    self.b.tunnel.as_ref(),
                    &agent,
                    &host_key,
                    &agent.ssh_local_port,
                    (&target_host, &target_ssh_port),
                )?;
                *lock(&self.ssh_tunnel) = Some(Arc::clone(&ssh_tunnel));
                // Python reference: cpact/system_connections/tunnel_connection.py:123
                let redfish_tunnel = build_forwarder(
                    self.b.tunnel.as_ref(),
                    &agent,
                    &host_key,
                    &agent.redfish_local_port,
                    (&target_host, &target_redfish_port),
                )?;
                *lock(&self.redfish_tunnel) = Some(Arc::clone(&redfish_tunnel));
                let _guard = lock(&self.tunnel_lock);
                // Python reference: cpact/system_connections/tunnel_connection.py:133-134
                ssh_tunnel.start()?;
                redfish_tunnel.start()?;
                Ok(true)
            };

            let description = format!("tunnel via agent {}:{}", py_fmt::str(&agent.host), py_fmt::str(&agent.ssh_port));
            retry_call(
                build_and_start,
                &RetryOptions {
                    retries: retry.retry_count,
                    delay: retry.retry_delay,
                    logger: Some(self.logger()),
                    description: &description,
                    success_predicate: None,
                },
                |_| true,
                |_| false,
                self.b.sys.as_ref(),
            )?;
            // Python reference: cpact/system_connections/tunnel_connection.py:148
            self.logger().info(format!(
                "SSH tunnel up: {}:{} -> {}:{} (agent {}, {})",
                py_fmt::str(&agent.local_host),
                py_fmt::str(&agent.ssh_local_port),
                py_fmt::str(&target_host),
                py_fmt::str(&target_ssh_port),
                py_fmt::str(&agent.host),
                agent.source
            ));
            // Python reference: cpact/system_connections/tunnel_connection.py:152
            self.logger().info(format!(
                "Redfish tunnel up: {}:{} -> {}:{}",
                py_fmt::str(&agent.local_host),
                py_fmt::str(&agent.redfish_local_port),
                py_fmt::str(&target_host),
                py_fmt::str(&target_redfish_port)
            ));
            Ok(())
        };
        match body() {
            Ok(()) => Ok(true),
            Err(e) => {
                // Python reference: cpact/system_connections/tunnel_connection.py:158
                self.logger().error(format!("Failed to create tunnels: {e}"));
                self.cleanup_tunnels();
                Ok(false)
            }
        }
    }

    /// `_cleanup_tunnels()`. Python reference: cpact/system_connections/tunnel_connection.py:162
    pub fn cleanup_tunnels(&self) {
        let _guard = lock(&self.tunnel_lock);
        if let Some(t) = lock(&self.ssh_tunnel).take() {
            // Python reference: cpact/system_connections/tunnel_connection.py:167 (cannot fail)
            t.stop();
        }
        if let Some(t) = lock(&self.redfish_tunnel).take() {
            // Python reference: cpact/system_connections/tunnel_connection.py:174 (cannot fail)
            t.stop();
        }
    }

    /// `TunnelConnection._get_host()`: the tunnel's local host while it is active.
    /// Python reference: cpact/system_connections/tunnel_connection.py:179
    ///
    /// # Errors
    /// `AttributeError` when `tunnel_config` is not a dict.
    pub fn get_host(&self) -> Result<PyValue, PyException> {
        if self.ssh_tunnel_active() {
            return Ok(dict_get(&self.tunnel_config, "nodemanager_tunnel_local_host")?
                .cloned()
                .unwrap_or_else(|| PyValue::Str("localhost".to_owned())));
        }
        Ok(self.cfg_get("nodemanager_host").cloned().unwrap_or_else(|| PyValue::Str(String::new())))
    }

    /// `TunnelConnection._get_ssh_port()`: the local tunnel port while it is active.
    /// Python reference: cpact/system_connections/tunnel_connection.py:185
    ///
    /// # Errors
    /// `int()` / `AttributeError`.
    pub fn get_ssh_port(&self) -> Result<PyValue, PyException> {
        if self.ssh_tunnel_active() {
            let v = dict_get(&self.tunnel_config, "nodemanager_tunnel_ssh_local_port")?
                .cloned()
                .unwrap_or(PyValue::Int(2222));
            return Ok(PyValue::Int(int_c_long(&v)?));
        }
        Ok(self.cfg_get("nodemanager_ssh_port").cloned().unwrap_or(PyValue::Int(22)))
    }

    /// `get_tunnel_info()`: tunnel status and local endpoints (key order as Python).
    /// Python reference: cpact/system_connections/tunnel_connection.py:193
    ///
    /// # Errors
    /// sshtunnel's `local_bind_port` / `local_bind_host` property errors.
    pub fn get_tunnel_info(&self) -> Result<PyDict, PyException> {
        let to_py = |e: TunnelError| super::ssh_connection::tunnel_error_to_py(&e);
        let ssh_tunnel = lock(&self.ssh_tunnel).clone();
        let redfish_tunnel = lock(&self.redfish_tunnel).clone();
        let mut info = PyDict::new();
        info.insert(PyKey::str("ssh_tunnel_active"), PyValue::Bool(ssh_tunnel.as_ref().is_some_and(|t| t.is_active())));
        info.insert(
            PyKey::str("redfish_tunnel_active"),
            PyValue::Bool(redfish_tunnel.as_ref().is_some_and(|t| t.is_active())),
        );

        if let Some(t) = ssh_tunnel.filter(|t| t.is_active()) {
            info.insert(PyKey::str("ssh_local_bind_port"), PyValue::Int(i64::from(t.local_bind_port().map_err(to_py)?)));
            info.insert(PyKey::str("ssh_local_bind_host"), PyValue::Str(t.local_bind_host().map_err(to_py)?));
        }

        if let Some(t) = redfish_tunnel.filter(|t| t.is_active()) {
            info.insert(
                PyKey::str("redfish_local_bind_port"),
                PyValue::Int(i64::from(t.local_bind_port().map_err(to_py)?)),
            );
            info.insert(PyKey::str("redfish_local_bind_host"), PyValue::Str(t.local_bind_host().map_err(to_py)?));
        }

        Ok(info)
    }

    /// `TunnelConnection.disconnect()`: SSH first, then the tunnels.
    /// Python reference: cpact/system_connections/tunnel_connection.py:214
    ///
    /// # Errors
    /// As `SSHConnection.disconnect()` (the tunnels are then left as they are).
    pub fn disconnect(&self) -> Result<(), PyException> {
        self.ssh.ssh_disconnect()?;
        self.cleanup_tunnels();
        Ok(())
    }

    /// `TunnelConnection.is_connected()`: SSH up and (when tunnelled) both tunnels active.
    /// Python reference: cpact/system_connections/tunnel_connection.py:219
    #[must_use]
    pub fn is_connected(&self) -> bool {
        let ssh_connected = self.ssh.ssh_is_connected();
        let mut tunnels_active = true;

        if self.tunnel_wanted() {
            tunnels_active =
                self.ssh_tunnel_active() && lock(&self.redfish_tunnel).as_ref().is_some_and(|t| t.is_active());
        }

        ssh_connected && tunnels_active
    }
}

impl SshOverrides for TunnelConnection {
    fn connect_override(&self) -> Result<bool, PyException> {
        self.connect()
    }

    fn disconnect_override(&self) -> Result<(), PyException> {
        self.disconnect()
    }

    fn is_connected_override(&self) -> bool {
        self.is_connected()
    }

    fn get_host_override(&self) -> Result<PyValue, PyException> {
        self.get_host()
    }

    fn get_ssh_port_override(&self) -> Result<PyValue, PyException> {
        self.get_ssh_port()
    }
}

impl ConnectionInterface for TunnelConnection {
    fn class_name(&self) -> &'static str {
        "TunnelConnection"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn logger(&self) -> &Logger {
        self.ssh.logger()
    }

    fn connect(&self) -> Result<Option<bool>, PyException> {
        TunnelConnection::connect(self).map(Some)
    }

    fn execute_command(&self, command: &PyValue, kwargs: &ExecKwargs) -> Result<ExecResult, PyException> {
        ConnectionInterface::execute_command(self.ssh.as_ref(), command, kwargs)
    }

    fn disconnect(&self) -> Result<(), PyException> {
        TunnelConnection::disconnect(self)
    }

    fn is_connected(&self) -> bool {
        TunnelConnection::is_connected(self)
    }

    fn enable_privileged_mode(&self, mode: Option<&str>) -> Result<bool, PyException> {
        self.ssh.enable_privileged_mode(mode)
    }

    fn disable_privileged_mode(&self) {
        self.ssh.disable_privileged_mode();
    }

    fn health_check(&self) -> bool {
        self.ssh.health_check()
    }

    fn download_file(&self, remote_path: &str, local_path: &str) -> Result<bool, PyException> {
        self.ssh.download_file(remote_path, local_path)
    }

    fn upload_file(&self, local_path: &str, remote_path: &str) -> Result<bool, PyException> {
        self.ssh.upload_file(local_path, remote_path)
    }

    fn wait_for_task(&self, task_id: &str, timeout: &PyValue) -> Result<Option<TaskResult>, PyException> {
        Ok(self.ssh.wait_for_task(task_id, timeout))
    }

    fn wait_for_all_tasks(&self, timeout: Option<PyNum>) -> Result<IndexMap<String, TaskResult>, PyException> {
        Ok(self.ssh.wait_for_all_tasks(timeout))
    }

    fn get_task_result_and_details(&self, task_id: &str) -> Result<Option<PyDict>, PyException> {
        Ok(self.ssh.get_task_result_and_details(task_id))
    }

    fn wait_for_task_with_details(&self, task_id: &str, timeout: &PyValue, wait: bool) -> Result<TaskDetails, PyException> {
        Ok(self.ssh.wait_for_task_with_details(task_id, timeout, wait))
    }

    fn get_all_tasks(&self) -> Result<PyDict, PyException> {
        Ok(self.ssh.get_all_tasks())
    }

    fn terminate_task(&self, task_id: &str) -> Result<bool, PyException> {
        Ok(self.ssh.terminate_task(task_id))
    }

    fn terminate_all_tasks(&self) -> Result<Vec<String>, PyException> {
        Ok(self.ssh.terminate_all_tasks())
    }

    fn get_task_output(&self, task_id: &str) -> Result<Option<TaskResult>, PyException> {
        Ok(self.ssh.get_task_output(task_id))
    }

    fn close_task(&self, task_id: &str) -> Result<bool, PyException> {
        Ok(self.ssh.close_task(task_id))
    }

    fn close_all_completed_tasks(&self) -> Result<Vec<String>, PyException> {
        Ok(self.ssh.close_all_completed_tasks())
    }

    fn cleanup_task(&self, task_id: &str) -> Result<bool, PyException> {
        Ok(self.ssh.cleanup_task(task_id))
    }

    fn cleanup_all_tasks(&self) -> Result<i64, PyException> {
        Ok(self.ssh.cleanup_all_tasks())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// sshtunnel 0.5.1's checks, texts from the oracle (`check_port(-10**20)` etc.).
    #[test]
    fn address_checks_match_sshtunnel() {
        let line = |r: Result<(String, u16), PyException>| r.unwrap_err().final_line();
        assert_eq!(check_address(&PyValue::Str("h".into()), &PyValue::Int(22)).unwrap(), ("h".to_owned(), 22));
        assert_eq!(line(check_address(&PyValue::Int(1), &PyValue::Int(22))), "AssertionError: IP is not a string (int)");
        assert_eq!(line(check_address(&PyValue::None, &PyValue::Int(22))), "AssertionError: IP is not a string (NoneType)");
        assert_eq!(line(check_address(&PyValue::Str("h".into()), &PyValue::Str("22".into()))), "AssertionError: PORT is not a number");
        assert_eq!(line(check_address(&PyValue::Str("h".into()), &PyValue::Int(-1))), "AssertionError: PORT < 0 (-1)");
        assert_eq!(
            line(check_address(&PyValue::Str("h".into()), &PyValue::BigInt("-100000000000000000000".into()))),
            "AssertionError: PORT < 0 (-100000000000000000000)"
        );
        // sshtunnel accepts any non-negative int; the 16-bit range is the bind's (UNVERIFIED text).
        assert_eq!(
            line(check_address(&PyValue::Str("h".into()), &PyValue::BigInt("100000000000000000000".into()))),
            "OverflowError: getsockaddrarg: port must be 0-65535."
        );
        assert_eq!(check_port(&PyValue::Bool(true)).unwrap(), 1);
    }
}