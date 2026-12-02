// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/connection_config.py` (`parse_optional_bool`,
//! `RetryPolicy`, `ConnectionConfig`, `TunnelAgentConfig`).
//!
//! Port notes:
//! * Config sections are JSON objects ([`PyDict`]); conversions use Python's `int()`,
//!   `float()` and `str()` (`cpact_pyshim::{py_ops::int_c_long, py_builtins::float,
//!   py_fmt::str}`) with their exceptions, so construction returns `Result`.
//! * String-typed attributes (`host`, `username`, passwords, `known_hosts_file`,
//!   `ca_bundle`, the agent fields) are `String`. Python stores the raw config value,
//!   which is a `str` in every CPACT config; a non-`str` value is converted with
//!   `str()` here (Python would keep the object and fail later in the library call).
//!   Truthiness (`x or default`, `valid`) is decided on the raw value, as in Python.
//! * `verify_ssl` and `track_remote_pid` stay raw ([`PyValue`]): their consumers parse
//!   them with [`parse_optional_bool`].

use cpact_pyshim::py_builtins::{self, hash_key};
use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_ops::{dict_get, int_c_long};
use cpact_pyshim::py_str;
use cpact_pyshim::value::{PyDict, PyValue, StrKey};

/// Known section prefixes, in the historical precedence order.
/// Python reference: cpact/system_connections/connection_config.py:35
pub const KNOWN_PREFIXES: [&str; 3] = ["inband", "rackmanager", "nodemanager"];

/// Python reference: cpact/system_connections/connection_config.py:38
pub const PRIVILEGE_NONE: &str = "none";
/// Python reference: cpact/system_connections/connection_config.py:39
pub const PRIVILEGE_SUDO: &str = "sudo";
/// Python reference: cpact/system_connections/connection_config.py:40
pub const PRIVILEGE_SU: &str = "su";
/// `_VALID_PRIVILEGE_MODES`. Python reference: cpact/system_connections/connection_config.py:41
pub const VALID_PRIVILEGE_MODES: [&str; 3] = [PRIVILEGE_NONE, PRIVILEGE_SUDO, PRIVILEGE_SU];

/// `_TRUE_STRINGS`. Python reference: cpact/system_connections/connection_config.py:43
const TRUE_STRINGS: [&str; 4] = ["true", "1", "yes", "on"];
/// `_FALSE_STRINGS`. Python reference: cpact/system_connections/connection_config.py:44
const FALSE_STRINGS: [&str; 4] = ["false", "0", "no", "off"];

/// `str.lower()` (CPython 3.11: Unicode 14 full lowercase mapping, final sigma).
#[must_use]
pub fn py_lower(s: &str) -> String {
    py_str::lower(s)
}

/// `parse_optional_bool(value)`: `None`/`""` → `None`; a bool as is; else the string
/// forms. Python reference: cpact/system_connections/connection_config.py:47
///
/// # Errors
/// `ValueError: Invalid boolean config value: <repr>`.
pub fn parse_optional_bool(value: &PyValue) -> Result<Option<bool>, PyException> {
    match value {
        PyValue::None => return Ok(None),
        PyValue::Str(s) if s.is_empty() => return Ok(None),
        PyValue::Bool(b) => return Ok(Some(*b)),
        // CATCH-ALL: every other value goes through `str(value).strip().lower()`.
        _ => {}
    }
    let text = py_lower(py_str::strip(&py_fmt::str(value)));
    if TRUE_STRINGS.contains(&text.as_str()) {
        return Ok(Some(true));
    }
    if FALSE_STRINGS.contains(&text.as_str()) {
        return Ok(Some(false));
    }
    Err(PyException::builtin("ValueError", format!("Invalid boolean config value: {}", py_fmt::repr(value))))
}

/// `@dataclass class RetryPolicy`. Python reference: cpact/system_connections/connection_config.py:62
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetryPolicy {
    /// `retry_count: int = 3`.
    pub retry_count: i64,
    /// `retry_delay: float = 5.0`.
    pub retry_delay: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { retry_count: 3, retry_delay: 5.0 }
    }
}

impl RetryPolicy {
    /// `RetryPolicy.from_config(config)`. Python reference: cpact/system_connections/connection_config.py:70
    ///
    /// # Errors
    /// `int()`/`float()` failures; `AttributeError` for a truthy non-dict.
    pub fn from_config(config: &PyValue) -> Result<Self, PyException> {
        if !config.is_truthy() {
            return Ok(Self::default());
        }
        let count = dict_get(config, "retry_count")?.cloned().unwrap_or(PyValue::Int(3));
        let retry_count = int_c_long(&count)?;
        let delay = dict_get(config, "retry_delay")?.cloned().unwrap_or(PyValue::Int(5));
        let retry_delay = py_builtins::float(&delay).map_err(|e| e.to_py_exception())?;
        Ok(Self { retry_count, retry_delay })
    }
}

