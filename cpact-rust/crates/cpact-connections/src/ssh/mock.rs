// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Scripted paramiko double: a fake remote host whose channels unfold step by step.
//!
//! Every channel plays a list of [`ChannelEvent`]s; one event is consumed per poll
//! (`recv_ready`, `exit_status_ready`, ...) or per blocking wait, so a command "becomes
//! ready after N polls" (`Idle` events) and timeouts are scriptable (an `Idle` met by a
//! blocking `recv` with a channel timeout raises `socket.timeout()`). Interactive shells
//! answer what is sent through regex [`ShellStep`]s, so a `PrivilegedShell` conversation
//! (prompts, password, random markers) can be scripted or replayed.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::host_keys::HostKeyStore;
use super::{
    ConnectParams, ExecStreams, MissingHostKeyPolicy, PKey, SftpClient, SshApi, SshChannel, SshClient, SshError,
    SshTransport, exec_on_transport,
};
use crate::capture::{CapturedBytes, ReplayMiss};
use crate::pyerr::{OsErrorClass, PyOsError};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One step of a channel's life.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data")]
pub enum ChannelEvent {
    /// Data on stdout.
    Stdout(CapturedBytes),
    /// Data on stderr (extended data type 1).
    Stderr(CapturedBytes),
    /// Nothing arrives during this poll / timeout period.
    Idle,
    /// `exit-status` request.
    ExitStatus(i64),
    /// Remote EOF.
    Eof,
    /// Remote close.
    Close,
}

impl ChannelEvent {
    /// Stdout text event.
    #[must_use]
    pub fn out(text: &str) -> Self {
        Self::Stdout(text.into())
    }

    /// The usual end of a command: exit status, EOF, close.
    #[must_use]
    pub fn finish(status: i64) -> Vec<Self> {
        vec![Self::ExitStatus(status), Self::Eof, Self::Close]
    }
}

/// Interactive-shell rule: when the text sent since the previous match matches
/// `expect` (a regex), the `reply` events are queued; `$1`, `${name}` in reply text
/// expand from the match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellStep {
    pub expect: String,
    pub reply: Vec<ChannelEvent>,
}

/// SFTP outcome for one remote path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SftpScript {
    /// Remote file content (for `get`), or the accepted upload (for `put`).
    File(CapturedBytes),
    /// The SFTP call raises this.
    Error(SshError),
}

/// The fake remote host.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MockServer {
    /// Host key presented during negotiation (checked against known_hosts as paramiko does).
    pub server_key: Option<PKey>,
    /// Accepted password (`None` accepts any).
    #[serde(default)]
    pub password: Option<String>,
    /// Methods listed in USERAUTH_FAILURE (default: password, publickey).
    #[serde(default)]
    pub auth_methods: Option<Vec<String>>,
    /// Errors raised by successive connect attempts before one succeeds.
    #[serde(default)]
    pub connect_errors: VecDeque<SshError>,
    /// `exec_command` scripts by exact command text (FIFO per command).
    #[serde(default)]
    pub exec: IndexMap<String, VecDeque<Vec<ChannelEvent>>>,
    /// Script for commands with nothing queued.
    #[serde(default)]
    pub default_exec: Option<Vec<ChannelEvent>>,
    /// Output right after `invoke_shell` (MOTD, prompt).
    #[serde(default)]
    pub shell_banner: Vec<ChannelEvent>,
    /// Interactive-shell rules, consumed in order.
    #[serde(default)]
    pub shell: VecDeque<ShellStep>,
    /// `get_pty` is refused.
    #[serde(default)]
    pub pty_refused: bool,
    /// Remote files for SFTP (`get` reads, `put` writes).
    #[serde(default)]
    pub files: IndexMap<String, SftpScript>,
}

impl MockServer {
    /// Queue a script for `command`.
    pub fn on_exec(&mut self, command: &str, events: Vec<ChannelEvent>) -> &mut Self {
        self.exec.entry(command.to_owned()).or_default().push_back(events);
        self
    }
}

