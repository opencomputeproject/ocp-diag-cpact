// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/tunnel_connection.py`, class
//! `TunneledRedfishConnection` (`TunnelConnection` is in [`super::tunnel_connection`]).
//!
//! `TunneledRedfishConnection(RedfishConnection)` embeds its [`RedfishConnection`] (the
//! `super()` part) and implements [`RedfishDispatch`], so `RedfishConnection.connect()`'s
//! `self._get_host()` / `self._get_redfish_port()` / `self._configure_session(...)` and
//! `health_check()`/`execute_command()`'s `self.is_connected()` reach the overrides here,
//! as Python's method resolution does.
//!
//! Port notes:
//! * `SSHTunnelForwarder(...)` is the sshtunnel boundary ([`TunnelApi::forwarder`]); its
//!   constructor's address checks (`check_address(ssh_address_or_host)`, then the remote,
//!   then the local bind address: `IP is not a string (...)`, `PORT is not a number`,
//!   `PORT < 0 (...)`) run on the raw values before the boundary call
//!   ([`super::tunnel_connection::build_forwarder`], shared with `TunnelConnection`), after
//!   the constructor's first statement `create_logger()` ([`crate::tunnel::TunnelApi::create_logger`]), as
//!   in Python. A port above 65535 (accepted by sshtunnel, failing later in
//!   `bind`/`connect`) raises `OverflowError` here (UNVERIFIED text).
//! * `tunnel.stop()` cannot raise at the boundary ([`TunnelForwarder::stop`]), so the
//!   `except Exception as e: warning("Error stopping Redfish tunnel: {e}")` block is
//!   unreachable.
//! * `is_connected()` returns Python's `base_connected and tunnel_active` operand, which
//!   is `None` when tunnelling is configured but `self.tunnel` is `None`:
//!   [`TunneledRedfishConnection::is_connected_value`] keeps it (`None` = Python `None`);
//!   the trait method returns its truthiness.

use std::any::Any;
use std::sync::{Arc, Mutex};

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::value::{PyDict, PyValue, StrKey};

use crate::http::{HttpSession, Verify};
use crate::ssh::PKey;
use crate::tunnel::TunnelForwarder;

use super::base_connection::{ConnectionInterface, ExecKwargs, ExecResult};
use super::connection_config::{RetryPolicy, TunnelAgentConfig};
use cpact_pyshim::py_ops::{dict_get, int_c_long};
use super::redfish_connection::{RedfishConnection, RedfishDispatch, RedfishError};
use super::retry::{RetryOptions, retry_call};
use super::ssh_client::load_known_host_key;
use super::sys_api::lock;
use super::tunnel_connection::{build_forwarder, known_hosts_arg};

/// `class TunneledRedfishConnection(RedfishConnection)`: a Redfish connection that can
/// use an SSH tunnel. Python reference: cpact/system_connections/tunnel_connection.py:235
pub struct TunneledRedfishConnection {
    /// The `RedfishConnection` part (`super()`).
    base: RedfishConnection,
    /// `self.tunnel_config` (`tunnel_config or {}`).
    pub tunnel_config: PyValue,
    /// `self.tunnel`.
    tunnel: Mutex<Option<Arc<dyn TunnelForwarder>>>,
    /// `self._tunnel_lock`.
    tunnel_lock: Mutex<()>,
}

impl std::fmt::Debug for TunneledRedfishConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunneledRedfishConnection")
            .field("base", &self.base)
            .field("tunnel_active", &self.tunnel_active())
            .finish_non_exhaustive()
    }
}

impl TunneledRedfishConnection {
    /// `TunneledRedfishConnection(config, global_config, tunnel_config=None)`.
    /// Python reference: cpact/system_connections/tunnel_connection.py:238
    ///
    /// # Errors
    /// `RedfishConnection.__init__` failures.
    pub fn new(
        config: &PyDict,
        global_config: &PyDict,
        tunnel_config: &PyValue,
        b: &super::sys_api::Boundaries,
    ) -> Result<Arc<Self>, PyException> {
        // `self.global_config = global_config or {}`: an empty dict either way.
        let base = RedfishConnection::build(config, global_config, b)?;
        let tunnel_config = if tunnel_config.is_truthy() { tunnel_config.clone() } else { PyValue::Dict(PyDict::new()) };
        Ok(Arc::new(Self { base, tunnel_config, tunnel: Mutex::new(None), tunnel_lock: Mutex::new(()) }))
    }

    /// The `RedfishConnection` part.
    #[must_use]
    pub fn base(&self) -> &RedfishConnection {
        &self.base
    }

    /// `self.config[key]`.
    fn cfg_index(&self, key: &str) -> Result<PyValue, PyException> {
        self.base
            .config
            .get(&StrKey(key))
            .cloned()
            .ok_or_else(|| PyException::builtin("KeyError", py_fmt::str_repr(key)))
    }

    /// `self.config.get("nodemanager_tunnel")` truthiness.
    fn tunnel_wanted(&self) -> bool {
        self.base.config.get(&StrKey("nodemanager_tunnel")).is_some_and(PyValue::is_truthy)
    }