/// `@dataclass class ConnectionConfig`. Python reference: cpact/system_connections/connection_config.py:79
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionConfig {
    pub raw: PyDict,
    pub prefix: String,
    pub host: String,
    pub ssh_port: i64,
    pub redfish_port: i64,
    pub username: String,
    pub password: String,
    pub privilege_mode: String,
    pub sudo_password: String,
    pub su_password: String,
    pub sudo_password_explicit: bool,
    pub su_password_explicit: bool,
    pub tunnel_enabled: bool,
    pub known_hosts_file: String,
    /// Raw `verify_ssl` (bool or string; `None` = use the global setting).
    pub verify_ssl: PyValue,
    pub ca_bundle: String,
    /// Raw `track_remote_pid` (`None` = auto-detect).
    pub track_remote_pid: PyValue,
    pub retry: RetryPolicy,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            raw: PyDict::new(),
            prefix: String::new(),
            host: String::new(),
            ssh_port: 22,
            redfish_port: 443,
            username: String::new(),
            password: String::new(),
            privilege_mode: PRIVILEGE_NONE.to_owned(),
            sudo_password: String::new(),
            su_password: String::new(),
            sudo_password_explicit: false,
            su_password_explicit: false,
            tunnel_enabled: false,
            known_hosts_file: String::new(),
            verify_ssl: PyValue::None,
            ca_bundle: String::new(),
            track_remote_pid: PyValue::None,
            retry: RetryPolicy::default(),
        }
    }
}

/// `a or b` on values.
fn or_value(a: Option<&PyValue>, b: PyValue) -> PyValue {
    match a {
        Some(v) if v.is_truthy() => v.clone(),
        // CATCH-ALL: missing or falsy → the alternative.
        _ => b,
    }
}

fn s(v: &str) -> PyValue {
    PyValue::Str(v.to_owned())
}

impl ConnectionConfig {
    /// `ConnectionConfig.from_dict(config, name=None)`. `None` and `{}` are the same
    /// (`config or {}`). Python reference: cpact/system_connections/connection_config.py:134
    ///
    /// # Errors
    /// `int()`/`float()` failures, `AttributeError` for non-`str` keys.
    pub fn from_dict(config: Option<&PyDict>, name: Option<&str>) -> Result<Self, PyException> {
        let empty = PyDict::new();
        let config = config.unwrap_or(&empty);
        let prefix = Self::resolve_prefix(config, name)?;

        // Prefixed key first, then bare key fallback (old behaviour).
        let g = |field: &str| -> Option<&PyValue> {
            if !prefix.is_empty() {
                let key = format!("{prefix}_{field}");
                if let Some(v) = config.get(&StrKey(&key)) {
                    return Some(v);
                }
            }
            config.get(&StrKey(field))
        };

        let privilege_mode = py_lower(&py_fmt::str(&or_value(g("privilege_mode"), s(PRIVILEGE_NONE))));
        let privilege_mode =
            if VALID_PRIVILEGE_MODES.contains(&privilege_mode.as_str()) { privilege_mode } else { PRIVILEGE_NONE.to_owned() };

        let password = or_value(g("password"), s(""));
        let raw_sudo = or_value(g("sudo_password"), s(""));
        let raw_su = or_value(g("su_password"), s(""));
        let sudo_password = if raw_sudo.is_truthy() { raw_sudo.clone() } else { password.clone() };
        let su_password = if raw_su.is_truthy() { raw_su.clone() } else { password.clone() };

        let host = py_fmt::str(&or_value(g("host"), s("")));
        let ssh_port = int_c_long(&or_value(g("ssh_port"), PyValue::Int(22)))?;
        let redfish_port = int_c_long(&or_value(g("redfish_port"), PyValue::Int(443)))?;
        let username = py_fmt::str(&or_value(g("username"), s("")));
        let tunnel_enabled = if prefix.is_empty() {
            false
        } else {
            config.get(&StrKey(&format!("{prefix}_tunnel"))).is_some_and(PyValue::is_truthy)
        };
        let known_hosts_file = py_fmt::str(&or_value(g("known_hosts_file"), s("")));
        let verify_ssl = g("verify_ssl").cloned().unwrap_or(PyValue::None);
        let ca_bundle = py_fmt::str(&or_value(g("ca_bundle"), s("")));
        let track_remote_pid = g("track_remote_pid").cloned().unwrap_or(PyValue::None);
        let retry = RetryPolicy::from_config(&PyValue::Dict(config.clone()))?;

        Ok(Self {
            raw: config.clone(),
            prefix,
            host,
            ssh_port,
            redfish_port,
            username,
            password: py_fmt::str(&password),
            privilege_mode,
            sudo_password: py_fmt::str(&sudo_password),
            su_password: py_fmt::str(&su_password),
            sudo_password_explicit: raw_sudo.is_truthy(),
            su_password_explicit: raw_su.is_truthy(),
            tunnel_enabled,
            known_hosts_file,
            verify_ssl,
            ca_bundle,
            track_remote_pid,
            retry,
        })
    }

