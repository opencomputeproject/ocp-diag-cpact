// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Record/replay for the paramiko boundary.
//!
//! Capture boundary name: `"ssh"`. A recording wraps any [`SshApi`] (normally
//! [`super::real::RealSshApi`]) and turns what each channel *observed* into the
//! scripted-mock vocabulary ([`ChannelEvent`], [`ShellStep`]): a poll that found
//! nothing becomes `Idle`, data becomes `Stdout`/`Stderr`, the end becomes
//! `ExitStatus`/`Eof`/`Close`. Replay feeds those scripts to [`MockChannel`], so a
//! replayed poll loop sees the same sequence the recorded one saw (P28).
//!
//! Interactive shells are recorded as `ShellStep`s: the text sent becomes the
//! `expect` regex, the output until the next send becomes the reply. Two rules keep
//! them replayable and safe:
//!
//! - **Random markers** (`__CPACT_<12 hex>__<8 hex>` and `..__resync_<8 hex>`,
//!   Python reference: cpact/system_connections/privilege.py:93,272,316) become
//!   capture groups in `expect` and `${n}` in the reply.
//! - **Secrets** given to [`Redactor`] never reach a capture: in sent text they become
//!   `.+?` (any secret matches on replay), in output and keys they become `***`.
//!   The connect password is recorded only as `password_set`.
//!
//! Host-key checks are library logic shared by every impl: a recording stores the
//! negotiated server key and a replay re-runs the known_hosts/policy check locally.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::host_keys::HostKeyStore;
use super::mock::{ChannelEvent, MockChannel, MockServer, ShellStep, sftp_without_transport};
use super::{
    ConnectParams, ExecStreams, MissingHostKeyPolicy, PKey, SftpClient, SshApi, SshChannel, SshClient, SshError,
    SshTransport, exec_on_transport,
};
use crate::capture::{CaptureFile, CaptureSource, CapturedBytes, Recorder, ReplayMiss, ReplayStore};
use crate::pyerr::PyOsError;

/// Capture `boundary` field for SSH.
pub const BOUNDARY: &str = "ssh";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marker pattern of `PrivilegedShell` (`_marker_prefix` + 8 hex, or `resync_` + 8 hex).
pub const MARKER_RE: &str = r"__CPACT_[0-9a-f]{12}__(?:resync_)?[0-9a-f]{8}";

/// Secret redaction and marker generalization shared by record and replay.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    /// Secrets to keep out of captures (empty strings are ignored).
    #[must_use]
    pub fn new(secrets: &[String]) -> Self {
        Self { secrets: secrets.iter().filter(|s| !s.is_empty()).cloned().collect() }
    }

    /// Text stored in keys and outputs: every secret replaced by `***`.
    #[must_use]
    pub fn mask(&self, text: &str) -> String {
        self.secrets.iter().fold(text.to_owned(), |t, s| t.replace(s.as_str(), "***"))
    }

    /// `expect` regex for sent text and the markers it contains, in order.
    #[must_use]
    pub fn expect_pattern(&self, sent: &str) -> (String, Vec<String>) {
        let marker = regex::Regex::new(MARKER_RE).ok();
        let mut pattern = String::new();
        let mut markers: Vec<String> = Vec::new();
        let mut rest = sent;
        loop {
            let next_marker = marker.as_ref().and_then(|re| re.find(rest)).map(|m| (m.start(), m.end(), true));
            let next_secret = self
                .secrets
                .iter()
                .filter_map(|s| rest.find(s.as_str()).map(|i| (i, i.saturating_add(s.len()), false)))
                .min_by_key(|(start, _, _)| *start);
            let next = match (next_marker, next_secret) {
                (Some(m), Some(s)) => Some(if s.0 < m.0 { s } else { m }),
                (m, s) => m.or(s),
            };
            let Some((start, end, is_marker)) = next else {
                pattern.push_str(&regex::escape(rest));
                return (pattern, markers);
            };
            pattern.push_str(&regex::escape(rest.get(..start).unwrap_or_default()));
            if is_marker {
                markers.push(rest.get(start..end).unwrap_or_default().to_owned());
                pattern.push('(');
                pattern.push_str(MARKER_RE);
                pattern.push(')');
            } else {
                pattern.push_str(".+?");
            }
            rest = rest.get(end..).unwrap_or_default();
        }
    }

    /// Reply text for a step: `$` escaped for `Captures::expand`, markers → `${n}`,
    /// secrets → `***`.
    #[must_use]
    pub fn reply_text(&self, text: &str, markers: &[String]) -> String {
        let mut t = self.mask(text).replace('$', "$$");
        for (i, m) in markers.iter().enumerate() {
            t = t.replace(m.as_str(), &format!("${{{}}}", i.saturating_add(1)));
        }
        t
    }
}

/// Request key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum SshKey {
    Connect { hostname: String, port: u16, username: String, password_set: bool, timeout: Option<f64> },
    OpenSession { hostname: String, port: u16, timeout: Option<f64> },
    Exec { hostname: String, port: u16, command: String },
    Shell { hostname: String, port: u16 },
    OpenSftp { hostname: String, port: u16 },
    SftpGet { hostname: String, port: u16, remotepath: String },
    SftpPut { hostname: String, port: u16, remotepath: String },
}

/// Outcome of `SSHClient.connect`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectRecord {
    /// Raised before a key was negotiated (socket, banner, timeout).
    #[serde(default)]
    pub pre_error: Option<SshError>,
    /// The server's host key (checked again on replay).
    #[serde(default)]
    pub server_key: Option<PKey>,
    /// Raised by authentication.
    #[serde(default)]
    pub auth_error: Option<SshError>,
}

/// An `exec_command` channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRecord {
    #[serde(default)]
    pub refused: bool,
    pub events: Vec<ChannelEvent>,
}

/// A `get_pty` + `invoke_shell` channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellRecord {
    #[serde(default)]
    pub pty_refused: bool,
    #[serde(default)]
    pub shell_refused: bool,
    pub banner: Vec<ChannelEvent>,
    pub steps: Vec<ShellStep>,
}

/// Recorded response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value")]
pub enum SshResponse {
    Connect(ConnectRecord),
    Open(Result<(), SshError>),
    Exec(ExecRecord),
    Shell(ShellRecord),
    /// SFTP `get` content (`Some`) / `put` acknowledgement (`None`), or the error.
    Sftp(Result<Option<CapturedBytes>, SshError>),
}

