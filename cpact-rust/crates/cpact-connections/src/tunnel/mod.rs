// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `sshtunnel.SSHTunnelForwarder` boundary (Python: `tunnel_connection.py`).
//!
//! CPACT builds every forwarder with the same keyword set
//! (Python reference: cpact/system_connections/tunnel_connection.py:107-125, 278-288):
//! `ssh_address_or_host=(host, port)`, `ssh_host_key=<PKey from load_known_host_key>`,
//! `ssh_username`, `ssh_password`, `local_bind_address=(host, port)`,
//! `remote_bind_address=(host, port)`, `set_keepalive=<int>`; then calls `start()`,
//! `stop()`, and reads `is_active`, `local_bind_port`, `local_bind_host`.
//!
//! sshtunnel 0.5.1 behaviour every impl shares (library logic, verified against the
//! oracle where reproducible locally):
//! - the constructor raises `ValueError('No password or public key available!')`
//!   when the password is empty and no key was found ([`validate`]);
//! - `start()` never raises the underlying connection error: it logs it (ERROR, to
//!   the `sshtunnel.SSHTunnelForwarder` logger, see [`crate::libevents`]) and raises
//!   `BaseSSHTunnelForwarderError('Could not establish session to SSH gateway')`
//!   when the transport is not active, or
//!   `HandlerSSHTunnelForwarderError('An error occurred while opening tunnels.')`
//!   when it is active but no local listener came up (e.g. bad host key, bind error);
//! - `skip_tunnel_checkup = True`: `start()` does not probe the remote side.
//!
//! Not reproduced (UNVERIFIED gaps, reported in `translation/boundaries.md`):
//! sshtunnel's `~/.ssh/config` lookup (`ssh_config_file` default) and its
//! public-key sources (`allow_agent=True` default, `~/.ssh/id_*`): the real impl
//! authenticates with the password only.

pub mod mock;
pub mod real;
pub mod replay;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::capture::ReplayMiss;
use crate::ssh::PKey;

/// `TUNNEL_TIMEOUT` (sshtunnel.py:48): direct-tcpip channel open timeout.
pub const TUNNEL_TIMEOUT_SECS: f64 = 10.0;

/// `SSHTunnelForwarder(...)` keyword arguments CPACT passes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForwarderParams {
    /// `ssh_address_or_host=(agent.host, agent.ssh_port)`.
    pub ssh_address_or_host: (String, u16),
    /// `ssh_host_key=host_key` (the expected server key; `None` = not checked).
    pub ssh_host_key: Option<PKey>,
    pub ssh_username: String,
    /// `ssh_password` (`None`/empty → only keys could authenticate).
    pub ssh_password: Option<String>,
    /// `local_bind_address=(agent.local_host, port)`.
    pub local_bind_address: (String, u16),
    /// `remote_bind_address=(target_host, target_port)`.
    pub remote_bind_address: (String, u16),
    /// `set_keepalive=agent.keepalive` seconds (`0` disables).
    pub set_keepalive: f64,
}

/// Exceptions sshtunnel raises. `Display` equals `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum TunnelError {
    /// `sshtunnel.BaseSSHTunnelForwarderError`.
    #[error("{0}")]
    BaseSSHTunnelForwarderError(String),
    /// `sshtunnel.HandlerSSHTunnelForwarderError` (a `BaseSSHTunnelForwarderError`).
    #[error("{0}")]
    HandlerSSHTunnelForwarderError(String),
    /// `ValueError` from the constructor.
    #[error("{0}")]
    ValueError(String),
    /// Mock/replay had nothing scripted (not a Python exception).
    #[error(transparent)]
    Harness(#[from] ReplayMiss),
}

impl TunnelError {
    /// Class name as `traceback` prints it.
    #[must_use]
    pub fn python_type(&self) -> &'static str {
        match self {
            Self::BaseSSHTunnelForwarderError(_) => "sshtunnel.BaseSSHTunnelForwarderError",
            Self::HandlerSSHTunnelForwarderError(_) => "sshtunnel.HandlerSSHTunnelForwarderError",
            Self::ValueError(_) => "ValueError",
            Self::Harness(_) => "ReplayMiss",
        }
    }

    pub(crate) fn not_established() -> Self {
        Self::BaseSSHTunnelForwarderError("Could not establish session to SSH gateway".to_owned())
    }

    pub(crate) fn tunnels_failed() -> Self {
        Self::HandlerSSHTunnelForwarderError("An error occurred while opening tunnels.".to_owned())
    }
}

