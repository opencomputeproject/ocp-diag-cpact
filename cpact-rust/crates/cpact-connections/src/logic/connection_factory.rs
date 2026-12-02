// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/connection_factory.py` (`ConnectionFactory`).
//!
//! Port notes:
//! * The singleton (`_instance`) and the class-level `_lock` are process statics. As in
//!   Python, one non-reentrant lock guards instance creation, the cache-miss path of
//!   `get_connection` (which constructs the connection while holding it) and
//!   `close_all_connections`; `reset_instance` detaches under the lock and closes after.
//! * `self.config = config or {}` aliases the caller's dict in Python (later
//!   `update`s are visible to the caller); the Rust factory keeps its own copy.
//! * `self.config` holds whatever JSON value the first initialization received
//!   ([`PyValue`]): a falsy one becomes `{}`, a non-empty list, string, number or `true`
//!   is kept, and the failure appears where Python's does: `self.config.get(...)` in
//!   `create_connection` (`AttributeError: 'list' object has no attribute 'get'`) or
//!   `self.config.update(...)` on a later initialization.
//! * Boundaries: connections are built with [`ConnectionFactory::default_boundaries`]
//!   ([`Boundaries::real`] unless a test installed others with
//!   [`ConnectionFactory::set_default_boundaries`]).
//! * The registry of lambdas (`_build_registry`) is the [`TypeKey`] match in
//!   `build`; `registry.get(type_key) is None` cannot happen for a key
//!   `_resolve_type_key` returns.

use std::sync::{Arc, Mutex};

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_builtins::hash_key;
use cpact_pyshim::py_ops::{attribute_error, py_iter};
use cpact_pyshim::value::{PyDict, PyValue, StrKey};
use cpact_utils::redaction::register_secrets_from_config;
use indexmap::IndexMap;

use super::base_connection::{ConnectionInterface, ExecKwargs, ExecResult};
use super::connection_config::{ConnectionConfig, py_lower};
use super::local_connection::LocalConnection;
use super::redfish_connection::RedfishConnection;
use super::ssh_connection::SshConnection;
use super::sys_api::{Boundaries, lock};
use super::tunnel_connection::TunnelConnection;
use super::tunneled_redfish_connection::TunneledRedfishConnection;

/// `ConnectionFactory._instance`.
static INSTANCE: Mutex<Option<Arc<ConnectionFactory>>> = Mutex::new(None);
/// `ConnectionFactory._lock` (a `threading.Lock`, not re-entrant).
static LOCK: Mutex<()> = Mutex::new(());
/// Boundaries for connections the factory builds (`None` = real).
static DEFAULT_BOUNDARIES: Mutex<Option<Boundaries>> = Mutex::new(None);

/// A resolved registry key (`_resolve_type_key`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeKey {
    Ssh,
    Redfish,
    Local,
    TunneledSsh,
    TunneledRedfish,
}

impl TypeKey {
    /// The registry key string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::Redfish => "redfish",
            Self::Local => "local",
            Self::TunneledSsh => "tunneled_ssh",
            Self::TunneledRedfish => "tunneled_redfish",
        }
    }
}

/// `class ConnectionFactory`. Python reference: cpact/system_connections/connection_factory.py:54
pub struct ConnectionFactory {
    /// `self.config`.
    config: Mutex<PyValue>,
    /// `self.connections` (`"{name}_{type}"` → connection).
    connections: Mutex<IndexMap<String, Arc<dyn ConnectionInterface>>>,
}

impl std::fmt::Debug for ConnectionFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionFactory").finish_non_exhaustive()
    }
}

/// `ValueError(msg)`.
fn value_error(msg: String) -> PyException {
    PyException::builtin("ValueError", msg)
}

/// `d.update(other)` for a truthy argument: a dict merges; any other iterable must yield
/// 2-item sequences (`PyDict_MergeFromSeq2`, items inserted one by one, so an error
/// leaves the earlier ones in place).
fn dict_update(d: &mut PyDict, other: &PyValue) -> Result<(), PyException> {
    if let PyValue::Dict(o) = other {
        for (k, v) in o {
            d.insert(k.clone(), v.clone());
        }
        return Ok(());
    }
    for (i, item) in py_iter(other)?.iter().enumerate() {
        // PySequence_Fast(item, "")
        let pair = py_iter(item).map_err(|_| {
            PyException::builtin("TypeError", format!("cannot convert dictionary update sequence element #{i} to a sequence"))
        })?;
        let [key, value] = pair.as_slice() else {
            return Err(value_error(format!(
                "dictionary update sequence element #{i} has length {}; 2 is required",
                pair.len()
            )));
        };
        let key = hash_key(key).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?;
        d.insert(key, value.clone());
    }
    Ok(())
}