/// Capture type of the SSH boundary.
pub type SshCapture = CaptureFile<SshKey, SshResponse>;

type Target = (String, u16);

fn mismatch(key: &SshKey) -> SshError {
    SshError::Harness(ReplayMiss { boundary: BOUNDARY.to_owned(), key: format!("{key:?} (recorded response has another kind)") })
}

fn connect_key(params: &ConnectParams) -> SshKey {
    SshKey::Connect {
        hostname: params.hostname.clone(),
        port: params.port,
        username: params.username.clone(),
        password_set: params.password.is_some(),
        timeout: params.timeout,
    }
}

// ---------------------------------------------------------------------------------
// Replay.
// ---------------------------------------------------------------------------------

/// Replays an [`SshCapture`].
#[derive(Clone)]
pub struct ReplaySshApi {
    store: Arc<ReplayStore<SshResponse>>,
    redactor: Redactor,
}

impl ReplaySshApi {
    #[must_use]
    pub fn new(capture: SshCapture, redactor: Redactor) -> Self {
        Self { store: Arc::new(ReplayStore::from_capture(capture)), redactor }
    }

    /// Recorded requests that were never replayed.
    #[must_use]
    pub fn unconsumed(&self) -> Vec<String> {
        self.store.unconsumed()
    }
}

impl SshApi for ReplaySshApi {
    fn ssh_client(&self) -> Arc<dyn SshClient> {
        Arc::new(ReplaySshClient {
            store: Arc::clone(&self.store),
            redactor: self.redactor.clone(),
            hostkeys: Mutex::new(HostKeyStore::default()),
            transport: Mutex::new(None),
        })
    }
}

struct ReplaySshClient {
    store: Arc<ReplayStore<SshResponse>>,
    redactor: Redactor,
    hostkeys: Mutex<HostKeyStore>,
    transport: Mutex<Option<Arc<ReplayTransport>>>,
}

struct ReplayTransport {
    store: Arc<ReplayStore<SshResponse>>,
    redactor: Redactor,
    target: Target,
    active: AtomicBool,
    server_key: Option<PKey>,
    channels: Mutex<Vec<Weak<ReplayChannel>>>,
}

impl ReplayTransport {
    fn take(&self, key: &SshKey) -> Result<SshResponse, SshError> {
        Ok(self.store.take(key)?)
    }
}

impl SshClient for ReplaySshClient {
    fn load_system_host_keys(&self) -> Result<(), SshError> {
        lock(&self.hostkeys).load_system_host_keys()
    }

    fn load_host_keys(&self, filename: &Path) -> Result<(), SshError> {
        lock(&self.hostkeys).load_host_keys(filename)
    }

    fn set_missing_host_key_policy(&self, policy: Arc<dyn MissingHostKeyPolicy>) {
        lock(&self.hostkeys).set_policy(policy);
    }

    fn connect(&self, params: &ConnectParams) -> Result<(), SshError> {
        let key = connect_key(params);
        let rec = match self.store.take(&key)? {
            SshResponse::Connect(rec) => rec,
            // CATCH-ALL: any other response kind under a Connect key is a corrupt capture.
            _ => return Err(mismatch(&key)),
        };
        if let Some(e) = rec.pre_error {
            return Err(e);
        }
        let t = Arc::new(ReplayTransport {
            store: Arc::clone(&self.store),
            redactor: self.redactor.clone(),
            target: (params.hostname.clone(), params.port),
            active: AtomicBool::new(true),
            server_key: rec.server_key.clone(),
            channels: Mutex::new(Vec::new()),
        });
        *lock(&self.transport) = Some(t);
        if let Some(k) = &rec.server_key {
            let store = lock(&self.hostkeys).clone();
            store.verify(&params.hostname, params.port, k)?;
        }
        if params.password.is_none() {
            return Err(SshError::SshException("No authentication methods available".to_owned()));
        }
        rec.auth_error.map_or(Ok(()), Err)
    }

    fn get_transport(&self) -> Option<Arc<dyn SshTransport>> {
        lock(&self.transport).clone().map(|t| t as Arc<dyn SshTransport>)
    }

    fn exec_command(&self, command: &str, timeout: Option<f64>) -> Result<ExecStreams, SshError> {
        exec_on_transport(self.get_transport(), command, timeout)
    }

    fn open_sftp(&self) -> Result<Box<dyn SftpClient>, SshError> {
        let Some(t) = lock(&self.transport).clone() else {
            return Err(sftp_without_transport());
        };
        if !t.is_active() {
            return Err(SshError::SshException("SSH session not active".to_owned()));
        }
        let key = SshKey::OpenSftp { hostname: t.target.0.clone(), port: t.target.1 };
        match t.take(&key)? {
            SshResponse::Open(r) => r?,
            // CATCH-ALL: corrupt capture.
            _ => return Err(mismatch(&key)),
        }
        Ok(Box::new(ReplaySftp { transport: t }))
    }

    fn close(&self) {
        if let Some(t) = lock(&self.transport).take() {
            t.active.store(false, Ordering::SeqCst);
            for c in lock(&t.channels).iter().filter_map(Weak::upgrade) {
                c.close();
            }
        }
    }
}

impl SshTransport for ReplayTransport {
    fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    fn open_session(&self, timeout: Option<f64>) -> Result<Arc<dyn SshChannel>, SshError> {
        if !self.is_active() {
            return Err(SshError::SshException("SSH session not active".to_owned()));
        }
        let key = SshKey::OpenSession { hostname: self.target.0.clone(), port: self.target.1, timeout };
        match self.take(&key)? {
            SshResponse::Open(r) => r?,
            // CATCH-ALL: corrupt capture.
            _ => return Err(mismatch(&key)),
        }
        let server = Arc::new(Mutex::new(MockServer::default()));
        let c = Arc::new(ReplayChannel {
            store: Arc::clone(&self.store),
            redactor: self.redactor.clone(),
            target: self.target.clone(),
            inner: MockChannel::new(Arc::clone(&server)),
            server,
            shell_taken: AtomicBool::new(false),
            shell_refused: AtomicBool::new(false),
        });
        lock(&self.channels).push(Arc::downgrade(&c));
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
        self.server_key.clone()
    }
}