/// Factory for `SSHTunnelForwarder(...)`.
pub trait TunnelApi: Send + Sync {
    /// `self.logger = logger or create_logger()`: the first statement of
    /// `SSHTunnelForwarder.__init__`, before its address checks (which CPACT reproduces
    /// on the raw values before [`TunnelApi::forwarder`]). Its side effects on Python's
    /// logging are reported as [`crate::libevents::LibraryEvent::SshtunnelLoggerInstalled`].
    /// Default: nothing (test doubles that replace sshtunnel).
    fn create_logger(&self) {}

    /// `SSHTunnelForwarder(**params)` after `create_logger()` and the address checks.
    ///
    /// # Errors
    /// `ValueError` (see [`validate`]).
    fn forwarder(&self, params: &ForwarderParams) -> Result<Arc<dyn TunnelForwarder>, TunnelError>;
}

/// `sshtunnel.SSHTunnelForwarder` (one tunnel).
pub trait TunnelForwarder: Send + Sync {
    /// `forwarder.start()`.
    ///
    /// # Errors
    /// `BaseSSHTunnelForwarderError` / `HandlerSSHTunnelForwarderError` (module docs).
    fn start(&self) -> Result<(), TunnelError>;
    /// `forwarder.stop()` (closes the listener and the transport; never raises here).
    fn stop(&self);
    /// `forwarder.is_active` (the SSH transport is up).
    fn is_active(&self) -> bool;
    /// `forwarder.local_bind_port`.
    ///
    /// # Errors
    /// `Server is not started. Please .start() first!` and friends.
    fn local_bind_port(&self) -> Result<u16, TunnelError>;
    /// `forwarder.local_bind_host` (the bound IPv4 address, e.g. `127.0.0.1` for
    /// `localhost`).
    ///
    /// # Errors
    /// As [`TunnelForwarder::local_bind_port`].
    fn local_bind_host(&self) -> Result<String, TunnelError>;
}

/// The constructor's `_consolidate_auth` check, assuming no private key was found
/// (sshtunnel.py:1177).
///
/// # Errors
/// `ValueError('No password or public key available!')`.
pub fn validate(params: &ForwarderParams) -> Result<(), TunnelError> {
    if params.ssh_password.as_deref().unwrap_or("").is_empty() {
        return Err(TunnelError::ValueError("No password or public key available!".to_owned()));
    }
    Ok(())
}

/// `_check_is_started()` + the single-tunnel check of `local_bind_port`/`_host`.
///
/// # Errors
/// The sshtunnel exception for the first failed condition.
pub(crate) fn check_started(active: bool, alive: bool, has_server: bool, plural: &str) -> Result<(), TunnelError> {
    if !active {
        return Err(TunnelError::BaseSSHTunnelForwarderError("Server is not started. Please .start() first!".to_owned()));
    }
    if !alive {
        return Err(TunnelError::HandlerSSHTunnelForwarderError(
            "Tunnels are not started. Please .start() first!".to_owned(),
        ));
    }
    if !has_server {
        return Err(TunnelError::BaseSSHTunnelForwarderError(format!(
            "Use .{plural} property for more than one tunnel"
        )));
    }
    Ok(())
}

/// `address_to_str((host, port))` (sshtunnel.py:253).
#[must_use]
pub fn address_to_str(addr: &(String, u16)) -> String {
    format!("{}:{}", addr.0, addr.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructor_and_property_errors_match_the_oracle() {
        let p = ForwarderParams {
            ssh_address_or_host: ("127.0.0.1".into(), 22),
            ssh_host_key: None,
            ssh_username: "u".into(),
            ssh_password: Some(String::new()),
            local_bind_address: ("127.0.0.1".into(), 0),
            remote_bind_address: ("10.0.0.5".into(), 22),
            set_keepalive: 30.0,
        };
        assert_eq!(validate(&p).unwrap_err().to_string(), "No password or public key available!");
        let e = check_started(false, false, false, "local_bind_ports").unwrap_err();
        assert_eq!(e.to_string(), "Server is not started. Please .start() first!");
        assert_eq!(e.python_type(), "sshtunnel.BaseSSHTunnelForwarderError");
        assert_eq!(address_to_str(&("localhost".into(), 2222)), "localhost:2222");
    }
}