#[derive(Debug, Default)]
struct ChanState {
    events: VecDeque<ChannelEvent>,
    out: VecDeque<u8>,
    err: VecDeque<u8>,
    exit_status: Option<i64>,
    eof_received: bool,
    closed: bool,
    timeout: Option<Duration>,
    shell: bool,
    pending_sent: String,
    sent: Vec<u8>,
    eof_sent: bool,
}

impl ChanState {
    /// Apply one event; `true` if it was `Idle`.
    fn advance(&mut self) -> Option<bool> {
        let ev = self.events.pop_front()?;
        match ev {
            ChannelEvent::Stdout(b) => self.out.extend(b.0),
            ChannelEvent::Stderr(b) => self.err.extend(b.0),
            ChannelEvent::Idle => return Some(true),
            ChannelEvent::ExitStatus(s) => self.exit_status = Some(s),
            ChannelEvent::Eof => self.eof_received = true,
            ChannelEvent::Close => {
                self.closed = true;
                self.eof_received = true;
            }
        }
        Some(false)
    }
}

fn exhausted() -> SshError {
    SshError::Other {
        class: "MockScriptExhausted".to_owned(),
        message: "mock channel would block forever (script exhausted, no timeout set)".to_owned(),
    }
}

/// A scripted `paramiko.Channel`.
#[derive(Debug)]
pub struct MockChannel {
    server: Arc<Mutex<MockServer>>,
    st: Mutex<ChanState>,
    transcript: Mutex<Vec<String>>,
}

impl MockChannel {
    pub(crate) fn new(server: Arc<Mutex<MockServer>>) -> Self {
        Self { server, st: Mutex::new(ChanState::default()), transcript: Mutex::new(Vec::new()) }
    }

    /// Everything sent on this channel.
    #[must_use]
    pub fn sent(&self) -> Vec<u8> {
        lock(&self.st).sent.clone()
    }

    /// Whether EOF was sent (`shutdown_write` / `stdin.close()`).
    #[must_use]
    pub fn eof_sent(&self) -> bool {
        lock(&self.st).eof_sent
    }

    /// The `exec`/`shell` requests made on this channel.
    #[must_use]
    pub fn requests(&self) -> Vec<String> {
        lock(&self.transcript).clone()
    }

    fn recv_from(&self, nbytes: usize, stderr: bool) -> Result<Vec<u8>, SshError> {
        let mut st = lock(&self.st);
        loop {
            let buf = if stderr { &mut st.err } else { &mut st.out };
            if !buf.is_empty() {
                let n = nbytes.min(buf.len());
                return Ok(buf.drain(..n).collect());
            }
            if st.closed || st.eof_received {
                return Ok(Vec::new());
            }
            match st.advance() {
                Some(true) if st.timeout.is_some() => return Err(SshError::socket_timeout("")),
                Some(_) => {}
                None if st.timeout.is_some() => return Err(SshError::socket_timeout("")),
                None => return Err(exhausted()),
            }
        }
    }

    fn request(&self, what: &str, accept: bool) -> Result<(), SshError> {
        lock(&self.transcript).push(what.to_owned());
        if accept {
            Ok(())
        } else {
            let mut st = lock(&self.st);
            st.closed = true;
            Err(SshError::SshException("Channel closed.".to_owned()))
        }
    }
}

impl SshChannel for MockChannel {
    fn recv_ready(&self) -> bool {
        let mut st = lock(&self.st);
        if st.out.is_empty() {
            st.advance();
        }
        !st.out.is_empty()
    }

    fn recv(&self, nbytes: usize) -> Result<Vec<u8>, SshError> {
        self.recv_from(nbytes, false)
    }

    fn recv_stderr_ready(&self) -> bool {
        let mut st = lock(&self.st);
        if st.err.is_empty() {
            st.advance();
        }
        !st.err.is_empty()
    }

    fn recv_stderr(&self, nbytes: usize) -> Result<Vec<u8>, SshError> {
        self.recv_from(nbytes, true)
    }