    /// `self.tunnel and self.tunnel.is_active`.
    fn tunnel_active(&self) -> bool {
        lock(&self.tunnel).as_ref().is_some_and(|t| t.is_active())
    }

    /// `TunneledRedfishConnection.connect()`: the tunnel first (when configured), then
    /// `RedfishConnection.connect()`. Python reference: cpact/system_connections/tunnel_connection.py:250
    ///
    /// # Errors
    /// What `_create_tunnel` lets escape (agent config `int()`/`AttributeError`,
    /// `RetryPolicy.from_config`).
    pub fn connect(&self) -> Result<bool, PyException> {
        if self.tunnel_wanted() && self.tunnel_config.is_truthy() {
            if !self.create_tunnel()? {
                return Ok(false);
            }
            // Python reference: cpact/system_connections/tunnel_connection.py:255
            self.base.b.sys.sleep(1.0)?; // Wait for tunnel to establish
        }

        Ok(self.base.connect_with(self))
    }

    /// `_create_tunnel()`: the Redfish forwarder through the tunnel agent (real agent
    /// host/credentials, resolved as for the SSH tunnel).
    /// Python reference: cpact/system_connections/tunnel_connection.py:259
    ///
    /// # Errors
    /// The exceptions raised before its `try:` (`TunnelAgentConfig.from_config`,
    /// `RetryPolicy.from_config`).
    pub fn create_tunnel(&self) -> Result<bool, PyException> {
        let agent = TunnelAgentConfig::from_config(&self.tunnel_config, &PyValue::Dict(self.base.global_config.clone()))?;

        if !agent.valid {
            let gaps = agent.missing().join(", ");
            // Python reference: cpact/system_connections/tunnel_connection.py:272
            self.base
                .logger()
                .error(format!("Cannot create Redfish tunnel: missing tunnel agent credentials ({gaps})."));
            return Ok(false);
        }

        let retry = RetryPolicy::from_config(&self.tunnel_config)?;

        let body = || -> Result<(), RedfishError> {
            let known_hosts = known_hosts_arg(&agent);
            // Python reference: cpact/system_connections/tunnel_connection.py:298
            let host_key = load_known_host_key(&py_fmt::str(&agent.host), &agent.ssh_port, known_hosts.as_deref())?;
            // Python reference: cpact/system_connections/tunnel_connection.py:306
            let description =
                format!("Redfish tunnel via agent {}:{}", py_fmt::str(&agent.host), py_fmt::str(&agent.ssh_port));
            retry_call(
                || self.build_and_start(&agent, &host_key),
                &RetryOptions {
                    retries: retry.retry_count,
                    delay: retry.retry_delay,
                    logger: Some(self.base.logger()),
                    description: &description,
                    success_predicate: None,
                },
                |_| true,
                |_| false,
                self.base.b.sys.as_ref(),
            )?;
            let target_host = self.cfg_index("nodemanager_host")?;
            let target_port = self.cfg_index("nodemanager_redfish_port")?;
            // Python reference: cpact/system_connections/tunnel_connection.py:308
            self.base.logger().info(format!(
                "Redfish tunnel up: {}:{} -> {}:{}",
                py_fmt::str(&agent.local_host),
                py_fmt::str(&agent.redfish_local_port),
                py_fmt::str(&target_host),
                py_fmt::str(&target_port)
            ));
            Ok(())
        };

        match body() {
            Ok(()) => Ok(true),
            Err(e) => {
                // Python reference: cpact/system_connections/tunnel_connection.py:314
                self.base.logger().error(format!("Failed to create Redfish tunnel: {e}"));
                self.stop_tunnel();
                Ok(false)
            }
        }
    }

    /// `_create_tunnel._build_and_start()`. Python reference: cpact/system_connections/tunnel_connection.py:279
    fn build_and_start(&self, agent: &TunnelAgentConfig, host_key: &PKey) -> Result<bool, RedfishError> {
        self.stop_tunnel();
        // Keyword arguments in Python's evaluation order, then the constructor's checks.
        let remote_host = self.cfg_index("nodemanager_host")?;
        let remote_port = self.cfg_index("nodemanager_redfish_port")?;
        // Python reference: cpact/system_connections/tunnel_connection.py:281
        let tunnel = build_forwarder(
            self.base.b.tunnel.as_ref(),
            agent,
            host_key,
            &agent.redfish_local_port,
            (&remote_host, &remote_port),
        )?;
        *lock(&self.tunnel) = Some(Arc::clone(&tunnel));
        let _guard = lock(&self.tunnel_lock);
        // Python reference: cpact/system_connections/tunnel_connection.py:294
        tunnel.start()?;
        Ok(true)
    }

