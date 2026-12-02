// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `paramiko` boundary (Python: `ssh_client.py`, `ssh_connection.py`, `ssh_tasks.py`,
//! `privilege.py`, and `sshtunnel`'s use of `HostKeys`).
//!
//! The traits mirror the paramiko objects CPACT touches, method for method:
//! `SSHClient` → [`SshClient`], `Transport` → [`SshTransport`], `Channel` →
//! [`SshChannel`], the `exec_command` file triple → [`ExecStreams`], `SFTPClient` →
//! [`SftpClient`], `MissingHostKeyPolicy` → [`MissingHostKeyPolicy`]. paramiko's
//! `HostKeys` parsing and the host-key check inside `SSHClient.connect` are library
//! code shared by every impl ([`host_keys`]).
//!
//! Not part of the boundary because CPACT never uses them: `exec_command(get_pty=,
//! environment=)`, `Transport.set_keepalive` (only `sshtunnel` sets keepalive, see
//! [`crate::tunnel`]), `Channel.sendall`, agent/key authentication.

pub mod host_keys;
pub mod mock;
pub mod real;
pub mod replay;
#[cfg(test)]
pub(crate) mod testserver;

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use cpact_pyshim::py_fmt::str_repr;
use cpact_pyshim::py_io::UnicodeDecodeError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::b64;
use crate::capture::ReplayMiss;
use crate::pyerr::{OsErrorClass, PyOsError};

/// A server/host public key (`paramiko.PKey`): the SSH wire blob and its type name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PKey {
    /// `key.get_name()` (`ssh-ed25519`, `ecdsa-sha2-nistp256`, `ssh-rsa`, ...).
    pub name: String,
    /// `key.asbytes()` as base64 (the known_hosts key field).
    pub base64: String,
}

impl PKey {
    /// Build from the wire blob (the type name is the blob's first SSH string).
    #[must_use]
    pub fn from_blob(blob: &[u8]) -> Option<Self> {
        let name = host_keys::ssh_string(blob, 0).map(|(s, _)| String::from_utf8_lossy(s).into_owned())?;
        Some(Self { name, base64: b64::encode(blob) })
    }

    /// `key.get_name()`.
    #[must_use]
    pub fn get_name(&self) -> &str {
        &self.name
    }

    /// `key.get_base64()`.
    #[must_use]
    pub fn get_base64(&self) -> &str {
        &self.base64
    }

    /// `key.asbytes()`.
    #[must_use]
    pub fn asbytes(&self) -> Vec<u8> {
        b64::decode_lenient(self.base64.as_bytes()).unwrap_or_default()
    }

    /// `key.fingerprint` (paramiko ≥ 3.2): `SHA256:` + unpadded base64 of the blob digest.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let digest = Sha256::digest(self.asbytes());
        format!("SHA256:{}", b64::encode(&digest).trim_end_matches('='))
    }
}

/// Python list repr of strings (`['password', 'publickey']`).
fn py_list_repr(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| str_repr(s)).collect();
    format!("[{}]", inner.join(", "))
}