    fn exit_status_ready(&self) -> bool {
        let mut st = lock(&self.st);
        if !(st.closed || st.exit_status.is_some()) {
            st.advance();
        }
        st.closed || st.exit_status.is_some()
    }

    fn recv_exit_status(&self) -> i64 {
        let mut st = lock(&self.st);
        while !(st.closed || st.exit_status.is_some()) {
            if st.advance().is_none() {
                break;
            }
        }
        st.exit_status.unwrap_or(-1)
    }

    fn settimeout(&self, timeout: Option<Duration>) {
        lock(&self.st).timeout = timeout;
    }

    fn send(&self, data: &[u8]) -> Result<usize, SshError> {
        let mut st = lock(&self.st);
        if st.closed {
            return Err(PyOsError::message(OsErrorClass::OSError, "Socket is closed").into());
        }
        st.sent.extend_from_slice(data);
        if st.shell {
            st.pending_sent.push_str(&String::from_utf8_lossy(data));
            let mut server = lock(&self.server);
            while let Some(step) = server.shell.front() {
                let Ok(re) = regex::Regex::new(&step.expect) else { break };
                let pending = st.pending_sent.clone();
                let Some(caps) = re.captures(&pending) else { break };
                let end = caps.get(0).map_or(0, |m| m.end());
                for ev in &step.reply {
                    let ev = match ev {
                        ChannelEvent::Stdout(b) => match std::str::from_utf8(&b.0) {
                            Ok(t) => {
                                let mut expanded = String::new();
                                caps.expand(t, &mut expanded);
                                ChannelEvent::Stdout(expanded.as_str().into())
                            }
                            Err(_) => ev.clone(),
                        },
                        // CATCH-ALL: only stdout text is templated.
                        _ => ev.clone(),
                    };
                    st.events.push_back(ev);
                }
                let rest = st.pending_sent.get(end..).unwrap_or_default().to_owned();
                st.pending_sent = rest;
                server.shell.pop_front();
            }
        }
        Ok(data.len())
    }

    fn closed(&self) -> bool {
        lock(&self.st).closed
    }

    fn eof_received(&self) -> bool {
        lock(&self.st).eof_received
    }

    fn get_pty(&self) -> Result<(), SshError> {
        let refused = lock(&self.server).pty_refused;
        self.request("pty-req", !refused)
    }

    fn invoke_shell(&self) -> Result<(), SshError> {
        self.request("shell", true)?;
        let banner = lock(&self.server).shell_banner.clone();
        let mut st = lock(&self.st);
        st.shell = true;
        st.events.extend(banner);
        Ok(())
    }

    fn exec_command(&self, command: &str) -> Result<(), SshError> {
        lock(&self.transcript).push(format!("exec {command}"));
        let script = {
            let mut server = lock(&self.server);
            let queued = server.exec.get_mut(command).and_then(VecDeque::pop_front);
            queued.or_else(|| server.default_exec.clone())
        };
        let Some(script) = script else {
            return Err(ReplayMiss { boundary: "ssh exec (mock)".to_owned(), key: command.to_owned() }.into());
        };
        lock(&self.st).events.extend(script);
        Ok(())
    }

    fn shutdown(&self, how: u8) {
        let mut st = lock(&self.st);
        if how == 0 || how == 2 {
            st.eof_received = true;
        }
        if how == 1 || how == 2 {
            st.eof_sent = true;
        }
    }

    fn close(&self) {
        let mut st = lock(&self.st);
        st.closed = true;
    }
}

/// A scripted `paramiko.Transport`.
#[derive(Debug)]
pub struct MockTransport {
    server: Arc<Mutex<MockServer>>,
    active: AtomicBool,
    channels: Mutex<Vec<Weak<MockChannel>>>,
    opened: Mutex<Vec<Arc<MockChannel>>>,
}

impl MockTransport {
    /// Simulate a dropped connection (`is_active()` turns false, open channels close).
    pub fn drop_connection(&self) {
        self.active.store(false, Ordering::SeqCst);
        for c in lock(&self.channels).iter().filter_map(Weak::upgrade) {
            c.close();
        }
    }