/// A replayed channel: a [`MockChannel`] whose script is loaded when the request
/// (`exec_command` / `get_pty`) names it.
struct ReplayChannel {
    store: Arc<ReplayStore<SshResponse>>,
    redactor: Redactor,
    target: Target,
    inner: MockChannel,
    server: Arc<Mutex<MockServer>>,
    shell_taken: AtomicBool,
    shell_refused: AtomicBool,
}

impl ReplayChannel {
    fn load_shell(&self) -> Result<(), SshError> {
        if self.shell_taken.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let key = SshKey::Shell { hostname: self.target.0.clone(), port: self.target.1 };
        let rec = match self.store.take(&key)? {
            SshResponse::Shell(rec) => rec,
            // CATCH-ALL: corrupt capture.
            _ => return Err(mismatch(&key)),
        };
        self.shell_refused.store(rec.shell_refused, Ordering::SeqCst);
        let mut server = lock(&self.server);
        server.pty_refused = rec.pty_refused;
        server.shell_banner = rec.banner;
        server.shell = rec.steps.into();
        Ok(())
    }
}

impl SshChannel for ReplayChannel {
    fn recv_ready(&self) -> bool {
        self.inner.recv_ready()
    }
    fn recv(&self, nbytes: usize) -> Result<Vec<u8>, SshError> {
        self.inner.recv(nbytes)
    }
    fn recv_stderr_ready(&self) -> bool {
        self.inner.recv_stderr_ready()
    }
    fn recv_stderr(&self, nbytes: usize) -> Result<Vec<u8>, SshError> {
        self.inner.recv_stderr(nbytes)
    }
    fn exit_status_ready(&self) -> bool {
        self.inner.exit_status_ready()
    }
    fn recv_exit_status(&self) -> i64 {
        self.inner.recv_exit_status()
    }
    fn settimeout(&self, timeout: Option<Duration>) {
        self.inner.settimeout(timeout);
    }
    fn send(&self, data: &[u8]) -> Result<usize, SshError> {
        self.inner.send(data)
    }
    fn closed(&self) -> bool {
        self.inner.closed()
    }
    fn eof_received(&self) -> bool {
        self.inner.eof_received()
    }
    fn get_pty(&self) -> Result<(), SshError> {
        self.load_shell()?;
        self.inner.get_pty()
    }
    fn invoke_shell(&self) -> Result<(), SshError> {
        self.load_shell()?;
        if self.shell_refused.load(Ordering::SeqCst) {
            self.inner.close();
            return Err(SshError::SshException("Channel closed.".to_owned()));
        }
        self.inner.invoke_shell()
    }
    fn exec_command(&self, command: &str) -> Result<(), SshError> {
        let key = SshKey::Exec { hostname: self.target.0.clone(), port: self.target.1, command: self.redactor.mask(command) };
        let rec = match self.store.take(&key)? {
            SshResponse::Exec(rec) => rec,
            // CATCH-ALL: corrupt capture.
            _ => return Err(mismatch(&key)),
        };
        if rec.refused {
            self.inner.close();
            return Err(SshError::SshException("Channel closed.".to_owned()));
        }
        lock(&self.server).on_exec(command, rec.events);
        self.inner.exec_command(command)
    }
    fn shutdown(&self, how: u8) {
        self.inner.shutdown(how);
    }
    fn close(&self) {
        self.inner.close();
    }
}

struct ReplaySftp {
    transport: Arc<ReplayTransport>,
}

impl SftpClient for ReplaySftp {
    fn get(&self, remotepath: &str, localpath: &Path) -> Result<(), SshError> {
        let shown = localpath.display().to_string();
        std::fs::File::create(localpath).map_err(|e| PyOsError::from_io_open(&e, &shown))?;
        let t = &self.transport;
        let key = SshKey::SftpGet { hostname: t.target.0.clone(), port: t.target.1, remotepath: remotepath.to_owned() };
        match t.take(&key)? {
            SshResponse::Sftp(Ok(Some(bytes))) => {
                std::fs::write(localpath, &bytes.0).map_err(|e| PyOsError::from_io_open(&e, &shown))?;
                Ok(())
            }
            SshResponse::Sftp(Err(e)) => Err(e),
            // CATCH-ALL: corrupt capture (no content for a get).
            _ => Err(mismatch(&key)),
        }
    }

    fn put(&self, localpath: &Path, remotepath: &str) -> Result<(), SshError> {
        let shown = localpath.display().to_string();
        std::fs::metadata(localpath).map_err(|e| PyOsError::from_io(&e, Some(&shown)))?;
        let t = &self.transport;
        let key = SshKey::SftpPut { hostname: t.target.0.clone(), port: t.target.1, remotepath: remotepath.to_owned() };
        match t.take(&key)? {
            SshResponse::Sftp(Ok(_)) => Ok(()),
            SshResponse::Sftp(Err(e)) => Err(e),
            // CATCH-ALL: corrupt capture.
            _ => Err(mismatch(&key)),
        }
    }

    fn close(&self) {}
}

// ---------------------------------------------------------------------------------
// Record.
// ---------------------------------------------------------------------------------

type SshRecorder = Arc<Recorder<SshKey, SshResponse>>;

/// Wraps any [`SshApi`] and records what it observed.
pub struct RecordingSshApi {
    inner: Arc<dyn SshApi>,
    recorder: SshRecorder,
    redactor: Redactor,
}

impl RecordingSshApi {
    #[must_use]
    pub fn new(inner: Arc<dyn SshApi>, source: CaptureSource, redactor: Redactor) -> Self {
        Self { inner, recorder: Arc::new(Recorder::new(BOUNDARY, source)), redactor }
    }

    /// Everything recorded so far (channels still alive are not included).
    #[must_use]
    pub fn capture(&self) -> SshCapture {
        self.recorder.to_capture()
    }
}

impl SshApi for RecordingSshApi {
    fn ssh_client(&self) -> Arc<dyn SshClient> {
        Arc::new(RecordingSshClient {
            inner: self.inner.ssh_client(),
            recorder: Arc::clone(&self.recorder),
            redactor: self.redactor.clone(),
            target: Mutex::new(None),
        })
    }
}

struct RecordingSshClient {
    inner: Arc<dyn SshClient>,
    recorder: SshRecorder,
    redactor: Redactor,
    target: Mutex<Option<Target>>,
}

impl SshClient for RecordingSshClient {
    fn load_system_host_keys(&self) -> Result<(), SshError> {
        self.inner.load_system_host_keys()
    }

    fn load_host_keys(&self, filename: &Path) -> Result<(), SshError> {
        self.inner.load_host_keys(filename)
    }