/// Exceptions the paramiko calls raise, by the Python class CPACT's `except` clauses test.
/// `Display` equals `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum SshError {
    /// `paramiko.SSHException` (`Channel closed.`, `SSH session not active`, ...).
    #[error("{0}")]
    SshException(String),
    /// `paramiko.SSHException` raised inside an `except` block, so Python's traceback
    /// shows the handled exception as `__context__` ("During handling of the above
    /// exception, another exception occurred"): paramiko's `_check_banner` raises
    /// `SSHException("Error reading SSH protocol banner" + str(e))` over `EOFError()` or
    /// the socket error.
    #[error("{message}")]
    SshExceptionInContext { message: String, context: Box<SshError> },
    /// `paramiko.AuthenticationException` (`Authentication failed.`).
    #[error("{0}")]
    AuthenticationException(String),
    /// `paramiko.BadAuthenticationType`.
    #[error("{message}; allowed types: {}", py_list_repr(allowed_types))]
    BadAuthenticationType { message: String, allowed_types: Vec<String> },
    /// `ssh_client.UnknownHostKeyError` (raised by CPACT's policy; an `SSHException`).
    #[error("{0}")]
    UnknownHostKey(String),
    /// `paramiko.BadHostKeyException`.
    #[error("Host key for server '{hostname}' does not match: got '{}', expected '{}'", got.get_base64(), expected.get_base64())]
    BadHostKey { hostname: String, got: PKey, expected: PKey },
    /// `paramiko.ChannelException` (an `SSHException`).
    #[error("ChannelException({code}, {})", str_repr(text))]
    ChannelException { code: u32, text: String },
    /// `OSError` family: `socket.error`, `socket.timeout`, `socket.gaierror`,
    /// `NoValidConnectionsError`, SFTP `IOError`, local file errors.
    #[error(transparent)]
    Os(#[from] PyOsError),
    /// `EOFError`.
    #[error("{0}")]
    Eof(String),
    /// `paramiko.hostkeys.InvalidHostKey(line, exc)` (a plain `Exception`).
    #[error("({}, Error({}))", str_repr(line), str_repr(error))]
    InvalidHostKey { line: String, error: String },
    /// `UnicodeDecodeError` reading a known_hosts file in the locale encoding.
    #[error("{0}")]
    UnicodeDecode(String),
    /// Any other Python exception (`AttributeError`, `ValueError`, ...): class + message.
    #[error("{message}")]
    Other { class: String, message: String },
    /// Mock/replay had nothing scripted (not a Python exception).
    #[error(transparent)]
    Harness(#[from] ReplayMiss),
}

impl From<UnicodeDecodeError> for SshError {
    fn from(e: UnicodeDecodeError) -> Self {
        Self::UnicodeDecode(e.to_string())
    }
}

impl SshError {
    /// `socket.timeout(msg)` (`TimeoutError`).
    #[must_use]
    pub fn socket_timeout(msg: &str) -> Self {
        Self::Os(PyOsError::message(OsErrorClass::TimeoutError, msg))
    }

    /// `isinstance(e, paramiko.SSHException)`.
    #[must_use]
    pub fn is_ssh_exception(&self) -> bool {
        matches!(
            self,
            Self::SshException(_)
                | Self::SshExceptionInContext { .. }
                | Self::AuthenticationException(_)
                | Self::BadAuthenticationType { .. }
                | Self::UnknownHostKey(_)
                | Self::BadHostKey { .. }
                | Self::ChannelException { .. }
        )
    }

    /// `isinstance(e, paramiko.AuthenticationException)`.
    #[must_use]
    pub fn is_authentication_exception(&self) -> bool {
        matches!(self, Self::AuthenticationException(_) | Self::BadAuthenticationType { .. })
    }

    /// The class name as the last line of `traceback.format_exception` prints it
    /// (`module.QualName`, bare name for builtins).
    #[must_use]
    pub fn python_type(&self) -> String {
        let name = match self {
            Self::SshException(_) | Self::SshExceptionInContext { .. } => "paramiko.ssh_exception.SSHException",
            Self::AuthenticationException(_) => "paramiko.ssh_exception.AuthenticationException",
            Self::BadAuthenticationType { .. } => "paramiko.ssh_exception.BadAuthenticationType",
            // Python reference: cpact/system_connections/ssh_client.py:9
            Self::UnknownHostKey(_) => "cpact.system_connections.ssh_client.UnknownHostKeyError",
            Self::BadHostKey { .. } => "paramiko.ssh_exception.BadHostKeyException",
            Self::ChannelException { .. } => "paramiko.ssh_exception.ChannelException",
            Self::Os(e) if e.errno_none_with_message => "paramiko.ssh_exception.NoValidConnectionsError",
            Self::Os(e) if e.class == OsErrorClass::Gaierror => "socket.gaierror",
            Self::Os(e) => e.class.name(),
            Self::Eof(_) => "EOFError",
            Self::InvalidHostKey { .. } => "paramiko.hostkeys.InvalidHostKey",
            Self::UnicodeDecode(_) => "UnicodeDecodeError",
            Self::Other { class, .. } => class.as_str(),
            Self::Harness(_) => "ReplayMiss",
        };
        name.to_owned()
    }

    /// Final line of `traceback.format_exception(type(e), e, tb)`: `Type: str(e)`, or
    /// just `Type` when `str(e)` is empty.
    #[must_use]
    pub fn traceback_last_line(&self) -> String {
        let text = self.to_string();
        if text.is_empty() { self.python_type() } else { format!("{}: {text}", self.python_type()) }
    }

    /// `isinstance(e, OSError)` (includes `socket.error` and `socket.timeout`).
    #[must_use]
    pub fn is_os_error(&self) -> bool {
        matches!(self, Self::Os(_))
    }

    /// `isinstance(e, socket.timeout)`.
    #[must_use]
    pub fn is_socket_timeout(&self) -> bool {
        matches!(self, Self::Os(e) if e.is_timeout())
    }

    /// `isinstance(e, EOFError)`.
    #[must_use]
    pub fn is_eof(&self) -> bool {
        matches!(self, Self::Eof(_))
    }

    /// `isinstance(e, HOST_KEY_ERRORS)` (Python reference: cpact/system_connections/ssh_client.py:23).
    #[must_use]
    pub fn is_host_key_error(&self) -> bool {
        matches!(self, Self::UnknownHostKey(_) | Self::BadHostKey { .. })
    }

    /// `isinstance(e, _RECONNECT_EXCEPTIONS)` (Python reference: cpact/system_connections/ssh_connection.py:69).
    #[must_use]
    pub fn is_reconnect_exception(&self) -> bool {
        self.is_ssh_exception() || self.is_eof() || self.is_os_error()
    }

    /// paramiko's `NoValidConnectionsError(errors)`: `[Errno None] Unable to connect to
    /// port P on A or B` with the failed addresses sorted like Python tuples.
    #[must_use]
    pub fn no_valid_connections(port: u16, mut addrs: Vec<String>) -> Self {
        addrs.sort();
        let msg = match addrs.split_last() {
            Some((tail, body)) if !body.is_empty() => {
                format!("Unable to connect to port {port} on {} or {tail}", body.join(", "))
            }
            Some((tail, _)) => format!("Unable to connect to port {port} on {tail}"),
            None => format!("Unable to connect to port {port} on "),
        };
        Self::Os(PyOsError::errno_none(OsErrorClass::OSError, msg))
    }
}

/// `MissingHostKeyPolicy.missing_host_key(client, hostname, key)`.
pub trait MissingHostKeyPolicy: Send + Sync {
    /// Accept (Ok) or reject (Err) a server whose key is in no known_hosts.
    ///
    /// # Errors
    /// The exception the policy raises.
    fn missing_host_key(&self, hostname: &str, key: &PKey) -> Result<(), SshError>;
}

/// paramiko's default `RejectPolicy`.
#[derive(Debug, Default, Clone, Copy)]
pub struct RejectPolicy;

impl MissingHostKeyPolicy for RejectPolicy {
    fn missing_host_key(&self, hostname: &str, _key: &PKey) -> Result<(), SshError> {
        Err(SshError::SshException(format!("Server {} not found in known_hosts", str_repr(hostname))))
    }
}

/// `SSHClient.connect(...)` keyword arguments CPACT passes
/// (Python reference: cpact/system_connections/ssh_connection.py:121).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectParams {
    pub hostname: String,
    pub port: u16,
    pub username: String,
    /// `password=` (`None` → paramiko raises `No authentication methods available`).
    pub password: Option<String>,
    /// `timeout=` seconds for the TCP connect (and negotiation).
    pub timeout: Option<f64>,
    pub allow_agent: bool,
    pub look_for_keys: bool,
}