    /// Every channel opened so far (kept alive for inspection).
    #[must_use]
    pub fn opened(&self) -> Vec<Arc<MockChannel>> {
        lock(&self.opened).clone()
    }
}

impl SshTransport for MockTransport {
    fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    fn open_session(&self, _timeout: Option<f64>) -> Result<Arc<dyn SshChannel>, SshError> {
        if !self.is_active() {
            return Err(SshError::SshException("SSH session not active".to_owned()));
        }
        let c = Arc::new(MockChannel::new(Arc::clone(&self.server)));
        lock(&self.channels).push(Arc::downgrade(&c));
        lock(&self.opened).push(Arc::clone(&c));
        Ok(c)
    }

    fn channels(&self) -> Vec<Arc<dyn SshChannel>> {
        lock(&self.channels)
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|c| !c.closed())
            .map(|c| c as Arc<dyn SshChannel>)
            .collect()
    }

    fn get_remote_server_key(&self) -> Option<PKey> {
        lock(&self.server).server_key.clone()
    }
}

/// A scripted `paramiko.SSHClient`.
pub struct MockSshClient {
    server: Arc<Mutex<MockServer>>,
    store: Mutex<HostKeyStore>,
    transport: Mutex<Option<Arc<MockTransport>>>,
    connects: Mutex<Vec<ConnectParams>>,
}

impl MockSshClient {
    fn new(server: Arc<Mutex<MockServer>>) -> Self {
        Self {
            server,
            store: Mutex::new(HostKeyStore::default()),
            transport: Mutex::new(None),
            connects: Mutex::new(Vec::new()),
        }
    }

    /// The live mock transport, for fault injection.
    #[must_use]
    pub fn mock_transport(&self) -> Option<Arc<MockTransport>> {
        lock(&self.transport).clone()
    }

    /// Every `connect` call's parameters.
    #[must_use]
    pub fn connect_calls(&self) -> Vec<ConnectParams> {
        lock(&self.connects).clone()
    }
}

/// `SSHClient.open_sftp()` before `connect()`: `self._transport` is `None`
/// (verified against the oracle).
pub(crate) fn sftp_without_transport() -> SshError {
    SshError::Other {
        class: "AttributeError".to_owned(),
        message: "'NoneType' object has no attribute 'open_sftp_client'".to_owned(),
    }
}

/// paramiko's password-auth outcome for a scripted server.
pub(crate) fn authenticate(server: &MockServer, params: &ConnectParams) -> Result<(), SshError> {
    let Some(password) = &params.password else {
        return Err(SshError::SshException("No authentication methods available".to_owned()));
    };
    let methods = server.auth_methods.clone().unwrap_or_else(|| vec!["password".to_owned(), "publickey".to_owned()]);
    if !methods.iter().any(|m| m == "password") {
        return Err(SshError::BadAuthenticationType {
            message: "Bad authentication type".to_owned(),
            allowed_types: methods,
        });
    }
    if server.password.as_ref().is_some_and(|p| p != password) {
        return Err(SshError::AuthenticationException("Authentication failed.".to_owned()));
    }
    Ok(())
}

impl SshClient for MockSshClient {
    fn load_system_host_keys(&self) -> Result<(), SshError> {
        lock(&self.store).load_system_host_keys()
    }

    fn load_host_keys(&self, filename: &Path) -> Result<(), SshError> {
        lock(&self.store).load_host_keys(filename)
    }

    fn set_missing_host_key_policy(&self, policy: Arc<dyn MissingHostKeyPolicy>) {
        lock(&self.store).set_policy(policy);
    }