    /// `ConnectionConfig._resolve_prefix(config, name)`.
    /// Python reference: cpact/system_connections/connection_config.py:189
    ///
    /// # Errors
    /// `AttributeError` when a non-`str` key is tested with `startswith`.
    pub fn resolve_prefix(config: &PyDict, name: Option<&str>) -> Result<String, PyException> {
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            let candidate = py_lower(name);
            if KNOWN_PREFIXES.contains(&candidate.as_str()) {
                return Ok(candidate);
            }
        }
        for prefix in KNOWN_PREFIXES {
            let want = format!("{prefix}_");
            for key in config.keys() {
                match &key.0 {
                    PyValue::Str(k) if k.starts_with(&want) => return Ok(prefix.to_owned()),
                    PyValue::Str(_) => {}
                    other => {
                        return Err(PyException::builtin(
                            "AttributeError",
                            format!("'{}' object has no attribute 'startswith'", other.tp_name()),
                        ));
                    }
                }
            }
        }
        Ok(String::new())
    }

    /// `(mode or self.privilege_mode or "none").lower()`.
    fn effective_mode(&self, mode: Option<&str>) -> String {
        let m = mode.filter(|m| !m.is_empty()).unwrap_or(if self.privilege_mode.is_empty() {
            PRIVILEGE_NONE
        } else {
            &self.privilege_mode
        });
        py_lower(m)
    }

    /// `privilege_password(mode=None)`. Python reference: cpact/system_connections/connection_config.py:204
    #[must_use]
    pub fn privilege_password(&self, mode: Option<&str>) -> String {
        let mode = self.effective_mode(mode);
        if mode == PRIVILEGE_SU {
            return self.su_password.clone();
        }
        if mode == PRIVILEGE_SUDO {
            return self.sudo_password.clone();
        }
        String::new()
    }

    /// `privilege_password_source(mode=None)`: `configured`, `login-fallback` or `none`.
    /// Python reference: cpact/system_connections/connection_config.py:213
    #[must_use]
    pub fn privilege_password_source(&self, mode: Option<&str>) -> &'static str {
        let mode = self.effective_mode(mode);
        let pick = |explicit: bool, pw: &str| {
            if explicit {
                "configured"
            } else if pw.is_empty() {
                "none"
            } else {
                "login-fallback"
            }
        };
        if mode == PRIVILEGE_SU {
            return pick(self.su_password_explicit, &self.su_password);
        }
        if mode == PRIVILEGE_SUDO {
            return pick(self.sudo_password_explicit, &self.sudo_password);
        }
        "none"
    }

    /// `repr(config)` (never shows secrets). Python reference: cpact/system_connections/connection_config.py:230
    #[must_use]
    pub fn repr(&self) -> String {
        format!(
            "ConnectionConfig(prefix={}, host={}, ssh_port={}, username={}, privilege_mode={}, tunnel={}, \
             password=***, sudo_password=***, su_password=***)",
            py_fmt::str_repr(&self.prefix),
            py_fmt::str_repr(&self.host),
            self.ssh_port,
            py_fmt::str_repr(&self.username),
            py_fmt::str_repr(&self.privilege_mode),
            if self.tunnel_enabled { "True" } else { "False" },
        )
    }
}

/// `@dataclass class TunnelAgentConfig`. Python reference: cpact/system_connections/connection_config.py:240
///
/// The fields hold the values Python stores: the config values as given (a JSON `null`
/// host stays `None`, a non-`str` host stays that object) and Python `int`s for the
/// ports and keepalive (`int(...)` results, exact beyond `i64`).
#[derive(Debug, Clone, PartialEq)]
pub struct TunnelAgentConfig {
    pub host: PyValue,
    pub username: PyValue,
    pub password: PyValue,
    pub ssh_port: PyValue,
    pub local_host: PyValue,
    pub ssh_local_port: PyValue,
    pub redfish_local_port: PyValue,
    pub keepalive: PyValue,
    pub known_hosts_file: PyValue,
    pub valid: bool,
    pub source: String,
}