    fn set_missing_host_key_policy(&self, policy: Arc<dyn MissingHostKeyPolicy>) {
        self.inner.set_missing_host_key_policy(policy);
    }

    fn connect(&self, params: &ConnectParams) -> Result<(), SshError> {
        let r = self.inner.connect(params);
        if matches!(r, Err(SshError::Harness(_))) {
            return r;
        }
        *lock(&self.target) = Some((params.hostname.clone(), params.port));
        let server_key = self.inner.get_transport().and_then(|t| t.get_remote_server_key());
        let rec = match (&r, &server_key) {
            (Ok(()), _) => ConnectRecord { pre_error: None, server_key, auth_error: None },
            (Err(e), None) => ConnectRecord { pre_error: Some(e.clone()), server_key: None, auth_error: None },
            // Host-key failures and the missing-password error are recomputed on replay.
            (Err(e), Some(_)) if e.is_host_key_error() || params.password.is_none() => {
                ConnectRecord { pre_error: None, server_key, auth_error: None }
            }
            (Err(e), Some(_)) => ConnectRecord { pre_error: None, server_key, auth_error: Some(e.clone()) },
        };
        self.recorder.record(connect_key(params), SshResponse::Connect(rec));
        r
    }

    fn get_transport(&self) -> Option<Arc<dyn SshTransport>> {
        let inner = self.inner.get_transport()?;
        let target = lock(&self.target).clone().unwrap_or_default();
        Some(Arc::new(RecordingTransport {
            inner,
            recorder: Arc::clone(&self.recorder),
            redactor: self.redactor.clone(),
            target,
        }))
    }

    fn exec_command(&self, command: &str, timeout: Option<f64>) -> Result<ExecStreams, SshError> {
        exec_on_transport(self.get_transport(), command, timeout)
    }

    fn open_sftp(&self) -> Result<Box<dyn SftpClient>, SshError> {
        let target = lock(&self.target).clone().unwrap_or_default();
        let active = self.inner.get_transport().is_some_and(|t| t.is_active());
        let r = self.inner.open_sftp();
        if active && !matches!(r, Err(SshError::Harness(_))) {
            let key = SshKey::OpenSftp { hostname: target.0.clone(), port: target.1 };
            let rec = match &r {
                Ok(_) => Ok(()),
                Err(e) => Err(e.clone()),
            };
            self.recorder.record(key, SshResponse::Open(rec));
        }
        let inner = r?;
        Ok(Box::new(RecordingSftp { inner, recorder: Arc::clone(&self.recorder), target }))
    }

    fn close(&self) {
        self.inner.close();
    }
}

struct RecordingTransport {
    inner: Arc<dyn SshTransport>,
    recorder: SshRecorder,
    redactor: Redactor,
    target: Target,
}

impl SshTransport for RecordingTransport {
    fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    fn open_session(&self, timeout: Option<f64>) -> Result<Arc<dyn SshChannel>, SshError> {
        let active = self.inner.is_active();
        let r = self.inner.open_session(timeout);
        let key = SshKey::OpenSession { hostname: self.target.0.clone(), port: self.target.1, timeout };
        match r {
            Ok(inner) => {
                self.recorder.record(key, SshResponse::Open(Ok(())));
                Ok(Arc::new(RecordingChannel {
                    inner,
                    recorder: Arc::clone(&self.recorder),
                    redactor: self.redactor.clone(),
                    target: self.target.clone(),
                    log: Mutex::new(RecLog::default()),
                }))
            }
            Err(SshError::Harness(m)) => Err(SshError::Harness(m)),
            Err(e) => {
                // An inactive transport is local logic on replay, not a recorded open.
                if active {
                    self.recorder.record(key, SshResponse::Open(Err(e.clone())));
                }
                Err(e)
            }
        }
    }

    fn channels(&self) -> Vec<Arc<dyn SshChannel>> {
        self.inner.channels()
    }

    fn get_remote_server_key(&self) -> Option<PKey> {
        self.inner.get_remote_server_key()
    }
}

#[derive(Debug, Default)]
enum ChanKind {
    #[default]
    None,
    Exec(String),
    Shell,
}

#[derive(Debug, Default)]
struct RecLog {
    kind: ChanKind,
    refused: bool,
    pty_refused: bool,
    shell_refused: bool,
    shell: bool,
    /// Exec events, or the shell banner (before the first send).
    events: Vec<ChannelEvent>,
    steps: Vec<ShellStep>,
    sent: Option<String>,
    reply: Vec<ChannelEvent>,
    status_recorded: bool,
    end_recorded: bool,
}

impl RecLog {
    fn push(&mut self, ev: ChannelEvent) {
        if self.shell && self.sent.is_some() {
            self.reply.push(ev);
        } else {
            self.events.push(ev);
        }
    }

    fn finish_step(&mut self, redactor: &Redactor) {
        let Some(sent) = self.sent.take() else { return };
        let (expect, markers) = redactor.expect_pattern(&sent);
        let reply = std::mem::take(&mut self.reply)
            .into_iter()
            .map(|ev| match ev {
                ChannelEvent::Stdout(b) => match std::str::from_utf8(&b.0) {
                    Ok(t) => ChannelEvent::Stdout(redactor.reply_text(t, &markers).as_str().into()),
                    Err(_) => ChannelEvent::Stdout(b),
                },
                // CATCH-ALL: only stdout text is templated.
                other => other,
            })
            .collect();
        self.steps.push(ShellStep { expect, reply });
    }
}

/// Records one channel's observations; the interaction is written when it drops.
struct RecordingChannel {
    inner: Arc<dyn SshChannel>,
    recorder: SshRecorder,
    redactor: Redactor,
    target: Target,
    log: Mutex<RecLog>,
}

impl RecordingChannel {
    fn note_end(&self, log: &mut RecLog) {
        if log.end_recorded {
            return;
        }
        log.end_recorded = true;
        log.push(if self.inner.closed() { ChannelEvent::Close } else { ChannelEvent::Eof });
    }

    fn note_status(log: &mut RecLog, status: i64) {
        if log.status_recorded {
            return;
        }
        log.status_recorded = true;
        if status == -1 {
            if !log.end_recorded {
                log.end_recorded = true;
                log.push(ChannelEvent::Close);
            }
        } else {
            log.push(ChannelEvent::ExitStatus(status));
        }
    }