    fn connect(&self, params: &ConnectParams) -> Result<(), SshError> {
        lock(&self.connects).push(params.clone());
        let server = {
            let mut s = lock(&self.server);
            if let Some(e) = s.connect_errors.pop_front() {
                return Err(e);
            }
            s.clone()
        };
        let key = server.server_key.clone().ok_or_else(|| ReplayMiss {
            boundary: "ssh (mock)".to_owned(),
            key: format!("server key for {}:{}", params.hostname, params.port),
        })?;
        lock(&self.store).verify(&params.hostname, params.port, &key)?;
        authenticate(&server, params)?;
        *lock(&self.transport) = Some(Arc::new(MockTransport {
            server: Arc::clone(&self.server),
            active: AtomicBool::new(true),
            channels: Mutex::new(Vec::new()),
            opened: Mutex::new(Vec::new()),
        }));
        Ok(())
    }

    fn get_transport(&self) -> Option<Arc<dyn SshTransport>> {
        lock(&self.transport).clone().map(|t| t as Arc<dyn SshTransport>)
    }

    fn exec_command(&self, command: &str, timeout: Option<f64>) -> Result<ExecStreams, SshError> {
        exec_on_transport(self.get_transport(), command, timeout)
    }

    fn open_sftp(&self) -> Result<Box<dyn SftpClient>, SshError> {
        let Some(t) = self.get_transport() else {
            return Err(sftp_without_transport());
        };
        if !t.is_active() {
            return Err(SshError::SshException("SSH session not active".to_owned()));
        }
        Ok(Box::new(MockSftp { server: Arc::clone(&self.server) }))
    }

    fn close(&self) {
        if let Some(t) = lock(&self.transport).take() {
            t.drop_connection();
        }
    }
}

/// Scripted `SFTPClient` over [`MockServer::files`].
#[derive(Debug)]
pub struct MockSftp {
    server: Arc<Mutex<MockServer>>,
}

impl SftpClient for MockSftp {
    fn get(&self, remotepath: &str, localpath: &Path) -> Result<(), SshError> {
        // paramiko opens the local file before touching the remote one.
        let shown = localpath.display().to_string();
        std::fs::File::create(localpath).map_err(|e| PyOsError::from_io_open(&e, &shown))?;
        let script = lock(&self.server).files.get(remotepath).cloned();
        match script {
            Some(SftpScript::File(bytes)) => {
                std::fs::write(localpath, &bytes.0).map_err(|e| PyOsError::from_io_open(&e, &shown))?;
                Ok(())
            }
            Some(SftpScript::Error(e)) => Err(e),
            None => Err(PyOsError::errno(2, "No such file", None).into()),
        }
    }

    fn put(&self, localpath: &Path, remotepath: &str) -> Result<(), SshError> {
        if let Some(SftpScript::Error(e)) = lock(&self.server).files.get(remotepath) {
            return Err(e.clone());
        }
        let shown = localpath.display().to_string();
        std::fs::metadata(localpath).map_err(|e| PyOsError::from_io(&e, Some(&shown)))?;
        let bytes = std::fs::read(localpath).map_err(|e| PyOsError::from_io_open(&e, &shown))?;
        lock(&self.server).files.insert(remotepath.to_owned(), SftpScript::File(CapturedBytes(bytes)));
        Ok(())
    }

    fn close(&self) {}
}

/// `paramiko` double: every `SSHClient()` talks to the same [`MockServer`].
#[derive(Clone)]
pub struct MockSshApi {
    server: Arc<Mutex<MockServer>>,
    clients: Arc<Mutex<Vec<Arc<MockSshClient>>>>,
}

impl MockSshApi {
    #[must_use]
    pub fn new(server: MockServer) -> Self {
        Self { server: Arc::new(Mutex::new(server)), clients: Arc::new(Mutex::new(Vec::new())) }
    }

    /// Edit the server script while clients are live.
    pub fn with_server<R>(&self, f: impl FnOnce(&mut MockServer) -> R) -> R {
        f(&mut lock(&self.server))
    }

    /// Every client created so far.
    #[must_use]
    pub fn clients(&self) -> Vec<Arc<MockSshClient>> {
        lock(&self.clients).clone()
    }
}