impl Default for TunnelAgentConfig {
    fn default() -> Self {
        Self {
            host: s(""),
            username: s(""),
            password: s(""),
            ssh_port: PyValue::Int(22),
            local_host: s("localhost"),
            ssh_local_port: PyValue::Int(2222),
            redfish_local_port: PyValue::Int(8443),
            keepalive: PyValue::Int(30),
            known_hosts_file: s(""),
            valid: false,
            source: "none".to_owned(),
        }
    }
}

/// `int(x)` as the Python `int` value.
fn int_value(v: &PyValue) -> Result<PyValue, PyException> {
    Ok(cpact_pyshim::py_ops::int(v)?.to_value())
}

/// `d.get(key, default)` (cloned).
fn get_or(d: &PyValue, key: &str, default: PyValue) -> Result<PyValue, PyException> {
    Ok(dict_get(d, key)?.cloned().unwrap_or(default))
}

impl TunnelAgentConfig {
    /// `TunnelAgentConfig.from_config(tunnel_config, global_config=None)`.
    /// Python reference: cpact/system_connections/connection_config.py:277
    ///
    /// # Errors
    /// `int()` failures; `AttributeError`/`TypeError` for malformed sections.
    pub fn from_config(tunnel_config: &PyValue, global_config: &PyValue) -> Result<Self, PyException> {
        let empty = PyValue::Dict(PyDict::new());
        let tunnel_config = if tunnel_config.is_truthy() { tunnel_config } else { &empty };
        let global_config = if global_config.is_truthy() { global_config } else { &empty };

        let local_host = get_or(tunnel_config, "nodemanager_tunnel_local_host", s("localhost"))?;
        let ssh_local_port = int_value(&get_or(tunnel_config, "nodemanager_tunnel_ssh_local_port", PyValue::Int(2222))?)?;
        let redfish_local_port = int_value(&get_or(tunnel_config, "nodemanager_tunnel_redfish_local_port", PyValue::Int(8443))?)?;
        let keepalive = int_value(&get_or(tunnel_config, "nodemanager_tunnel_keepalive", PyValue::Int(30))?)?;

        // 1) Explicit agent credentials on the tunnel section (preferred).
        let mut host = get_or(tunnel_config, "tunnel_agent_host", s(""))?;
        let mut username = get_or(tunnel_config, "tunnel_agent_username", s(""))?;
        let mut password = get_or(tunnel_config, "tunnel_agent_password", s(""))?;
        let mut ssh_port = int_value(&get_or(tunnel_config, "tunnel_agent_ssh_port", PyValue::Int(22))?)?;
        let mut known_hosts_file = get_or(tunnel_config, "tunnel_agent_known_hosts_file", s(""))?;
        let mut source = "explicit".to_owned();

        // 2) Legacy indirection through a named global section.
        if !host.is_truthy() {
            let agent = get_or(tunnel_config, "nodemanager_tunnel_agent", s(""))?;
            if agent.is_truthy() && global_contains(global_config, &agent)? {
                let section = global_get(global_config, &agent)?.unwrap_or_else(|| empty.clone());
                let section = if section.is_truthy() { section } else { empty.clone() };
                let a = match &agent {
                    PyValue::Str(a) => py_lower(a),
                    other => {
                        return Err(PyException::builtin(
                            "AttributeError",
                            format!("'{}' object has no attribute 'lower'", other.tp_name()),
                        ));
                    }
                };
                host = or_value(dict_get(&section, &format!("{a}_host"))?, get_or(&section, "host", s(""))?);
                username = or_value(dict_get(&section, &format!("{a}_username"))?, get_or(&section, "username", s(""))?);
                password = or_value(dict_get(&section, &format!("{a}_password"))?, get_or(&section, "password", s(""))?);
                let port = match dict_get(&section, &format!("{a}_ssh_port"))? {
                    Some(v) => v.clone(),
                    None => get_or(&section, "ssh_port", PyValue::Int(22))?,
                };
                ssh_port = int_value(&port)?;
                if !known_hosts_file.is_truthy() {
                    known_hosts_file = or_value(
                        dict_get(&section, &format!("{a}_known_hosts_file"))?,
                        get_or(&section, "known_hosts_file", s(""))?,
                    );
                }
                source = format!("legacy_section:{}", py_fmt::str(&agent));
            }
        }

        let valid = host.is_truthy() && username.is_truthy() && password.is_truthy();
        Ok(Self {
            host,
            username,
            password,
            ssh_port,
            local_host,
            ssh_local_port,
            redfish_local_port,
            keepalive,
            known_hosts_file: or_value(Some(&known_hosts_file), s("")),
            valid,
            source,
        })
    }