    fn recv_any(&self, nbytes: usize, stderr: bool) -> Result<Vec<u8>, SshError> {
        let r = if stderr { self.inner.recv_stderr(nbytes) } else { self.inner.recv(nbytes) };
        let mut log = lock(&self.log);
        match &r {
            Ok(data) if data.is_empty() => self.note_end(&mut log),
            Ok(data) => {
                let masked = match std::str::from_utf8(data) {
                    Ok(t) => self.redactor.mask(t).into_bytes(),
                    Err(_) => data.clone(),
                };
                log.push(if stderr {
                    ChannelEvent::Stderr(CapturedBytes(masked))
                } else {
                    ChannelEvent::Stdout(CapturedBytes(masked))
                });
            }
            Err(e) if e.is_socket_timeout() => log.push(ChannelEvent::Idle),
            // CATCH-ALL: other read errors leave no event.
            Err(_) => {}
        }
        r
    }
}

impl SshChannel for RecordingChannel {
    fn recv_ready(&self) -> bool {
        let r = self.inner.recv_ready();
        if !r {
            lock(&self.log).push(ChannelEvent::Idle);
        }
        r
    }
    fn recv(&self, nbytes: usize) -> Result<Vec<u8>, SshError> {
        self.recv_any(nbytes, false)
    }
    fn recv_stderr_ready(&self) -> bool {
        let r = self.inner.recv_stderr_ready();
        if !r {
            lock(&self.log).push(ChannelEvent::Idle);
        }
        r
    }
    fn recv_stderr(&self, nbytes: usize) -> Result<Vec<u8>, SshError> {
        self.recv_any(nbytes, true)
    }
    fn exit_status_ready(&self) -> bool {
        let r = self.inner.exit_status_ready();
        let mut log = lock(&self.log);
        if r {
            // Ready: recv_exit_status returns at once.
            let status = self.inner.recv_exit_status();
            Self::note_status(&mut log, status);
            if self.inner.closed() {
                self.note_end(&mut log);
            }
        } else {
            log.push(ChannelEvent::Idle);
        }
        r
    }
    fn recv_exit_status(&self) -> i64 {
        let status = self.inner.recv_exit_status();
        Self::note_status(&mut lock(&self.log), status);
        status
    }
    fn settimeout(&self, timeout: Option<Duration>) {
        self.inner.settimeout(timeout);
    }
    fn send(&self, data: &[u8]) -> Result<usize, SshError> {
        let r = self.inner.send(data);
        let mut log = lock(&self.log);
        if log.shell && r.is_ok() {
            log.finish_step(&self.redactor);
            log.sent = Some(String::from_utf8_lossy(data).into_owned());
        }
        r
    }
    fn closed(&self) -> bool {
        self.inner.closed()
    }
    fn eof_received(&self) -> bool {
        self.inner.eof_received()
    }
    fn get_pty(&self) -> Result<(), SshError> {
        let r = self.inner.get_pty();
        let mut log = lock(&self.log);
        log.kind = ChanKind::Shell;
        log.pty_refused = r.is_err();
        r
    }
    fn invoke_shell(&self) -> Result<(), SshError> {
        let r = self.inner.invoke_shell();
        let mut log = lock(&self.log);
        log.kind = ChanKind::Shell;
        log.shell_refused = r.is_err();
        log.shell = r.is_ok();
        r
    }
    fn exec_command(&self, command: &str) -> Result<(), SshError> {
        let r = self.inner.exec_command(command);
        let mut log = lock(&self.log);
        log.kind = ChanKind::Exec(self.redactor.mask(command));
        log.refused = r.is_err();
        r
    }
    fn shutdown(&self, how: u8) {
        self.inner.shutdown(how);
    }
    fn close(&self) {
        self.inner.close();
    }
}

impl Drop for RecordingChannel {
    fn drop(&mut self) {
        let mut log = lock(&self.log);
        log.finish_step(&self.redactor);
        let (hostname, port) = self.target.clone();
        match std::mem::take(&mut log.kind) {
            ChanKind::None => {}
            ChanKind::Exec(command) => {
                let events = std::mem::take(&mut log.events);
                self.recorder.record(
                    SshKey::Exec { hostname, port, command },
                    SshResponse::Exec(ExecRecord { refused: log.refused, events }),
                );
            }
            ChanKind::Shell => {
                let rec = ShellRecord {
                    pty_refused: log.pty_refused,
                    shell_refused: log.shell_refused,
                    banner: std::mem::take(&mut log.events),
                    steps: std::mem::take(&mut log.steps),
                };
                self.recorder.record(SshKey::Shell { hostname, port }, SshResponse::Shell(rec));
            }
        }
    }
}

struct RecordingSftp {
    inner: Box<dyn SftpClient>,
    recorder: SshRecorder,
    target: Target,
}

impl RecordingSftp {
    fn record(&self, key: SshKey, r: &Result<(), SshError>, content: impl FnOnce() -> Option<CapturedBytes>) {
        match r {
            Ok(()) => self.recorder.record(key, SshResponse::Sftp(Ok(content()))),
            Err(SshError::Harness(_)) => {}
            // Local-file failures (they carry the filename) happen before the remote
            // call and repeat on replay.
            Err(SshError::Os(e)) if e.filename.is_some() => {}
            Err(e) => self.recorder.record(key, SshResponse::Sftp(Err(e.clone()))),
        }
    }
}

impl SftpClient for RecordingSftp {
    fn get(&self, remotepath: &str, localpath: &Path) -> Result<(), SshError> {
        let r = self.inner.get(remotepath, localpath);
        let key = SshKey::SftpGet { hostname: self.target.0.clone(), port: self.target.1, remotepath: remotepath.to_owned() };
        self.record(key, &r, || Some(CapturedBytes(std::fs::read(localpath).unwrap_or_default())));
        r
    }

    fn put(&self, localpath: &Path, remotepath: &str) -> Result<(), SshError> {
        let r = self.inner.put(localpath, remotepath);
        let key = SshKey::SftpPut { hostname: self.target.0.clone(), port: self.target.1, remotepath: remotepath.to_owned() };
        self.record(key, &r, || None);
        r
    }