impl SshApi for MockSshApi {
    fn ssh_client(&self) -> Arc<dyn SshClient> {
        let c = Arc::new(MockSshClient::new(Arc::clone(&self.server)));
        lock(&self.clients).push(Arc::clone(&c));
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::b64;

    pub(crate) fn test_key() -> PKey {
        let mut blob = Vec::new();
        blob.extend_from_slice(&11u32.to_be_bytes());
        blob.extend_from_slice(b"ssh-ed25519");
        blob.extend_from_slice(&32u32.to_be_bytes());
        blob.extend_from_slice(&[7u8; 32]);
        PKey::from_blob(&blob).unwrap()
    }

    struct AcceptAll;
    impl MissingHostKeyPolicy for AcceptAll {
        fn missing_host_key(&self, _: &str, _: &PKey) -> Result<(), SshError> {
            Ok(())
        }
    }

    fn params(password: Option<&str>) -> ConnectParams {
        ConnectParams {
            hostname: "bmc".into(),
            port: 22,
            username: "root".into(),
            password: password.map(str::to_owned),
            timeout: Some(30.0),
            allow_agent: false,
            look_for_keys: false,
        }
    }

    #[test]
    fn connect_retries_auth_and_host_keys() {
        let mut server = MockServer { server_key: Some(test_key()), password: Some("pw".into()), ..MockServer::default() };
        server.connect_errors.push_back(SshError::no_valid_connections(22, vec!["10.0.0.1".into()]));
        let api = MockSshApi::new(server);
        let c = api.ssh_client();
        // Default RejectPolicy: unknown host.
        let first = c.connect(&params(Some("pw"))).unwrap_err();
        assert!(first.is_os_error());
        let e = c.connect(&params(Some("pw"))).unwrap_err();
        assert_eq!(e.to_string(), "Server 'bmc' not found in known_hosts");
        c.set_missing_host_key_policy(Arc::new(AcceptAll));
        let e = c.connect(&params(Some("bad"))).unwrap_err();
        assert_eq!(e.to_string(), "Authentication failed.");
        assert!(matches!(c.connect(&params(None)), Err(SshError::SshException(m)) if m == "No authentication methods available"));
        c.connect(&params(Some("pw"))).unwrap();
        assert!(c.get_transport().unwrap().is_active());
        // Known key mismatch → BadHostKeyException even with AcceptAll.
        let dir = std::env::temp_dir().join(format!("cpact_mockssh_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let kh = dir.join("kh");
        let mut other = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        other.extend_from_slice(&[9u8; 32]);
        std::fs::write(&kh, format!("bmc ssh-ed25519 {}\n", b64::encode(&other))).unwrap();
        let c2 = api.ssh_client();
        c2.load_host_keys(&kh).unwrap();
        let e = c2.connect(&params(Some("pw"))).unwrap_err();
        assert!(e.is_host_key_error(), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exec_channel_becomes_ready_after_polls() {
        let mut server = MockServer { server_key: Some(test_key()), ..MockServer::default() };
        let mut events = vec![ChannelEvent::Idle, ChannelEvent::Idle, ChannelEvent::out("hello\n"), ChannelEvent::Stderr("warn".into())];
        events.extend(ChannelEvent::finish(3));
        server.on_exec("echo hello", events);
        server.on_exec("sleep 100", vec![ChannelEvent::Idle, ChannelEvent::Idle]);
        let api = MockSshApi::new(server);
        let c = api.ssh_client();
        c.set_missing_host_key_policy(Arc::new(AcceptAll));
        c.connect(&params(Some("x"))).unwrap();
        let s = c.exec_command("echo hello", None).unwrap();
        let ch = s.stdout.channel();
        assert!(!ch.recv_ready());
        assert!(!ch.recv_ready());
        assert!(ch.recv_ready());
        assert_eq!(ch.recv(65536).unwrap(), b"hello\n");
        assert!(ch.recv_stderr_ready());
        assert_eq!(ch.recv_stderr(65536).unwrap(), b"warn");
        assert!(ch.exit_status_ready());
        assert_eq!(ch.recv_exit_status(), 3);
        assert!(!ch.closed());
        assert!(ch.exit_status_ready());
        // A read with a timeout over an idle command raises socket.timeout().
        let s = c.exec_command("sleep 100", Some(10.0)).unwrap();
        let e = s.stdout.read().unwrap_err();
        assert!(e.is_socket_timeout() && e.to_string().is_empty());
        s.stdin.close();
        let mock = api.clients()[0].mock_transport().unwrap();
        assert!(mock.opened()[1].eof_sent());
        assert_eq!(c.get_transport().unwrap().channels().len(), 2);
        mock.drop_connection();
        assert!(s.stdout.channel().closed());
        assert!(c.exec_command("x", None).unwrap_err().to_string() == "SSH session not active");
    }

    #[test]
    fn shell_steps_template_random_markers() {
        let mut server = MockServer { server_key: Some(test_key()), ..MockServer::default() };
        server.shell_banner = vec![ChannelEvent::out("Welcome\r\n$ ")];
        server.shell.push_back(ShellStep {
            expect: r"sudo -i\n".into(),
            reply: vec![ChannelEvent::out("[sudo] password for root: ")],
        });
        server.shell.push_back(ShellStep { expect: r"secret\n".into(), reply: vec![ChannelEvent::out("\r\n# ")] });
        server.shell.push_back(ShellStep {
            expect: r"id -u; echo (__CPACT_[0-9a-f]{12}__[0-9a-f]{8}):\$\?\n".into(),
            reply: vec![ChannelEvent::out("0\r\n${1}:0\r\n# ")],
        });
        let api = MockSshApi::new(server);
        let c = api.ssh_client();
        c.set_missing_host_key_policy(Arc::new(AcceptAll));
        c.connect(&params(Some("x"))).unwrap();
        let ch = c.get_transport().unwrap().open_session(None).unwrap();
        ch.get_pty().unwrap();
        ch.invoke_shell().unwrap();
        ch.settimeout(Some(Duration::from_millis(500)));
        assert_eq!(ch.recv(4096).unwrap(), b"Welcome\r\n$ ");
        ch.send(b"sudo -i\n").unwrap();
        assert_eq!(ch.recv(4096).unwrap(), b"[sudo] password for root: ");
        ch.send(b"secret\n").unwrap();
        assert_eq!(ch.recv(4096).unwrap(), b"\r\n# ");
        ch.send(b"id -u; echo __CPACT_0123456789ab__deadbeef:$?\n").unwrap();
        assert_eq!(ch.recv(4096).unwrap(), b"0\r\n__CPACT_0123456789ab__deadbeef:0\r\n# ");
        assert!(ch.recv(4096).unwrap_err().is_socket_timeout());
        ch.shutdown(2);
        ch.close();
        assert!(ch.send(b"x").unwrap_err().to_string() == "Socket is closed");
    }

    #[test]
    fn sftp_get_put() {
        let mut server = MockServer { server_key: Some(test_key()), ..MockServer::default() };
        server.files.insert("/var/log/x".into(), SftpScript::File("data".into()));
        let api = MockSshApi::new(server);
        let c = api.ssh_client();
        c.set_missing_host_key_policy(Arc::new(AcceptAll));
        c.connect(&params(Some("x"))).unwrap();
        let sftp = c.open_sftp().unwrap();
        let dir = std::env::temp_dir().join(format!("cpact_mocksftp_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        sftp.get("/var/log/x", &dir.join("x")).unwrap();
        assert_eq!(std::fs::read(dir.join("x")).unwrap(), b"data");
        assert_eq!(sftp.get("/nope", &dir.join("n")).unwrap_err().to_string(), "[Errno 2] No such file");
        assert!(dir.join("n").exists(), "paramiko creates the local file first");
        sftp.put(&dir.join("x"), "/tmp/up").unwrap();
        let e = sftp.put(&dir.join("missing"), "/tmp/up2").unwrap_err();
        assert!(e.is_os_error());
        sftp.close();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