impl ConnectionFactory {
    /// Install the boundaries the factory builds connections with (`None` = real).
    pub fn set_default_boundaries(b: Option<Boundaries>) {
        *lock(&DEFAULT_BOUNDARIES) = b;
    }

    /// The boundaries the factory builds connections with.
    #[must_use]
    pub fn default_boundaries() -> Boundaries {
        lock(&DEFAULT_BOUNDARIES).clone().unwrap_or_else(Boundaries::real)
    }

    /// `__new__`: the singleton, created under `_lock` on first use; `true` when this
    /// call created it.
    fn get_or_create() -> (Arc<Self>, bool) {
        if let Some(i) = lock(&INSTANCE).clone() {
            return (i, false);
        }
        let _g = lock(&LOCK);
        let mut slot = lock(&INSTANCE);
        match slot.as_ref() {
            Some(i) => (Arc::clone(i), false),
            None => {
                let i = Arc::new(Self {
                    config: Mutex::new(PyValue::Dict(PyDict::new())),
                    connections: Mutex::new(IndexMap::new()),
                });
                *slot = Some(Arc::clone(&i));
                (i, true)
            }
        }
    }

    /// `ConnectionFactory(config)`: `__new__` (singleton under `_lock`) then `__init__`
    /// (first call: `self.config = config or {}`, any JSON value kept as is; later calls:
    /// `self.config.update(config)` when `config` is truthy), then
    /// `register_secrets_from_config(config)`. `None` is Python's `config=None`.
    /// Python reference: cpact/system_connections/connection_factory.py:68
    ///
    /// # Errors
    /// What `self.config.update(config)` raises on a later call: `AttributeError` when the
    /// stored config is not a dict (`'list' object has no attribute 'update'`), and
    /// `dict.update`'s `TypeError`/`ValueError` for a non-mapping argument.
    pub fn new(config: Option<&PyValue>) -> Result<Arc<Self>, PyException> {
        let none = PyValue::None;
        let config = config.unwrap_or(&none);
        let (instance, created) = Self::get_or_create();
        // __init__
        if created {
            *lock(&instance.config) = if config.is_truthy() { config.clone() } else { PyValue::Dict(PyDict::new()) };
        } else if config.is_truthy() {
            let mut mine = lock(&instance.config);
            match &mut *mine {
                PyValue::Dict(d) => dict_update(d, config)?,
                // CATCH-ALL: only dicts have `.update` (list, str, int, float, bool).
                other => return Err(attribute_error(other, "update")),
            }
        }
        register_secrets_from_config(config);
        Ok(instance)
    }

    /// `ConnectionFactory.get_instance(config=None)`.
    /// Python reference: cpact/system_connections/connection_factory.py:81
    ///
    /// # Errors
    /// See [`Self::new`].
    pub fn get_instance(config: Option<&PyValue>) -> Result<Arc<Self>, PyException> {
        Self::new(config)
    }

    /// `ConnectionFactory.get_instance()` (no config): `__init__(None)` neither replaces
    /// nor updates the config, so it cannot raise.
    #[must_use]
    pub fn instance() -> Arc<Self> {
        let (instance, created) = Self::get_or_create();
        if created {
            *lock(&instance.config) = PyValue::Dict(PyDict::new());
        }
        instance
    }

    /// `ConnectionFactory.reset_instance()`: detach under the lock, close afterwards.
    /// Python reference: cpact/system_connections/connection_factory.py:86
    pub fn reset_instance() {
        let instance = {
            let _g = lock(&LOCK);
            lock(&INSTANCE).take()
        };
        if let Some(i) = instance {
            i.close_all_connections();
        }
    }

    /// `self.config` (a copy): normally a dict; any truthy JSON value the first
    /// initialization received (a list, string, number or `true`) is kept as is.
    #[must_use]
    pub fn config(&self) -> PyValue {
        lock(&self.config).clone()
    }