/// Factory for `paramiko.SSHClient()`.
pub trait SshApi: Send + Sync {
    /// `paramiko.SSHClient()`.
    fn ssh_client(&self) -> Arc<dyn SshClient>;
}

/// `paramiko.SSHClient`.
pub trait SshClient: Send + Sync {
    /// `client.load_system_host_keys()` (`~/.ssh/known_hosts`, `IOError` masked).
    ///
    /// # Errors
    /// `InvalidHostKey`, `UnicodeDecodeError` (not masked by paramiko).
    fn load_system_host_keys(&self) -> Result<(), SshError>;
    /// `client.load_host_keys(filename)`.
    ///
    /// # Errors
    /// `FileNotFoundError`/`OSError`, `InvalidHostKey`, `UnicodeDecodeError`.
    fn load_host_keys(&self, filename: &Path) -> Result<(), SshError>;
    /// `client.set_missing_host_key_policy(policy)`.
    fn set_missing_host_key_policy(&self, policy: Arc<dyn MissingHostKeyPolicy>);
    /// `client.connect(...)`: TCP, negotiation, host-key check, password auth.
    ///
    /// # Errors
    /// See [`SshError`]; the classes match paramiko's.
    fn connect(&self, params: &ConnectParams) -> Result<(), SshError>;
    /// `client.get_transport()`.
    fn get_transport(&self) -> Option<Arc<dyn SshTransport>>;
    /// `client.exec_command(command, timeout=timeout)`.
    ///
    /// # Errors
    /// Channel open/exec failures (`SSHException`), `AttributeError` when not connected.
    fn exec_command(&self, command: &str, timeout: Option<f64>) -> Result<ExecStreams, SshError>;
    /// `client.open_sftp()`.
    ///
    /// # Errors
    /// Subsystem or negotiation failure.
    fn open_sftp(&self) -> Result<Box<dyn SftpClient>, SshError>;
    /// `client.close()`.
    fn close(&self);
}