    /// `_stop_tunnel()`: stop and forget the Redfish tunnel, if any.
    /// Python reference: cpact/system_connections/tunnel_connection.py:318
    pub fn stop_tunnel(&self) {
        let _guard = lock(&self.tunnel_lock);
        let tunnel = lock(&self.tunnel).take();
        if let Some(t) = tunnel {
            // Python reference: cpact/system_connections/tunnel_connection.py:323 (cannot raise
            // at the boundary: the `Error stopping Redfish tunnel: {e}` warning is unreachable)
            t.stop();
        }
    }

    /// `TunneledRedfishConnection._get_host()`: the tunnel's local host while it is
    /// active. Python reference: cpact/system_connections/tunnel_connection.py:328
    ///
    /// # Errors
    /// `AttributeError` when `tunnel_config` is not a dict.
    pub fn get_host(&self) -> Result<PyValue, PyException> {
        if self.tunnel_active() {
            return Ok(dict_get(&self.tunnel_config, "nodemanager_tunnel_local_host")?
                .cloned()
                .unwrap_or_else(|| PyValue::Str("localhost".to_owned())));
        }
        Ok(self.base.get_host())
    }

    /// `TunneledRedfishConnection._get_redfish_port()`: the local tunnel port while it is
    /// active. Python reference: cpact/system_connections/tunnel_connection.py:334
    ///
    /// # Errors
    /// `int()` / `AttributeError`.
    pub fn get_redfish_port(&self) -> Result<PyValue, PyException> {
        if self.tunnel_active() {
            let v = dict_get(&self.tunnel_config, "nodemanager_tunnel_redfish_local_port")?
                .cloned()
                .unwrap_or(PyValue::Int(8443));
            return Ok(PyValue::Int(int_c_long(&v)?));
        }
        self.base.get_redfish_port()
    }

    /// `TunneledRedfishConnection._configure_session(session)`: verify the BMC
    /// certificate against its real hostname, not the tunnel's localhost.
    /// Python reference: cpact/system_connections/tunnel_connection.py:342
    ///
    /// # Errors
    /// `KeyError` (`nodemanager_host`), `AttributeError` for a `None` session.
    pub fn configure_session(&self, session: Option<&mut dyn HttpSession>) -> Result<(), PyException> {
        if self.tunnel_active() {
            let Some(session) = session else {
                return Err(super::base_connection::no_attribute("NoneType", "verify"));
            };
            if *session.verify() != Verify::Bool(false) {
                let host = self.cfg_index("nodemanager_host")?;
                // Python reference: cpact/system_connections/tunnel_connection.py:345
                session.mount_server_hostname_adapter("https://", &py_fmt::str(&host));
            }
        }
        Ok(())
    }

    /// `TunneledRedfishConnection.disconnect()`: the session, then the tunnel.
    /// Python reference: cpact/system_connections/tunnel_connection.py:349
    pub fn disconnect(&self) {
        self.base.disconnect_base();
        self.stop_tunnel();
    }

    /// `TunneledRedfishConnection.is_connected()` as Python returns it:
    /// `base_connected and tunnel_active` (`None` = Python `None`, when tunnelling is
    /// configured, the session is up and `self.tunnel` is `None`).
    /// Python reference: cpact/system_connections/tunnel_connection.py:354
    #[must_use]
    pub fn is_connected_value(&self) -> Option<bool> {
        let base_connected = self.base.is_connected_base();
        if !base_connected {
            return Some(false);
        }
        if self.tunnel_wanted() {
            return lock(&self.tunnel).as_ref().map(|t| t.is_active());
        }
        Some(true)
    }

    /// `bool(self.is_connected())`.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.is_connected_value().unwrap_or(false)
    }
}

impl RedfishDispatch for TunneledRedfishConnection {
    fn redfish(&self) -> &RedfishConnection {
        &self.base
    }

    fn dispatch_get_host(&self) -> Result<PyValue, PyException> {
        self.get_host()
    }

    fn dispatch_get_redfish_port(&self) -> Result<PyValue, PyException> {
        self.get_redfish_port()
    }

    fn dispatch_configure_session(&self, session: Option<&mut dyn HttpSession>) -> Result<(), PyException> {
        self.configure_session(session)
    }

    fn dispatch_is_connected(&self) -> bool {
        self.is_connected()
    }
}

impl ConnectionInterface for TunneledRedfishConnection {
    fn class_name(&self) -> &'static str {
        "TunneledRedfishConnection"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn logger(&self) -> &Logger {
        self.base.logger()
    }

    fn connect(&self) -> Result<Option<bool>, PyException> {
        TunneledRedfishConnection::connect(self).map(Some)
    }

    fn execute_command(&self, command: &PyValue, kwargs: &ExecKwargs) -> Result<ExecResult, PyException> {
        self.base.execute_command_with(self, command, kwargs).map(ExecResult::Dict)
    }

    fn disconnect(&self) -> Result<(), PyException> {
        TunneledRedfishConnection::disconnect(self);
        Ok(())
    }

    fn is_connected(&self) -> bool {
        TunneledRedfishConnection::is_connected(self)
    }

    fn health_check(&self) -> bool {
        self.base.health_check_with(self)
    }
}