    /// `missing()`: which required agent fields are empty.
    /// Python reference: cpact/system_connections/connection_config.py:329
    #[must_use]
    pub fn missing(&self) -> Vec<&'static str> {
        let mut gaps = Vec::new();
        if !self.host.is_truthy() {
            gaps.push("agent host");
        }
        if !self.username.is_truthy() {
            gaps.push("agent username");
        }
        if !self.password.is_truthy() {
            gaps.push("agent password");
        }
        gaps
    }

    /// `repr(agent)`. Python reference: cpact/system_connections/connection_config.py:340
    #[must_use]
    pub fn repr(&self) -> String {
        format!(
            "TunnelAgentConfig(host={}, username={}, ssh_port={}, source={}, valid={}, password=***)",
            py_fmt::repr(&self.host),
            py_fmt::repr(&self.username),
            py_fmt::str(&self.ssh_port),
            py_fmt::str_repr(&self.source),
            if self.valid { "True" } else { "False" },
        )
    }
}

/// `agent in global_config` (dict membership; unhashable keys raise `TypeError`).
fn global_contains(global: &PyValue, agent: &PyValue) -> Result<bool, PyException> {
    let key = hash_key(agent).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?;
    match global {
        PyValue::Dict(d) => Ok(d.contains_key(&key)),
        // CATCH-ALL: `global_config` is the parsed JSON object in CPACT.
        _ => Ok(false),
    }
}

/// `global_config.get(agent, {})`.
fn global_get(global: &PyValue, agent: &PyValue) -> Result<Option<PyValue>, PyException> {
    let key = hash_key(agent).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?;
    match global {
        PyValue::Dict(d) => Ok(d.get(&key).cloned()),
        // CATCH-ALL: as in `global_contains`.
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpact_pyshim::value::PyKey;

    fn dict(items: &[(&str, PyValue)]) -> PyDict {
        items.iter().map(|(k, v)| (PyKey::str(*k), v.clone())).collect()
    }

    #[test]
    fn from_dict_prefix_and_fallbacks() {
        let d = dict(&[
            ("inband_host", s("10.0.0.1")),
            ("inband_ssh_port", s("2222")),
            ("password", s("pw")),
            ("inband_privilege_mode", s("SUDO")),
        ]);
        let c = ConnectionConfig::from_dict(Some(&d), None).unwrap();
        assert_eq!(c.prefix, "inband");
        assert_eq!(c.ssh_port, 2222);
        assert_eq!(c.privilege_mode, "sudo");
        assert_eq!(c.sudo_password, "pw");
        assert!(!c.sudo_password_explicit);
        assert_eq!(c.privilege_password_source(None), "login-fallback");
        assert_eq!(
            c.repr(),
            "ConnectionConfig(prefix='inband', host='10.0.0.1', ssh_port=2222, username='', privilege_mode='sudo', \
             tunnel=False, password=***, sudo_password=***, su_password=***)"
        );
    }

    #[test]
    fn parse_optional_bool_forms() {
        assert_eq!(parse_optional_bool(&s(" Yes ")).unwrap(), Some(true));
        assert_eq!(parse_optional_bool(&PyValue::Int(0)).unwrap(), Some(false));
        assert_eq!(parse_optional_bool(&s("")).unwrap(), None);
        assert_eq!(
            parse_optional_bool(&PyValue::Float(1.0)).unwrap_err().final_line(),
            "ValueError: Invalid boolean config value: 1.0"
        );
    }

    #[test]
    fn tunnel_agent_legacy_section() {
        let tunnel = PyValue::Dict(dict(&[("nodemanager_tunnel_agent", s("Agent"))]));
        let global = PyValue::Dict(dict(&[(
            "Agent",
            PyValue::Dict(dict(&[("agent_host", s("h")), ("username", s("u")), ("agent_password", s("p"))])),
        )]));
        let a = TunnelAgentConfig::from_config(&tunnel, &global).unwrap();
        assert!(a.valid);
        assert_eq!(a.source, "legacy_section:Agent");
        assert_eq!(
            a.repr(),
            "TunnelAgentConfig(host='h', username='u', ssh_port=22, source='legacy_section:Agent', valid=True, password=***)"
        );
    }
}