/// `paramiko.Transport`.
pub trait SshTransport: Send + Sync {
    /// `transport.is_active()`.
    fn is_active(&self) -> bool;
    /// `transport.open_session(timeout=timeout)` (`None` = the transport's
    /// `channel_timeout`, 3600 s). `SSHClient.exec_command` passes its own `timeout`.
    ///
    /// # Errors
    /// `SSH session not active`, `ChannelException`, `Timeout opening channel.`
    fn open_session(&self, timeout: Option<f64>) -> Result<Arc<dyn SshChannel>, SshError>;
    /// `transport._channels.values()` (read by `_close_client_bounded`).
    fn channels(&self) -> Vec<Arc<dyn SshChannel>>;
    /// `transport.get_remote_server_key()` (the key negotiated by `connect`; used by
    /// the recorder so a replay re-runs the known_hosts check locally).
    fn get_remote_server_key(&self) -> Option<PKey>;
}

/// `paramiko.Channel` (subset used by `ssh_connection.py`, `ssh_tasks.py`, `privilege.py`).
pub trait SshChannel: Send + Sync {
    /// `chan.recv_ready()`.
    fn recv_ready(&self) -> bool;
    /// `chan.recv(nbytes)`: `b""` at EOF/closed.
    ///
    /// # Errors
    /// `socket.timeout()` (empty message) when the channel timeout elapses.
    fn recv(&self, nbytes: usize) -> Result<Vec<u8>, SshError>;
    /// `chan.recv_stderr_ready()`.
    fn recv_stderr_ready(&self) -> bool;
    /// `chan.recv_stderr(nbytes)`.
    ///
    /// # Errors
    /// `socket.timeout()`.
    fn recv_stderr(&self, nbytes: usize) -> Result<Vec<u8>, SshError>;
    /// `chan.exit_status_ready()` (`closed or exit status received`).
    fn exit_status_ready(&self) -> bool;
    /// `chan.recv_exit_status()`: blocks; `-1` when the channel closed without one.
    fn recv_exit_status(&self) -> i64;
    /// `chan.settimeout(timeout)` (`None` = blocking).
    fn settimeout(&self, timeout: Option<Duration>);
    /// `chan.send(data)` → bytes sent.
    ///
    /// # Errors
    /// `OSError("Socket is closed")`, `socket.timeout()`.
    fn send(&self, data: &[u8]) -> Result<usize, SshError>;
    /// `chan.closed`.
    fn closed(&self) -> bool;
    /// `chan.eof_received`.
    fn eof_received(&self) -> bool;
    /// `chan.get_pty()` (term `vt100`, 80x24).
    ///
    /// # Errors
    /// `SSHException("Channel closed.")` when refused.
    fn get_pty(&self) -> Result<(), SshError>;
    /// `chan.invoke_shell()`.
    ///
    /// # Errors
    /// `SSHException("Channel closed.")` when refused.
    fn invoke_shell(&self) -> Result<(), SshError>;
    /// `chan.exec_command(command)` (used by `SSHClient.exec_command`).
    ///
    /// # Errors
    /// `SSHException("Channel closed.")` when refused.
    fn exec_command(&self, command: &str) -> Result<(), SshError>;
    /// `chan.shutdown(how)` (0 read, 1 write, 2 both).
    fn shutdown(&self, how: u8);
    /// `chan.close()`.
    fn close(&self);
}