    fn close(&self) {
        self.inner.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Interaction;
    use crate::ssh::mock::{MockSshApi, SftpScript};

    struct AcceptAll;
    impl MissingHostKeyPolicy for AcceptAll {
        fn missing_host_key(&self, _: &str, _: &PKey) -> Result<(), SshError> {
            Ok(())
        }
    }

    fn key() -> PKey {
        let mut blob = Vec::new();
        blob.extend_from_slice(&11u32.to_be_bytes());
        blob.extend_from_slice(b"ssh-ed25519");
        blob.extend_from_slice(&32u32.to_be_bytes());
        blob.extend_from_slice(&[3u8; 32]);
        PKey::from_blob(&blob).unwrap()
    }

    fn params(password: &str) -> ConnectParams {
        ConnectParams {
            hostname: "bmc".into(),
            port: 22,
            username: "root".into(),
            password: Some(password.into()),
            timeout: Some(30.0),
            allow_agent: false,
            look_for_keys: false,
        }
    }

    /// The scenario both the recording and the replay run.
    fn scenario(api: &dyn SshApi, marker: &str, dir: &Path) -> Vec<String> {
        let mut seen = Vec::new();
        let c = api.ssh_client();
        c.set_missing_host_key_policy(Arc::new(AcceptAll));
        seen.push(format!("{:?}", c.connect(&params("wrong")).map_err(|e| e.to_string())));
        c.connect(&params("s3cret")).unwrap();
        // Polled exec.
        let s = c.exec_command("uptime", Some(5.0)).unwrap();
        let ch = Arc::clone(s.stdout.channel());
        loop {
            let ready = ch.recv_ready();
            seen.push(format!("ready={ready}"));
            if ready {
                seen.push(String::from_utf8_lossy(&ch.recv(4096).unwrap()).into_owned());
            }
            if ch.exit_status_ready() {
                break;
            }
        }
        seen.push(format!("status={}", ch.recv_exit_status()));
        drop((s, ch));
        // Privileged shell with a password and a random marker.
        let sh = c.get_transport().unwrap().open_session(None).unwrap();
        sh.get_pty().unwrap();
        sh.invoke_shell().unwrap();
        sh.settimeout(Some(Duration::from_millis(50)));
        seen.push(String::from_utf8_lossy(&sh.recv(4096).unwrap()).into_owned());
        sh.send(b"sudo -i\n").unwrap();
        seen.push(String::from_utf8_lossy(&sh.recv(4096).unwrap()).into_owned());
        sh.send(b"s3cret\n").unwrap();
        seen.push(String::from_utf8_lossy(&sh.recv(4096).unwrap()).into_owned());
        sh.send(format!("id -u; echo {marker}:$?\n").as_bytes()).unwrap();
        seen.push(String::from_utf8_lossy(&sh.recv(4096).unwrap()).into_owned());
        seen.push(format!("{:?}", sh.recv(4096).map_err(|e| e.is_socket_timeout())));
        drop(sh);
        // SFTP.
        let sftp = c.open_sftp().unwrap();
        sftp.get("/var/log/a", &dir.join("a")).unwrap();
        seen.push(std::fs::read_to_string(dir.join("a")).unwrap());
        seen.push(sftp.get("/missing", &dir.join("m")).unwrap_err().to_string());
        c.close();
        seen
    }

    #[test]
    fn record_then_replay_roundtrip_with_markers_and_secrets() {
        let mut server = MockServer { server_key: Some(key()), password: Some("s3cret".into()), ..MockServer::default() };
        let mut events = vec![ChannelEvent::Idle, ChannelEvent::out("up 3 days\n")];
        events.extend(ChannelEvent::finish(0));
        server.on_exec("uptime", events);
        server.shell_banner = vec![ChannelEvent::out("$ ")];
        server.shell.push_back(ShellStep { expect: r"sudo -i\n".into(), reply: vec![ChannelEvent::out("[sudo] password for root: ")] });
        server.shell.push_back(ShellStep { expect: r"s3cret\n".into(), reply: vec![ChannelEvent::out("\r\n# ")] });
        server.shell.push_back(ShellStep {
            expect: format!(r"id -u; echo ({MARKER_RE}):\$\?\n"),
            reply: vec![ChannelEvent::out("0\r\n${1}:0\r\n# ")],
        });
        server.files.insert("/var/log/a".into(), SftpScript::File("log".into()));
        let dir = std::env::temp_dir().join(format!("cpact_sshreplay_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let redactor = Redactor::new(&["s3cret".to_owned()]);
        let rec = RecordingSshApi::new(
            Arc::new(MockSshApi::new(server)),
            CaptureSource::now("dc054283", "unit test"),
            redactor.clone(),
        );
        let recorded = scenario(&rec, "__CPACT_0123456789ab__deadbeef", &dir);
        let capture = rec.capture();
        let text = serde_json::to_string_pretty(&capture).unwrap();
        assert!(!text.contains("s3cret"), "secret leaked into the capture:\n{text}");
        assert!(!text.contains("deadbeef"), "marker not generalized:\n{text}");

        let back: SshCapture = serde_json::from_str(&text).unwrap();
        let replay = ReplaySshApi::new(back, redactor);
        let replayed = scenario(&replay, "__CPACT_fedcba987654__0badf00d", &dir);
        let expected: Vec<String> = recorded
            .iter()
            .map(|s| s.replace("__CPACT_0123456789ab__deadbeef", "__CPACT_fedcba987654__0badf00d"))
            .collect();
        assert_eq!(replayed, expected);
        assert!(replay.unconsumed().is_empty(), "{:?}", replay.unconsumed());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replay_reruns_host_key_check_and_reports_misses() {
        let mut capture: SshCapture = CaptureFile::new(BOUNDARY, CaptureSource::now("dc054283", "unit test"));
        capture.interactions.push(Interaction {
            key: connect_key(&params("x")),
            response: SshResponse::Connect(ConnectRecord { pre_error: None, server_key: Some(key()), auth_error: None }),
        });
        let replay = ReplaySshApi::new(capture, Redactor::default());
        let c = replay.ssh_client();
        // Default RejectPolicy: the recorded key is unknown here.
        let e = c.connect(&params("x")).unwrap_err();
        assert_eq!(e.to_string(), "Server 'bmc' not found in known_hosts");
        let e = c.connect(&params("x")).unwrap_err();
        assert!(matches!(e, SshError::Harness(_)), "{e:?}");
    }

    fn text(r: Result<Vec<u8>, SshError>) -> String {
        match r {
            Ok(b) => format!("Ok({:?})", String::from_utf8_lossy(&b)),
            Err(e) => format!("Err({e})"),
        }
    }

    /// Second scenario: known_hosts files, stderr/EOF/close channel events, a refused
    /// PTY, SFTP uploads, failed re-connects and a closed transport.
    fn scenario_errors(api: &dyn SshApi, dir: &Path) -> Vec<String> {
        let mut seen = Vec::new();
        let c = api.ssh_client();
        seen.push(format!("system keys: {:?}", c.load_system_host_keys().map_err(|e| e.to_string())));
        seen.push(format!("known_hosts: {:?}", c.load_host_keys(&dir.join("kh")).map_err(|e| e.to_string())));
        seen.push(format!("sftp before connect: {:?}", c.open_sftp().err()));
        c.connect(&params("s3cret")).unwrap();
        let t = c.get_transport().unwrap();
        seen.push(format!("server key known: {}", t.get_remote_server_key() == Some(key())));
        // Exec with stderr, idle polls, exit status and a trailing EOF.
        let s = c.exec_command("make", None).unwrap();
        let ch = Arc::clone(s.stdout.channel());
        for _ in 0..10 {
            let err_ready = ch.recv_stderr_ready();
            seen.push(format!("err_ready={err_ready}"));
            if err_ready {
                seen.push(text(ch.recv_stderr(4096)));
            }
            let ready = ch.recv_ready();
            seen.push(format!("ready={ready}"));
            if ready {
                seen.push(text(ch.recv(4096)));
            }
            if ch.exit_status_ready() {
                break;
            }
        }
        seen.push(format!("status={}", ch.recv_exit_status()));
        seen.push(format!("tail={} eof={} closed={}", text(ch.recv(4096)), ch.eof_received(), ch.closed()));
        ch.shutdown(1);
        ch.close();
        drop((s, ch));
        // A channel closed without an exit status (recv_exit_status() == -1).
        let s = c.exec_command("killed", None).unwrap();
        let ch = Arc::clone(s.stdout.channel());
        seen.push(format!("status={} closed={}", ch.recv_exit_status(), ch.closed()));
        drop((s, ch));
        // A session nobody uses, then a refused PTY.
        let idle = t.open_session(Some(5.0)).unwrap();
        seen.push(format!("open channels={}", t.channels().len()));
        idle.close();
        seen.push(format!("open channels={}", t.channels().len()));
        drop(idle);
        let sh = t.open_session(None).unwrap();
        seen.push(format!("pty: {:?}", sh.get_pty().err()));
        seen.push(format!("closed={}", sh.closed()));
        drop(sh);
        // SFTP uploads: accepted, missing local file (never sent), refused remotely.
        let sftp = c.open_sftp().unwrap();
        seen.push(format!("put: {:?}", sftp.put(&dir.join("up.txt"), "/up")));
        seen.push(format!("put missing: {:?}", sftp.put(&dir.join("absent.txt"), "/up2").map_err(|e| e.to_string())));
        seen.push(format!("put denied: {:?}", sftp.put(&dir.join("up.txt"), "/denied")));
        sftp.close();
        // Re-connects: wrong password (key known), no password at all.
        seen.push(format!("reconnect: {:?}", c.connect(&params("wrong"))));
        let mut nopw = params("x");
        nopw.password = None;
        seen.push(format!("no password: {:?}", c.connect(&nopw)));
        // Closed transport.
        let t = c.get_transport().unwrap();
        c.close();
        seen.push(format!("active={} open: {:?}", t.is_active(), t.open_session(None).err()));
        seen.push(format!("sftp after close: {:?}", c.open_sftp().err()));
        seen
    }

    fn key_blob() -> Vec<u8> {
        let mut blob = Vec::new();
        blob.extend_from_slice(&11u32.to_be_bytes());
        blob.extend_from_slice(b"ssh-ed25519");
        blob.extend_from_slice(&32u32.to_be_bytes());
        blob.extend_from_slice(&[3u8; 32]);
        blob
    }

    #[test]
    fn record_then_replay_errors_stderr_eof_and_uploads() {
        let mut server = MockServer { server_key: Some(key()), password: Some("s3cret".into()), pty_refused: true, ..MockServer::default() };
        server.on_exec(
            "make",
            vec![
                ChannelEvent::Stderr("warn\n".into()),
                ChannelEvent::Idle,
                ChannelEvent::out("built\n"),
                ChannelEvent::ExitStatus(2),
                ChannelEvent::Eof,
                ChannelEvent::Close,
            ],
        );
        server.on_exec("killed", vec![ChannelEvent::Close]);
        let denied = SshError::Os(PyOsError::errno(13, "Permission denied", None));
        server.files.insert("/denied".into(), SftpScript::Error(denied.clone()));
        let dir = std::env::temp_dir().join(format!("cpact_sshreplay2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kh"), format!("bmc ssh-ed25519 {}\n", crate::b64::encode(&key_blob()))).unwrap();
        std::fs::write(dir.join("up.txt"), "payload").unwrap();
        let redactor = Redactor::new(&["s3cret".to_owned()]);
        let mock = MockSshApi::new(server);
        let rec = RecordingSshApi::new(Arc::new(mock.clone()), CaptureSource::now("dc054283", "unit test"), redactor.clone());
        let recorded = scenario_errors(&rec, &dir);
        assert!(matches!(mock.with_server(|s| s.files.get("/up").cloned()), Some(SftpScript::File(b)) if b.0 == b"payload"));
        let capture = rec.capture();
        let text = serde_json::to_string_pretty(&capture).unwrap();
        assert!(!text.contains("s3cret"), "secret leaked into the capture:\n{text}");

        let replay = ReplaySshApi::new(serde_json::from_str(&text).unwrap(), redactor);
        let replayed = scenario_errors(&replay, &dir);
        assert_eq!(replayed, recorded);
        assert!(replay.unconsumed().is_empty(), "{:?}", replay.unconsumed());

        let expected = [
            "known_hosts: Ok(())".to_owned(),
            format!("sftp before connect: {:?}", Some(sftp_without_transport())),
            "server key known: true".to_owned(),
            "err_ready=true".to_owned(),
            "Ok(\"warn\\n\")".to_owned(),
            "ready=false".to_owned(),
            "err_ready=false".to_owned(),
            "ready=true".to_owned(),
            "Ok(\"built\\n\")".to_owned(),
            "status=2".to_owned(),
            "tail=Ok(\"\") eof=true closed=false".to_owned(),
            "status=-1 closed=true".to_owned(),
            "open channels=1".to_owned(),
            "open channels=0".to_owned(),
            format!("pty: {:?}", Some(SshError::SshException("Channel closed.".to_owned()))),
            "closed=true".to_owned(),
            "put: Ok(())".to_owned(),
        ];
        assert_eq!(recorded.get(1..=expected.len()).unwrap(), expected.as_slice());
        let tail = recorded.get(expected.len().saturating_add(1)..).unwrap();
        assert!(tail[0].starts_with("put missing: Err(\"") && tail[0].contains("absent.txt"), "{}", tail[0]);
        assert_eq!(tail[1], format!("put denied: {:?}", Err::<(), _>(denied)));
        assert_eq!(tail[2], format!("reconnect: {:?}", Err::<(), _>(SshError::AuthenticationException("Authentication failed.".to_owned()))));
        assert_eq!(tail[3], format!("no password: {:?}", Err::<(), _>(SshError::SshException("No authentication methods available".to_owned()))));
        assert_eq!(tail[4], format!("active=false open: {:?}", Some(SshError::SshException("SSH session not active".to_owned()))));
        assert_eq!(tail[5], format!("sftp after close: {:?}", Some(sftp_without_transport())));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Harness misses of the wrapped API are passed through and never recorded.
    #[test]
    fn recording_does_not_record_harness_misses() {
        let rec = RecordingSshApi::new(
            Arc::new(MockSshApi::new(MockServer::default())),
            CaptureSource::now("dc054283", "unit test"),
            Redactor::default(),
        );
        let c = rec.ssh_client();
        assert!(matches!(c.connect(&params("x")), Err(SshError::Harness(_))));
        assert!(rec.capture().interactions.is_empty());
    }

    /// A capture whose response kind does not fit the request is a harness error; refused
    /// requests and recorded SFTP errors replay as Python saw them.
    #[test]
    fn replay_mismatches_and_refusals() {
        let host = || "bmc".to_owned();
        let mut capture: SshCapture = CaptureFile::new(BOUNDARY, CaptureSource::now("dc054283", "unit test"));
        let mut push = |key: SshKey, response: SshResponse| capture.interactions.push(Interaction { key, response });
        let connect_ok = || SshResponse::Connect(ConnectRecord { pre_error: None, server_key: None, auth_error: None });
        push(connect_key(&params("x")), SshResponse::Open(Ok(())));
        push(connect_key(&params("x")), connect_ok());
        push(SshKey::OpenSftp { hostname: host(), port: 22 }, SshResponse::Exec(ExecRecord { refused: false, events: vec![] }));
        push(SshKey::OpenSftp { hostname: host(), port: 22 }, SshResponse::Open(Ok(())));
        push(SshKey::OpenSession { hostname: host(), port: 22, timeout: None }, connect_ok());
        for _ in 0..4 {
            push(SshKey::OpenSession { hostname: host(), port: 22, timeout: None }, SshResponse::Open(Ok(())));
        }
        push(SshKey::Shell { hostname: host(), port: 22 }, SshResponse::Open(Ok(())));
        push(
            SshKey::Shell { hostname: host(), port: 22 },
            SshResponse::Shell(ShellRecord { pty_refused: false, shell_refused: true, banner: vec![], steps: vec![] }),
        );
        push(SshKey::Exec { hostname: host(), port: 22, command: "ls".into() }, SshResponse::Exec(ExecRecord { refused: true, events: vec![] }));
        push(SshKey::Exec { hostname: host(), port: 22, command: "ls".into() }, connect_ok());
        push(SshKey::SftpGet { hostname: host(), port: 22, remotepath: "/a".into() }, SshResponse::Sftp(Ok(None)));
        push(SshKey::SftpPut { hostname: host(), port: 22, remotepath: "/a".into() }, connect_ok());
        push(
            SshKey::SftpPut { hostname: host(), port: 22, remotepath: "/a".into() },
            SshResponse::Sftp(Err(SshError::Os(PyOsError::errno(28, "No space left on device", None)))),
        );
        let replay = ReplaySshApi::new(capture, Redactor::default());
        let other_kind = |e: Option<SshError>| match e {
            Some(SshError::Harness(m)) => m.boundary == BOUNDARY && m.key.ends_with("(recorded response has another kind)"),
            _ => false,
        };
        let c = replay.ssh_client();
        assert!(other_kind(c.connect(&params("x")).err()));
        c.connect(&params("x")).unwrap();
        assert!(other_kind(c.open_sftp().err()));
        let sftp = c.open_sftp().unwrap();
        let t = c.get_transport().unwrap();
        assert!(other_kind(t.open_session(None).err()));
        // Shell: wrong kind, then a refused shell (the channel closes).
        let ch = t.open_session(None).unwrap();
        assert!(other_kind(ch.get_pty().err()));
        let ch = t.open_session(None).unwrap();
        assert_eq!(ch.invoke_shell().err(), Some(SshError::SshException("Channel closed.".to_owned())));
        assert!(ch.closed());
        // Exec: refused (closes), then wrong kind.
        let ch = t.open_session(None).unwrap();
        assert_eq!(ch.exec_command("ls").err(), Some(SshError::SshException("Channel closed.".to_owned())));
        assert!(ch.closed());
        let ch = t.open_session(None).unwrap();
        assert!(other_kind(ch.exec_command("ls").err()));
        // SFTP: a get without content, a put with another kind, a recorded put error.
        let dir = std::env::temp_dir().join(format!("cpact_sshreplay3_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join("a");
        assert!(other_kind(sftp.get("/a", &local).err()));
        assert!(other_kind(sftp.put(&local, "/a").err()));
        assert_eq!(sftp.put(&local, "/a").err().map(|e| e.to_string()), Some("[Errno 28] No space left on device".to_owned()));
        assert!(replay.unconsumed().is_empty(), "{:?}", replay.unconsumed());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expect_pattern_generalizes() {
        let r = Redactor::new(&["pw".to_owned()]);
        let (p, m) = r.expect_pattern("echo __CPACT_0123456789ab__resync_deadbeef_$((40+2)); pw\n");
        assert_eq!(m, vec!["__CPACT_0123456789ab__resync_deadbeef".to_owned()]);
        let re = regex::Regex::new(&p).unwrap();
        assert!(re.is_match("echo __CPACT_ffffffffffff__resync_00000000_$((40+2)); other\n"));
        assert_eq!(r.reply_text("$ x __CPACT_0123456789ab__resync_deadbeef_42 pw", &m), "$$ x ${1}_42 ***");
    }
}