    /// `_resolve_type_key(connection_name, connection_type, connection_config)`.
    /// Python reference: cpact/system_connections/connection_factory.py:113
    ///
    /// # Errors
    /// `ValueError: Unsupported connection type: …`; `AttributeError` when the
    /// NodeManager section is not a dict.
    pub fn resolve_type_key(
        connection_name: &str,
        connection_type: &str,
        connection_config: &PyValue,
    ) -> Result<TypeKey, PyException> {
        let ctype = py_lower(connection_type);
        if py_lower(connection_name) == "local" || ctype == "local" {
            return Ok(TypeKey::Local);
        }
        let is_tunneled = if connection_name == "NodeManager" {
            match connection_config {
                PyValue::Dict(d) => d.get(&StrKey("nodemanager_tunnel")).is_some_and(PyValue::is_truthy),
                other => {
                    return Err(PyException::builtin(
                        "AttributeError",
                        format!("'{}' object has no attribute 'get'", other.tp_name()),
                    ));
                }
            }
        } else {
            false
        };
        if ctype == "ssh" {
            return Ok(if is_tunneled { TypeKey::TunneledSsh } else { TypeKey::Ssh });
        }
        if ctype == "redfish" {
            return Ok(if is_tunneled { TypeKey::TunneledRedfish } else { TypeKey::Redfish });
        }
        // Python reference: cpact/system_connections/connection_factory.py:131
        Err(value_error(format!("Unsupported connection type: {connection_type}")))
    }

    /// One registry entry (`_build_registry()[type_key](name, cfg)`).
    /// Python reference: cpact/system_connections/connection_factory.py:100
    /// `config` is `self.config` (create_connection has checked it is a dict).
    fn build(type_key: TypeKey, cfg: &PyValue, config: &PyDict) -> Result<Arc<dyn ConnectionInterface>, PyException> {
        let b = Self::default_boundaries();
        let empty = PyDict::new();
        // Non-local keys only get here with a non-empty dict section (create_connection).
        let cfg_dict = cfg.as_dict().unwrap_or(&empty);
        // self.config.get("NodeManagerTunnel", {})
        let tunnel = || config.get(&StrKey("NodeManagerTunnel")).cloned().unwrap_or_else(|| PyValue::Dict(PyDict::new()));
        Ok(match type_key {
            TypeKey::Ssh => SshConnection::new(cfg_dict, &b)?,
            TypeKey::Redfish => RedfishConnection::new(cfg_dict, config, &b)?,
            TypeKey::Local => LocalConnection::new(cfg, &b)?,
            TypeKey::TunneledSsh => TunnelConnection::new(config, cfg_dict, &tunnel(), &b)?,
            TypeKey::TunneledRedfish => TunneledRedfishConnection::new(cfg_dict, config, &tunnel(), &b)?,
        })
    }

    /// `create_connection(connection_name, connection_type)`.
    /// Python reference: cpact/system_connections/connection_factory.py:133
    ///
    /// # Errors
    /// `ValueError` for an unsupported type, a missing section or host; constructor and
    /// config-parsing exceptions.
    pub fn create_connection(
        &self,
        connection_name: &str,
        connection_type: &str,
    ) -> Result<Arc<dyn ConnectionInterface>, PyException> {
        // self.config.get(connection_name, {}): `AttributeError` when the config the factory
        // was first initialized with is not a dict (a JSON list, string, number or true).
        let config = match self.config() {
            PyValue::Dict(d) => d,
            // CATCH-ALL: only dicts have `.get`.
            other => return Err(attribute_error(&other, "get")),
        };
        let connection_config = config.get(&StrKey(connection_name)).cloned().unwrap_or_else(|| PyValue::Dict(PyDict::new()));
        let type_key = Self::resolve_type_key(connection_name, connection_type, &connection_config)?;
        if type_key != TypeKey::Local {
            // SSH/Redfish read host and credentials only from this section; an empty host
            // used to be retried against the local machine.
            let section = connection_config.as_dict().filter(|d| !d.is_empty());
            let Some(section) = section else {
                // Python reference: cpact/system_connections/connection_factory.py:155
                return Err(value_error(format!(
                    "Connection '{connection_name}' is not defined in the connection config (no '{connection_name}' section)."
                )));
            };
            if ConnectionConfig::from_dict(Some(section), None)?.host.is_empty() {
                // Python reference: cpact/system_connections/connection_factory.py:160
                return Err(value_error(format!(
                    "Connection '{connection_name}' has no host configured (expected '{}_host').",
                    py_lower(connection_name)
                )));
            }
        }
        Self::build(type_key, &connection_config, &config)
    }

