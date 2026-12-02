// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/ssh_client.py` (`UnknownHostKeyError`,
//! `_RejectUnknownHostPolicy`, `HOST_KEY_ERRORS`, `create_ssh_client`,
//! `_PREFERRED_KEY_TYPES`, `load_known_host_key`).
//!
//! `UnknownHostKeyError` is [`SshError::UnknownHostKey`] and `HOST_KEY_ERRORS` is
//! [`SshError::is_host_key_error`] (boundary types, `translation/boundaries.md` S5-S11).

use std::path::Path;
use std::sync::Arc;

use cpact_pyshim::py_fmt;
use cpact_pyshim::py_os_path;
use cpact_pyshim::value::PyValue;

use crate::ssh::host_keys::HostKeys;
use crate::ssh::{MissingHostKeyPolicy, PKey, SshApi, SshClient, SshError};

/// `class _RejectUnknownHostPolicy(paramiko.RejectPolicy)`.
/// Python reference: cpact/system_connections/ssh_client.py:13
#[derive(Debug, Default, Clone, Copy)]
pub struct RejectUnknownHostPolicy;

impl MissingHostKeyPolicy for RejectUnknownHostPolicy {
    fn missing_host_key(&self, hostname: &str, key: &PKey) -> Result<(), SshError> {
        // Python reference: cpact/system_connections/ssh_client.py:15
        Err(SshError::UnknownHostKey(format!(
            "Host key for {hostname} ({} {}) is not in known_hosts. Verify the key out-of-band and add it to \
             ~/.ssh/known_hosts or the connection's known_hosts_file.",
            key.get_name(),
            key.fingerprint()
        )))
    }
}

/// `isinstance(e, HOST_KEY_ERRORS)`. Python reference: cpact/system_connections/ssh_client.py:23
#[must_use]
pub fn is_host_key_error(e: &SshError) -> bool {
    e.is_host_key_error()
}

/// `create_ssh_client(known_hosts_path=None)`. Python reference: cpact/system_connections/ssh_client.py:26
///
/// # Errors
/// What `load_system_host_keys` / `load_host_keys` raise.
pub fn create_ssh_client(api: &dyn SshApi, known_hosts_path: Option<&str>) -> Result<Arc<dyn SshClient>, SshError> {
    let client = api.ssh_client();
    client.load_system_host_keys()?;
    if let Some(path) = known_hosts_path.filter(|p| !p.is_empty()) {
        client.load_host_keys(Path::new(path))?;
    }
    client.set_missing_host_key_policy(Arc::new(RejectUnknownHostPolicy));
    Ok(client)
}

/// `_PREFERRED_KEY_TYPES`. Python reference: cpact/system_connections/ssh_client.py:42
pub const PREFERRED_KEY_TYPES: [&str; 5] =
    ["ssh-ed25519", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521", "ssh-rsa"];

/// `load_known_host_key(hostname, port=22, known_hosts_path=None)`; `port` is the Python
/// `int` the caller has (exact beyond `i64`).
/// Python reference: cpact/system_connections/ssh_client.py:51
///
/// # Errors
/// `UnknownHostKeyError` when no key is provisioned; `HostKeys.load` errors.
pub fn load_known_host_key(hostname: &str, port: &PyValue, known_hosts_path: Option<&str>) -> Result<PKey, SshError> {
    let mut host_keys = HostKeys::new();
    let system_path = py_os_path::expanduser(&py_os_path::join("~", &[".ssh", "known_hosts"]));
    // Python reference: cpact/system_connections/ssh_client.py:65
    if py_os_path::exists(&system_path) {
        host_keys.load(Path::new(&system_path))?;
    }
    if let Some(path) = known_hosts_path.filter(|p| !p.is_empty()) {
        host_keys.load(Path::new(path))?;
    }

    // `hostname if int(port) == 22 else f"[{hostname}]:{port}"`
    let lookup_name = if matches!(port, PyValue::Int(22)) { hostname.to_owned() } else { format!("[{hostname}]:{}", py_fmt::str(port)) };
    let entry = host_keys.lookup_dict(&lookup_name).filter(|e| !e.is_empty());
    let Some(entry) = entry else {
        // Python reference: cpact/system_connections/ssh_client.py:73
        return Err(SshError::UnknownHostKey(format!(
            "Host key for {lookup_name} is not in known_hosts. Verify the key out-of-band and add it to \
             ~/.ssh/known_hosts or the configured known_hosts file."
        )));
    };
    for key_type in PREFERRED_KEY_TYPES {
        if entry.contains(key_type)
            && let Some(k) = entry.get(key_type)
        {
            return Ok(k.clone());
        }
    }
    entry.values().first().map(|k| (*k).clone()).ok_or_else(|| {
        // `next(iter(entry.values()))` on an empty entry: unreachable (checked above).
        SshError::Other { class: "StopIteration".to_owned(), message: String::new() }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_message() {
        let k = PKey { name: "ssh-ed25519".into(), base64: String::new() };
        let e = RejectUnknownHostPolicy.missing_host_key("[h]:2222", &k).unwrap_err();
        assert!(e.to_string().starts_with("Host key for [h]:2222 (ssh-ed25519 SHA256:"));
        assert!(is_host_key_error(&e));
    }

    #[test]
    fn missing_known_hosts_file_raises() {
        let e = load_known_host_key("h", &PyValue::Int(2222), Some("Z:\\definitely\\missing\\known_hosts")).unwrap_err();
        assert!(matches!(e, SshError::Os(_)), "{e:?}");
    }
}