/// `paramiko.SFTPClient`.
pub trait SftpClient: Send {
    /// `sftp.get(remotepath, localpath)`.
    ///
    /// # Errors
    /// `IOError`/`OSError`, `EOFError`.
    fn get(&self, remotepath: &str, localpath: &Path) -> Result<(), SshError>;
    /// `sftp.put(localpath, remotepath)`.
    ///
    /// # Errors
    /// `IOError`/`OSError`.
    fn put(&self, localpath: &Path, remotepath: &str) -> Result<(), SshError>;
    /// `sftp.close()`.
    fn close(&self);
}

/// The `(stdin, stdout, stderr)` triple `exec_command` returns; all three share one channel.
#[derive(Clone)]
pub struct ExecStreams {
    pub stdin: ChannelStdinFile,
    pub stdout: ChannelFile,
    pub stderr: ChannelFile,
}

impl ExecStreams {
    #[must_use]
    pub fn new(channel: Arc<dyn SshChannel>) -> Self {
        Self {
            stdin: ChannelStdinFile { channel: Arc::clone(&channel) },
            stdout: ChannelFile { channel: Arc::clone(&channel), stderr: false },
            stderr: ChannelFile { channel, stderr: true },
        }
    }
}

impl fmt::Debug for ExecStreams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ExecStreams")
    }
}

/// `paramiko.ChannelFile` / `ChannelStderrFile` (read side).
#[derive(Clone)]
pub struct ChannelFile {
    channel: Arc<dyn SshChannel>,
    stderr: bool,
}

impl ChannelFile {
    /// `file.channel`.
    #[must_use]
    pub fn channel(&self) -> &Arc<dyn SshChannel> {
        &self.channel
    }

    /// `file.read()`: everything until EOF (`BufferedFile.read` with no size).
    ///
    /// # Errors
    /// `socket.timeout()` from the channel timeout (partial data is lost, as in Python).
    pub fn read(&self) -> Result<Vec<u8>, SshError> {
        let mut out = Vec::new();
        loop {
            let chunk = if self.stderr { self.channel.recv_stderr(8192)? } else { self.channel.recv(8192)? };
            if chunk.is_empty() {
                return Ok(out);
            }
            out.extend_from_slice(&chunk);
        }
    }

    /// `file.close()`: closes the file object only, never the channel.
    pub fn close(&self) {}
}

/// `paramiko.ChannelStdinFile`.
#[derive(Clone)]
pub struct ChannelStdinFile {
    channel: Arc<dyn SshChannel>,
}

impl ChannelStdinFile {
    /// `stdin.channel`.
    #[must_use]
    pub fn channel(&self) -> &Arc<dyn SshChannel> {
        &self.channel
    }

    /// `stdin.close()`: flush, then `channel.shutdown_write()` (sends EOF).
    pub fn close(&self) {
        self.channel.shutdown(1);
    }
}

/// `SSHException("Timeout opening channel.")` (paramiko `Transport.open_channel`).
pub const CHANNEL_OPEN_TIMEOUT: &str = "Timeout opening channel.";