    /// `get_connection(connection_name, connection_type)`: cached per
    /// `"{name}_{type}"`, double-checked under `_lock` (creation holds the lock).
    /// Python reference: cpact/system_connections/connection_factory.py:169
    ///
    /// # Errors
    /// What [`Self::create_connection`] raises.
    pub fn get_connection(
        &self,
        connection_name: &str,
        connection_type: &str,
    ) -> Result<Arc<dyn ConnectionInterface>, PyException> {
        let key = format!("{connection_name}_{connection_type}");
        if let Some(conn) = lock(&self.connections).get(&key) {
            return Ok(Arc::clone(conn));
        }
        let _g = lock(&LOCK);
        if let Some(conn) = lock(&self.connections).get(&key) {
            return Ok(Arc::clone(conn));
        }
        let conn = self.create_connection(connection_name, connection_type)?;
        lock(&self.connections).insert(key, Arc::clone(&conn));
        Ok(conn)
    }

    /// `close_all_connections()`: snapshot and clear under the lock, then disconnect each
    /// (exceptions swallowed). Python reference: cpact/system_connections/connection_factory.py:191
    pub fn close_all_connections(&self) {
        let connections: Vec<Arc<dyn ConnectionInterface>> = {
            let _g = lock(&LOCK);
            let mut map = lock(&self.connections);
            let list = map.values().cloned().collect();
            map.clear();
            list
        };
        for connection in connections {
            // Python reference: cpact/system_connections/connection_factory.py:199 (except Exception: pass)
            let _ = connection.disconnect();
        }
    }

    /// `ConnectionFactory.initialize(config=None)`.
    /// Python reference: cpact/system_connections/connection_factory.py:211
    ///
    /// # Errors
    /// See [`Self::new`].
    pub fn initialize(config: Option<&PyValue>) -> Result<Arc<Self>, PyException> {
        Self::get_instance(config)
    }

    /// `ConnectionFactory.get_connections()`: the singleton's cache (a snapshot; Python
    /// returns the live dict). Python reference: cpact/system_connections/connection_factory.py:216
    #[must_use]
    pub fn get_connections() -> IndexMap<String, Arc<dyn ConnectionInterface>> {
        lock(&Self::instance().connections).clone()
    }

    /// `ConnectionFactory.execute_command(connections, name, type, command, **kwargs)`
    /// (`connections` is ignored, as in Python).
    /// Python reference: cpact/system_connections/connection_factory.py:221
    ///
    /// # Errors
    /// What `get_connection`, `connect` or `execute_command` raise.
    pub fn execute_command(
        _connections: Option<&IndexMap<String, Arc<dyn ConnectionInterface>>>,
        connection_name: &str,
        connection_type: &str,
        command: &PyValue,
        kwargs: &ExecKwargs,
    ) -> Result<ExecResult, PyException> {
        let factory = Self::instance();
        let connection = factory.get_connection(connection_name, connection_type)?;
        if !connection.is_connected() {
            connection.connect()?;
        }
        connection.execute_command(command, kwargs)
    }

    /// `ConnectionFactory.disconnect_all(connections=None)`.
    /// Python reference: cpact/system_connections/connection_factory.py:242
    pub fn disconnect_all(_connections: Option<&IndexMap<String, Arc<dyn ConnectionInterface>>>) {
        Self::instance().close_all_connections();
    }

    /// The cached connection keys, in insertion order (`list(self.connections)`).
    #[must_use]
    pub fn connection_keys(&self) -> Vec<String> {
        lock(&self.connections).keys().cloned().collect()
    }

    /// `self.connections[key] = connection` (`connections` is a public attribute in
    /// Python; callers and tests can place a connection in the cache).
    pub fn insert_connection(&self, key: &str, connection: Arc<dyn ConnectionInterface>) {
        lock(&self.connections).insert(key.to_owned(), connection);
    }
}