/// The `event.wait(0.1)` slice of paramiko's `Transport.open_channel` loop.
pub const CHANNEL_OPEN_SLICE: Duration = Duration::from_millis(100);

/// paramiko's give-up test after each [`CHANNEL_OPEN_SLICE`] of `open_channel`:
/// `start_ts + timeout < time.time()`, i.e. `timeout < elapsed`. False for NaN and
/// `+inf` (never times out); true after the first slice for 0 and negative timeouts.
#[must_use]
pub fn channel_open_expired(timeout: f64, elapsed_secs: f64) -> bool {
    timeout < elapsed_secs
}

/// `SSHClient.exec_command` on top of a transport (shared by every impl): open a
/// session, `settimeout(timeout)`, `exec_command(command)`.
///
/// # Errors
/// From `open_session` / `exec_command`; `AttributeError` when there is no transport.
pub fn exec_on_transport(
    transport: Option<Arc<dyn SshTransport>>,
    command: &str,
    timeout: Option<f64>,
) -> Result<ExecStreams, SshError> {
    let chan = open_exec_channel(transport, timeout)?;
    chan.exec_command(command)?;
    Ok(ExecStreams::new(chan))
}

/// The first two steps of `SSHClient.exec_command`: `self._transport.open_session(
/// timeout=timeout)`, then `chan.settimeout(timeout)`.
///
/// # Errors
/// From `open_session`; `AttributeError` when there is no transport.
pub fn open_exec_channel(transport: Option<Arc<dyn SshTransport>>, timeout: Option<f64>) -> Result<Arc<dyn SshChannel>, SshError> {
    let Some(t) = transport else {
        return Err(SshError::Other {
            class: "AttributeError".to_owned(),
            message: "'NoneType' object has no attribute 'open_session'".to_owned(),
        });
    };
    let chan = t.open_session(timeout)?;
    chan.settimeout(timeout.and_then(|s| Duration::try_from_secs_f64(s).ok()));
    Ok(chan)
}

/// What paramiko's `Message.add_string(command)` raises inside `Channel.exec_command`
/// for a command that is not `str`/`bytes` (`util.asbytes` hands it back unchanged;
/// `len()` or `BytesIO.write` then fails). Texts from the oracle (paramiko 4.0).
#[must_use]
pub fn add_string_type_error(command: &cpact_pyshim::value::PyValue) -> SshError {
    use cpact_pyshim::value::PyValue;
    let message = match command {
        PyValue::List(_) | PyValue::Tuple(_) | PyValue::Dict(_) => {
            format!("a bytes-like object is required, not '{}'", command.tp_name())
        }
        // CATCH-ALL: objects without `len()` (None, bool, int, float, date).
        other => format!("object of type '{}' has no len()", other.tp_name()),
    };
    SshError::Other { class: "TypeError".to_owned(), message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_exception_text() {
        let e = SshError::BadAuthenticationType {
            message: "Bad authentication type".into(),
            allowed_types: vec!["publickey".into()],
        };
        assert_eq!(e.to_string(), "Bad authentication type; allowed types: ['publickey']");
        assert!(e.is_ssh_exception() && e.is_reconnect_exception() && !e.is_host_key_error());
        let e = SshError::ChannelException { code: 2, text: "Connect failed".into() };
        assert_eq!(e.to_string(), "ChannelException(2, 'Connect failed')");
        let e = SshError::no_valid_connections(22, vec!["::1".into(), "127.0.0.1".into()]);
        assert_eq!(e.to_string(), "[Errno None] Unable to connect to port 22 on 127.0.0.1 or ::1");
        assert_eq!(e.python_type(), "paramiko.ssh_exception.NoValidConnectionsError");
        assert_eq!(SshError::socket_timeout("").traceback_last_line(), "TimeoutError");
        assert_eq!(
            SshError::UnknownHostKey("Host key for h is not in known_hosts.".into()).traceback_last_line(),
            "cpact.system_connections.ssh_client.UnknownHostKeyError: Host key for h is not in known_hosts."
        );
        assert!(e.is_os_error() && !e.is_socket_timeout());
        assert!(SshError::socket_timeout("timed out").is_socket_timeout());
        let e = SshError::InvalidHostKey { line: "h ssh-rsa AAA".into(), error: "Incorrect padding".into() };
        assert_eq!(e.to_string(), "('h ssh-rsa AAA', Error('Incorrect padding'))");
        assert_eq!(
            RejectPolicy
                .missing_host_key("[h]:2222", &PKey { name: "x".into(), base64: String::new() })
                .unwrap_err()
                .to_string(),
            "Server '[h]:2222' not found in known_hosts"
        );
    }

    /// paramiko's `open_channel` loop with a virtual clock: the channel opens at
    /// `open_at` seconds (`None` = never). `Ok(t)`: opened when checked at `t`;
    /// `Err(t)`: gave up at `t`; `Err(inf)`: still waiting after 100 s.
    fn simulate_open(timeout: f64, open_at: Option<f64>) -> Result<f64, f64> {
        let slice = CHANNEL_OPEN_SLICE.as_secs_f64();
        let mut now = 0.0;
        for _ in 0..1000 {
            // `event.wait(0.1)` returns early once the channel is open.
            if let Some(at) = open_at.filter(|at| *at <= now + slice) {
                return Ok(at);
            }
            now += slice;
            if channel_open_expired(timeout, now) {
                return Err(now);
            }
        }
        Err(f64::INFINITY)
    }

    #[test]
    fn channel_open_waits_like_paramiko() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        // A zero (or negative) timeout still gets one 0.1 s slice.
        assert_eq!(simulate_open(0.0, Some(0.05)), Ok(0.05));
        assert!(simulate_open(0.0, None).is_err_and(|t| close(t, 0.1)));
        assert!(simulate_open(-5.0, None).is_err_and(|t| close(t, 0.1)));
        assert!(simulate_open(f64::NEG_INFINITY, None).is_err_and(|t| close(t, 0.1)));
        assert!(simulate_open(0.01, Some(0.09)).is_ok());
        // Otherwise the first check past the timeout gives up.
        assert!(simulate_open(0.25, None).is_err_and(|t| close(t, 0.3)));
        assert!(simulate_open(0.25, Some(0.28)).is_ok());
        // NaN and +inf never time out.
        assert_eq!(simulate_open(f64::NAN, None), Err(f64::INFINITY));
        assert_eq!(simulate_open(f64::INFINITY, None), Err(f64::INFINITY));
        assert!(!channel_open_expired(f64::NAN, 1e9));
        assert!(channel_open_expired(0.0, 0.1));
    }

    #[test]
    fn add_string_errors_match_paramiko() {
        use cpact_pyshim::value::PyValue;
        // Texts from the oracle: `paramiko.Message().add_string(x)`.
        assert_eq!(add_string_type_error(&PyValue::Int(123)).to_string(), "object of type 'int' has no len()");
        assert_eq!(add_string_type_error(&PyValue::Bool(true)).to_string(), "object of type 'bool' has no len()");
        assert_eq!(add_string_type_error(&PyValue::Float(1.5)).to_string(), "object of type 'float' has no len()");
        assert_eq!(
            add_string_type_error(&PyValue::List(vec![])).to_string(),
            "a bytes-like object is required, not 'list'"
        );
        assert_eq!(add_string_type_error(&PyValue::Int(1)).python_type(), "TypeError");
    }

    #[test]
    fn pkey_fingerprint_matches_openssh_form() {
        // Blob: string "ssh-ed25519" + string(32 zero bytes).
        let mut blob = Vec::new();
        blob.extend_from_slice(&11u32.to_be_bytes());
        blob.extend_from_slice(b"ssh-ed25519");
        blob.extend_from_slice(&32u32.to_be_bytes());
        blob.extend_from_slice(&[0u8; 32]);
        let k = PKey::from_blob(&blob).unwrap();
        assert_eq!(k.get_name(), "ssh-ed25519");
        assert!(k.fingerprint().starts_with("SHA256:"));
        assert!(!k.fingerprint().ends_with('='));
        assert_eq!(k.asbytes(), blob);
    }
}
