// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Real paramiko boundary: `russh` (+ `russh-sftp`) behind the synchronous traits.
//!
//! Every [`RealSshClient`] owns a private current-thread tokio runtime ([`RtThread`]);
//! trait methods block on it, and the russh session loop plus one pump task per channel
//! run on its driver thread. A channel's pump copies russh messages into a
//! `Mutex` + `Condvar` state that reproduces paramiko's `Channel` buffers, so
//! `recv_ready`/`recv`/`exit_status_ready`/`settimeout` keep paramiko's semantics
//! (`recv` returns `b""` once EOF arrived and the buffer is drained; a channel timeout
//! raises `socket.timeout()`; `recv_exit_status` returns -1 when the channel closed
//! without an exit status).
//!
//! `SSHClient.connect` follows paramiko 4.0's order exactly: `getaddrinfo`, one
//! socket per address (refused/unreachable collected into `NoValidConnectionsError`),
//! negotiation (host-key algorithm of a known key moved to the front), *then* the
//! known_hosts / policy check (russh's `check_server_key` only records the key, so
//! no credential is sent to an unverified server), then password authentication.
//!
//! Exception texts were checked against the oracle where a local reproduction exists
//! (refused port, unresolvable host, silent server with `timeout=`, server closing
//! during the banner, operations before `connect`); the remaining texts follow
//! paramiko's source and are UNVERIFIED until lab captures exist.

use std::collections::VecDeque;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use russh::client::{self, AuthResult, DisconnectReason, Handle, Msg};
use russh::keys::PublicKeyOrCertificate;
use russh::keys::ssh_key::Algorithm;
use russh::{AlgorithmKind, ChannelMsg, ChannelOpenFailure, ChannelReadHalf, ChannelWriteHalf, Disconnect};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::host_keys::HostKeyStore;
use super::mock::sftp_without_transport;
use super::{
    CHANNEL_OPEN_SLICE, CHANNEL_OPEN_TIMEOUT, ConnectParams, ExecStreams, MissingHostKeyPolicy, PKey, SftpClient,
    SshApi, SshChannel, SshClient, SshError, SshTransport, channel_open_expired, exec_on_transport,
};
use crate::libevents::{self, LibraryEvent, LibrarySink, LogLevel, PARAMIKO_TRANSPORT_LOGGER};
use crate::pyerr::{OsErrorClass, PyOsError};
use crate::rt::RtThread;

/// `Transport.channel_timeout` (paramiko/transport.py:570).
const CHANNEL_TIMEOUT_SECS: f64 = 3600.0;
/// `Transport.auth_timeout` (paramiko/transport.py:568).
const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
/// `Channel.get_pty()` defaults.
const PTY_TERM: &str = "vt100";
const PTY_WIDTH: u32 = 80;
const PTY_HEIGHT: u32 = 24;
/// russh-sftp's per-request timeout; paramiko's SFTP client has none (one year here).
const SFTP_REQUEST_TIMEOUT_SECS: u64 = 365 * 24 * 3600;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Seconds → `Duration` (`None` for negative/NaN/overflow: no limit).
pub(crate) fn secs(s: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(s).ok()
}

/// `Instant::now() + d` (`None` = beyond the clock's range: wait forever).
fn deadline_after(d: Duration) -> Option<Instant> {
    Instant::now().checked_add(d)
}

// ---------------------------------------------------------------------------------
// Sockets: getaddrinfo + connect, with Python's exception classes and text.
// ---------------------------------------------------------------------------------

/// `socket.getaddrinfo(host, port, AF_UNSPEC, SOCK_STREAM)` (stream addresses, OS order).
///
/// # Errors
/// `socket.gaierror` (`[Errno 11001] getaddrinfo failed` on Windows, verified against
/// the oracle; POSIX `[Errno -2] Name or service not known` and friends, UNVERIFIED).
pub(crate) fn getaddrinfo(host: &str, port: u16) -> Result<Vec<SocketAddr>, PyOsError> {
    (host, port).to_socket_addrs().map(Iterator::collect).map_err(|e| gaierror(&e))
}

pub(crate) fn gaierror(e: &std::io::Error) -> PyOsError {
    let (code, text) = if cfg!(windows) {
        // CPython on Windows prints every getaddrinfo failure as "getaddrinfo failed".
        (e.raw_os_error().map_or(11001, i64::from), "getaddrinfo failed".to_owned())
    } else {
        let full = e.to_string();
        let detail = full.strip_prefix("failed to lookup address information: ").unwrap_or(&full).to_owned();
        let code = match detail.as_str() {
            "Temporary failure in name resolution" => -3,
            "Non-recoverable failure in name resolution" => -4,
            "No address associated with hostname" => -5,
            "Servname not supported for ai_socktype" => -8,
            // CATCH-ALL: EAI_NONAME, the usual case ("Name or service not known").
            _ => -2,
        };
        (code, detail)
    };
    PyOsError {
        class: OsErrorClass::Gaierror,
        errno: Some(code),
        winerror: None,
        strerror: Some(text),
        filename: None,
        errno_none_with_message: false,
    }
}

/// `sock.connect(addr)` after `sock.settimeout(timeout)`.
pub(crate) fn tcp_connect(addr: &SocketAddr, timeout: Option<Duration>) -> Result<TcpStream, PyOsError> {
    let r = match timeout {
        Some(t) if !t.is_zero() => TcpStream::connect_timeout(addr, t),
        // CPython: a zero timeout makes connect non-blocking (EWOULDBLOCK → timeout);
        // treated as an immediate "timed out".
        Some(_) => return Err(PyOsError::message(OsErrorClass::TimeoutError, "timed out")),
        None => TcpStream::connect(addr),
    };
    r.map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut && e.raw_os_error().is_none() {
            // `socket.timeout("timed out")` (TimeoutError since 3.10).
            PyOsError::message(OsErrorClass::TimeoutError, "timed out")
        } else {
            PyOsError::from_io(&e, None)
        }
    })
}

/// `e.errno in (errno.ECONNREFUSED, errno.EHOSTUNREACH)` (paramiko/client.py).
pub(crate) fn is_refused_or_unreachable(e: &PyOsError) -> bool {
    let codes: [i64; 2] = if cfg!(windows) { [10061, 10065] } else { [111, 113] };
    e.errno.is_some_and(|n| codes.contains(&n))
}

// ---------------------------------------------------------------------------------
// Transport (russh session).
// ---------------------------------------------------------------------------------

/// One `CHANNEL_OPEN_FAILURE` as the russh handler saw it: (russh channel number, the
/// server's description). Queued for the opener, which logs paramiko's line itself so it
/// precedes the caller's own handling (the handler callback races the opener's wake-up).
#[derive(Default)]
pub(crate) struct OpenFailures {
    queue: Mutex<VecDeque<(u32, String)>>,
    notify: tokio::sync::Notify,
}

/// russh client handler: records the host key (checked after negotiation, as
/// paramiko does) and the transport's liveness.
pub(crate) struct ClientHandler {
    server_key: Arc<Mutex<Option<PKey>>>,
    alive: Arc<AtomicBool>,
    established: Arc<AtomicBool>,
    sink: Option<Arc<dyn LibrarySink>>,
    open_failures: Arc<OpenFailures>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn channel_open_failure(
        &mut self,
        channel: russh::ChannelId,
        _reason: ChannelOpenFailure,
        description: &str,
        _language: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        lock(&self.open_failures.queue).push_back((channel.number(), description.to_owned()));
        self.open_failures.notify.notify_one();
        Ok(())
    }

    async fn check_server_key(&mut self, server_public_key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let blob = server_public_key.public_key().to_bytes()?;
        *lock(&self.server_key) = PKey::from_blob(&blob);
        Ok(true)
    }

    async fn disconnected(&mut self, reason: DisconnectReason<Self::Error>) -> Result<(), Self::Error> {
        self.alive.store(false, Ordering::SeqCst);
        match reason {
            DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            DisconnectReason::Error(e) => {
                if self.established.load(Ordering::SeqCst)
                    && let russh::Error::IO(io) = &e
                    && io.raw_os_error().is_some()
                {
                    // paramiko/transport.py:2295: `Socket exception: <strerror> (<errno>)`.
                    let os = PyOsError::from_io(io, None);
                    let errno = os.errno.unwrap_or_default();
                    libevents::emit(
                        self.sink.as_ref(),
                        LibraryEvent::log(
                            PARAMIKO_TRANSPORT_LOGGER,
                            LogLevel::Error,
                            format!("Socket exception: {} ({errno})", os.strerror.as_deref().unwrap_or("")),
                        ),
                    );
                }
                Err(e)
            }
        }
    }
}

/// Why negotiation failed (mapped to paramiko's exceptions by the caller).
pub(crate) enum NegotiateError {
    /// `start_client(timeout)` returned before the key exchange finished.
    Timeout,
    /// paramiko raised this `SSHException` inside the transport thread.
    Ssh(String),
    /// `_check_banner`'s `SSHException("Error reading SSH protocol banner" + str(e))`,
    /// raised while handling `context` (the `EOFError` or socket error).
    Banner { message: String, context: Box<SshError> },
}

/// The exception paramiko's `_check_banner` was handling when the banner read failed.
fn banner_context(io: Option<&std::io::Error>) -> SshError {
    if let Some(e) = io
        && e.raw_os_error().is_some()
    {
        return SshError::Os(PyOsError::from_io(e, None));
    }
    if cfg!(windows) {
        // What the oracle sees on Windows when the server closes during the banner:
        // `ConnectionAbortedError: [WinError 10053] An established connection was aborted
        // by the software in your host machine` (an EOF is also possible, timing-dependent).
        SshError::Os(PyOsError::from_io(&std::io::Error::from_raw_os_error(10053), None))
    } else {
        // POSIX: EOFError() has an empty str. UNVERIFIED.
        SshError::Eof(String::new())
    }
}

fn banner_cause(io: Option<&std::io::Error>) -> String {
    banner_context(io).to_string()
}

/// paramiko's text for a russh negotiation error.
fn negotiation_message(e: &russh::Error) -> String {
    match e {
        russh::Error::IO(io) => format!("Error reading SSH protocol banner{}", banner_cause(Some(io))),
        russh::Error::HUP | russh::Error::Disconnect | russh::Error::Version => {
            format!("Error reading SSH protocol banner{}", banner_cause(None))
        }
        // paramiko/transport.py:2580-2702.
        russh::Error::NoCommonAlgo { kind, .. } => match kind {
            AlgorithmKind::Kex => "Incompatible ssh peer (no acceptable kex algorithm)".to_owned(),
            AlgorithmKind::Key => "Incompatible ssh peer (no acceptable host key)".to_owned(),
            AlgorithmKind::Cipher => "Incompatible ssh server (no acceptable ciphers)".to_owned(),
            AlgorithmKind::Mac => "Incompatible ssh server (no acceptable macs)".to_owned(),
            AlgorithmKind::Compression => "Incompatible ssh server (no acceptable compression)".to_owned(),
        },
        // CATCH-ALL: other protocol failures have no paramiko equivalent text (UNVERIFIED).
        other => other.to_string(),
    }
}

/// An open, negotiated (not necessarily authenticated) russh session.
pub struct RealTransport {
    rt: Arc<RtThread>,
    handle: tokio::sync::RwLock<Handle<ClientHandler>>,
    closed: AtomicBool,
    alive: Arc<AtomicBool>,
    channels: Mutex<Vec<Weak<RealChannel>>>,
    server_key: PKey,
    sink: Option<Arc<dyn LibrarySink>>,
    open_failures: Arc<OpenFailures>,
}

/// Negotiate SSH over a connected socket.
pub(crate) fn negotiate(
    rt: &Arc<RtThread>,
    sock: TcpStream,
    config: client::Config,
    timeout: Option<Duration>,
    sink: Option<Arc<dyn LibrarySink>>,
) -> Result<(Arc<RealTransport>, PKey), NegotiateError> {
    let server_key = Arc::new(Mutex::new(None));
    let alive = Arc::new(AtomicBool::new(true));
    let established = Arc::new(AtomicBool::new(false));
    let open_failures = Arc::new(OpenFailures::default());
    let handler = ClientHandler {
        server_key: Arc::clone(&server_key),
        alive: Arc::clone(&alive),
        established: Arc::clone(&established),
        sink: sink.clone(),
        open_failures: Arc::clone(&open_failures),
    };
    sock.set_nonblocking(true).map_err(|e| NegotiateError::Ssh(negotiation_message(&russh::Error::IO(e))))?;
    let fut = async move {
        let stream = tokio::net::TcpStream::from_std(sock)?;
        client::connect_stream(Arc::new(config), stream, handler).await
    };
    let result = match timeout {
        Some(t) => rt.block_on_timeout(t, fut).map_err(|_elapsed| NegotiateError::Timeout)?,
        None => rt.block_on(fut),
    };
    let handle = result.map_err(|e| {
        let msg = negotiation_message(&e);
        // paramiko logs the SSHException from its transport thread
        // (paramiko/transport.py:2274; traceback lines not reproduced).
        libevents::emit(
            sink.as_ref(),
            LibraryEvent::log(PARAMIKO_TRANSPORT_LOGGER, LogLevel::Error, format!("Exception (client): {msg}")),
        );
        match &e {
            russh::Error::IO(io) => NegotiateError::Banner { message: msg, context: Box::new(banner_context(Some(io))) },
            russh::Error::HUP | russh::Error::Disconnect | russh::Error::Version => {
                NegotiateError::Banner { message: msg, context: Box::new(banner_context(None)) }
            }
            // CATCH-ALL: protocol errors after the banner are raised without a context.
            _ => NegotiateError::Ssh(msg),
        }
    })?;
    established.store(true, Ordering::SeqCst);
    let key = lock(&server_key).take().ok_or_else(|| NegotiateError::Ssh("No existing session".to_owned()))?;
    let transport = Arc::new(RealTransport {
        rt: Arc::clone(rt),
        handle: tokio::sync::RwLock::new(handle),
        closed: AtomicBool::new(false),
        alive,
        channels: Mutex::new(Vec::new()),
        server_key: key.clone(),
        sink,
        open_failures,
    });
    Ok((transport, key))
}

/// How long an opener waits for the handler's record of a `CHANNEL_OPEN_FAILURE` (it is
/// queued in the same session-loop step that fails the open, so this is a bound only).
const OPEN_FAILURE_RECORD_WAIT: Duration = Duration::from_secs(1);

/// paramiko `CONNECTION_FAILED_CODE` text for a failure code.
fn open_failure_text(f: &ChannelOpenFailure) -> &'static str {
    match f {
        ChannelOpenFailure::AdministrativelyProhibited => "Administratively prohibited",
        ChannelOpenFailure::ConnectFailed => "Connect failed",
        ChannelOpenFailure::UnknownChannelType => "Unknown channel type",
        ChannelOpenFailure::ResourceShortage => "Resource shortage",
        ChannelOpenFailure::Other { .. } => "(unknown code)",
    }
}

/// paramiko `CONNECTION_FAILED_CODE` (paramiko/common.py).
fn channel_exception(f: &ChannelOpenFailure) -> SshError {
    let code = match f {
        ChannelOpenFailure::AdministrativelyProhibited => 1,
        ChannelOpenFailure::ConnectFailed => 2,
        ChannelOpenFailure::UnknownChannelType => 3,
        ChannelOpenFailure::ResourceShortage => 4,
        ChannelOpenFailure::Other { code, .. } => *code,
    };
    SshError::ChannelException { code, text: open_failure_text(f).to_owned() }
}

/// Map a channel-open outcome to paramiko's `open_channel` exceptions (`None`: the wait
/// loop gave up).
pub(crate) fn open_error(r: Option<russh::Error>) -> SshError {
    match r {
        None => SshError::SshException(CHANNEL_OPEN_TIMEOUT.to_owned()),
        Some(russh::Error::ChannelOpenFailure(f)) => channel_exception(&f),
        // CATCH-ALL: the transport died while waiting.
        Some(_) => SshError::SshException("Unable to open channel.".to_owned()),
    }
}

/// paramiko's `Transport.open_channel` wait loop (paramiko 4.0 `transport.py`, checked
/// in the oracle's site-packages): `event.wait(0.1)`, then give up when the transport
/// died, or when the channel is still not open and `start_ts + timeout < time.time()`.
/// So every open gets at least one 0.1 s slice; 0 and negative timeouts get only that
/// grace; NaN and `+inf` never time out. `None` = the timeout fired ([`open_error`]).
async fn paramiko_open_wait<T, F>(open: F, timeout: f64, active: impl Fn() -> bool) -> Result<T, Option<russh::Error>>
where
    F: std::future::Future<Output = Result<T, russh::Error>>,
{
    let start = tokio::time::Instant::now();
    tokio::pin!(open);
    loop {
        match tokio::time::timeout(CHANNEL_OPEN_SLICE, &mut open).await {
            Ok(r) => return r.map_err(Some),
            Err(_slice) if !active() => return Err(Some(russh::Error::Disconnect)),
            Err(_slice) if channel_open_expired(timeout, start.elapsed().as_secs_f64()) => return Err(None),
            Err(_slice) => {}
        }
    }
}

impl RealTransport {
    /// Password authentication (`Transport.auth_password` as `SSHClient._auth` calls it).
    pub(crate) fn auth_password(&self, username: &str, password: &str) -> Result<(), SshError> {
        let r = self.rt.block_on(async {
            let mut h = self.handle.write().await;
            tokio::time::timeout(AUTH_TIMEOUT, h.authenticate_password(username, password)).await
        });
        match r {
            Err(_elapsed) => Err(SshError::AuthenticationException("Authentication timeout.".to_owned())),
            Ok(Err(_)) => Err(transport_shut_down()),
            Ok(Ok(AuthResult::Success)) => Ok(()),
            // paramiko's wait_for_response returns the allowed types instead of raising,
            // so connect() returns normally on a partial success.
            Ok(Ok(AuthResult::Failure { partial_success: true, .. })) => Ok(()),
            Ok(Ok(AuthResult::Failure { remaining_methods, .. })) => {
                if !self.is_active() {
                    return Err(transport_shut_down());
                }
                let allowed: Vec<String> = remaining_methods.iter().map(|m| <&str>::from(m).to_owned()).collect();
                if allowed.iter().any(|m| m == "password") {
                    Err(SshError::AuthenticationException("Authentication failed.".to_owned()))
                } else {
                    Err(SshError::BadAuthenticationType {
                        message: "Bad authentication type".to_owned(),
                        allowed_types: allowed,
                    })
                }
            }
        }
    }

    /// `transport.open_channel("direct-tcpip", dest_addr, src_addr, timeout)` (sshtunnel).
    pub(crate) fn open_direct_tcpip(
        &self,
        dest: (&str, u16),
        src: (&str, u16),
        timeout: Duration,
    ) -> Result<russh::Channel<Msg>, SshError> {
        if !self.is_active() {
            return Err(SshError::SshException("SSH session not active".to_owned()));
        }
        let r = self.rt.block_on(async {
            let h = self.handle.read().await;
            let r = paramiko_open_wait(
                h.channel_open_direct_tcpip(dest.0, u32::from(dest.1), src.0, u32::from(src.1)),
                timeout.as_secs_f64(),
                || self.is_active(),
            )
            .await;
            if let Err(Some(russh::Error::ChannelOpenFailure(f))) = &r {
                self.log_open_failure(f).await;
            }
            r
        });
        r.map_err(open_error)
    }

    /// paramiko's `Transport._parse_channel_open_failure` logs
    /// `Secsh channel {chanid} open FAILED: {reason_str}: {reason_text}`
    /// (paramiko/transport.py, ERROR on `paramiko.transport`) before `open_channel`
    /// raises `ChannelException`; `reason_str` is the server's description.
    async fn log_open_failure(&self, f: &ChannelOpenFailure) {
        let record = async {
            loop {
                let next = lock(&self.open_failures.queue).pop_front();
                if let Some(entry) = next {
                    return entry;
                }
                self.open_failures.notify.notified().await;
            }
        };
        let Ok((number, description)) = tokio::time::timeout(OPEN_FAILURE_RECORD_WAIT, record).await else {
            return;
        };
        // paramiko numbers a transport's channels from 0 (`_next_channel`), russh from 2.
        let chanid = number.wrapping_sub(2) & 0x00FF_FFFF;
        libevents::emit(
            self.sink.as_ref(),
            LibraryEvent::log(
                PARAMIKO_TRANSPORT_LOGGER,
                LogLevel::Error,
                format!("Secsh channel {chanid} open FAILED: {description}: {}", open_failure_text(f)),
            ),
        );
    }

    /// `transport.open_session(timeout=timeout)` (`None` = `channel_timeout`).
    fn open_raw_session(&self, timeout: Option<f64>) -> Result<russh::Channel<Msg>, SshError> {
        if !self.is_active() {
            return Err(SshError::SshException("SSH session not active".to_owned()));
        }
        let timeout = timeout.unwrap_or(CHANNEL_TIMEOUT_SECS);
        let r = self.rt.block_on(async {
            let h = self.handle.read().await;
            let r = paramiko_open_wait(h.channel_open_session(), timeout, || self.is_active()).await;
            if let Err(Some(russh::Error::ChannelOpenFailure(f))) = &r {
                self.log_open_failure(f).await;
            }
            r
        });
        r.map_err(open_error)
    }
    /// The runtime this transport lives on.
    pub(crate) fn runtime(&self) -> &Arc<RtThread> {
        &self.rt
    }

    /// `transport.close()`: channels are unlinked (closed) and the socket goes away.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        for c in lock(&self.channels).iter().filter_map(Weak::upgrade) {
            c.shared.update(ChanState::set_closed);
        }
        self.rt.block_on(async {
            let h = self.handle.read().await;
            let _ignored = h.disconnect(Disconnect::ByApplication, "", "en").await;
        });
    }
}

fn transport_shut_down() -> SshError {
    SshError::AuthenticationException("Authentication failed: transport shut down or saw EOF".to_owned())
}

impl SshTransport for RealTransport {
    fn is_active(&self) -> bool {
        if self.closed.load(Ordering::SeqCst) || !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        // An auth in progress holds the write lock; the session is alive then.
        self.handle.try_read().map(|h| !h.is_closed()).unwrap_or(true)
    }

    fn open_session(&self, timeout: Option<f64>) -> Result<Arc<dyn SshChannel>, SshError> {
        let chan = self.open_raw_session(timeout)?;
        let (read, write) = chan.split();
        let shared = Arc::new(ChanShared::default());
        self.rt.spawn(pump(read, Arc::clone(&shared)));
        let c = Arc::new(RealChannel { rt: Arc::clone(&self.rt), shared, write });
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
        Some(self.server_key.clone())
    }
}

// ---------------------------------------------------------------------------------
// Channel.
// ---------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ChanState {
    out: VecDeque<u8>,
    err: VecDeque<u8>,
    /// paramiko's `in_buffer`/`in_stderr_buffer` are closed (remote EOF or close).
    in_closed: bool,
    /// `chan.eof_received` (also set by `shutdown(0)`, which keeps the buffers open).
    eof_received: bool,
    eof_sent: bool,
    closed: bool,
    exit_status: Option<i64>,
    replies: VecDeque<bool>,
    timeout: Option<Duration>,
}

impl ChanState {
    fn set_closed(&mut self) {
        self.closed = true;
        self.in_closed = true;
    }
}

#[derive(Debug, Default)]
struct ChanShared {
    st: Mutex<ChanState>,
    cv: Condvar,
}

impl ChanShared {
    fn update(&self, f: impl FnOnce(&mut ChanState)) {
        f(&mut lock(&self.st));
        self.cv.notify_all();
    }

    /// Wait until `ready` holds or `deadline` passes; `(guard, ready)`.
    fn wait_until<'a>(
        &'a self,
        mut st: MutexGuard<'a, ChanState>,
        deadline: Option<Instant>,
        ready: impl Fn(&ChanState) -> bool,
    ) -> (MutexGuard<'a, ChanState>, bool) {
        loop {
            if ready(&st) {
                return (st, true);
            }
            match deadline {
                None => st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner),
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return (st, false);
                    }
                    st = self.cv.wait_timeout(st, left).unwrap_or_else(PoisonError::into_inner).0;
                }
            }
        }
    }
}

/// Copies russh channel messages into paramiko-style buffers.
async fn pump(mut read: ChannelReadHalf, shared: Arc<ChanShared>) {
    loop {
        let msg = read.wait().await;
        let mut stop = false;
        shared.update(|st| match msg {
            Some(ChannelMsg::Data { data }) => st.out.extend(data.iter()),
            Some(ChannelMsg::ExtendedData { data, ext: 1 }) => st.err.extend(data.iter()),
            Some(ChannelMsg::Eof) => {
                st.eof_received = true;
                st.in_closed = true;
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => st.exit_status = Some(i64::from(exit_status)),
            Some(ChannelMsg::Success) => st.replies.push_back(true),
            Some(ChannelMsg::Failure) => st.replies.push_back(false),
            Some(ChannelMsg::Close) | None => {
                st.set_closed();
                stop = true;
            }
            // CATCH-ALL: window adjustments, exit-signal (paramiko ignores it; the exit
            // status stays -1) and extended data types other than stderr (paramiko logs
            // and discards them).
            Some(_) => {}
        });
        if stop {
            return;
        }
    }
}

/// A `paramiko.Channel` over a russh session channel.
pub struct RealChannel {
    rt: Arc<RtThread>,
    shared: Arc<ChanShared>,
    write: ChannelWriteHalf<Msg>,
}

enum ChanRequest<'a> {
    Pty,
    Shell,
    Exec(&'a str),
}

impl RealChannel {
    fn recv_from(&self, nbytes: usize, stderr: bool) -> Result<Vec<u8>, SshError> {
        let st = lock(&self.shared.st);
        let deadline = st.timeout.and_then(deadline_after);
        let (mut st, ready) = self.shared.wait_until(st, deadline, |s| {
            let buf = if stderr { &s.err } else { &s.out };
            !buf.is_empty() || s.in_closed
        });
        if !ready {
            return Err(SshError::socket_timeout(""));
        }
        let buf = if stderr { &mut st.err } else { &mut st.out };
        let n = nbytes.min(buf.len());
        Ok(buf.drain(..n).collect())
    }

    /// `_wait_for_event` after a want-reply channel request.
    fn request(&self, what: ChanRequest<'_>) -> Result<(), SshError> {
        {
            let st = lock(&self.shared.st);
            if st.closed || st.eof_received || st.eof_sent {
                return Err(SshError::SshException("Channel is not open".to_owned()));
            }
        }
        let sent = self.rt.block_on(async {
            match what {
                ChanRequest::Pty => self.write.request_pty(true, PTY_TERM, PTY_WIDTH, PTY_HEIGHT, 0, 0, &[]).await,
                ChanRequest::Shell => self.write.request_shell(true).await,
                ChanRequest::Exec(cmd) => self.write.exec(true, cmd.as_bytes().to_vec()).await,
            }
        });
        if sent.is_err() {
            self.shared.update(ChanState::set_closed);
            return Err(SshError::SshException("Channel closed.".to_owned()));
        }
        let st = lock(&self.shared.st);
        let (mut st, _) = self.shared.wait_until(st, None, |s| !s.replies.is_empty() || s.closed);
        match st.replies.pop_front() {
            Some(true) => Ok(()),
            Some(false) => {
                drop(st);
                // paramiko `_request_failed` closes the channel.
                self.close();
                Err(SshError::SshException("Channel closed.".to_owned()))
            }
            None => Err(SshError::SshException("Channel closed.".to_owned())),
        }
    }
}

impl SshChannel for RealChannel {
    fn recv_ready(&self) -> bool {
        !lock(&self.shared.st).out.is_empty()
    }

    fn recv(&self, nbytes: usize) -> Result<Vec<u8>, SshError> {
        self.recv_from(nbytes, false)
    }

    fn recv_stderr_ready(&self) -> bool {
        !lock(&self.shared.st).err.is_empty()
    }

    fn recv_stderr(&self, nbytes: usize) -> Result<Vec<u8>, SshError> {
        self.recv_from(nbytes, true)
    }

    fn exit_status_ready(&self) -> bool {
        let st = lock(&self.shared.st);
        st.closed || st.exit_status.is_some()
    }

    fn recv_exit_status(&self) -> i64 {
        let st = lock(&self.shared.st);
        let (st, _) = self.shared.wait_until(st, None, |s| s.closed || s.exit_status.is_some());
        st.exit_status.unwrap_or(-1)
    }

    fn settimeout(&self, timeout: Option<Duration>) {
        lock(&self.shared.st).timeout = timeout;
    }

    fn send(&self, data: &[u8]) -> Result<usize, SshError> {
        let timeout = {
            let st = lock(&self.shared.st);
            if st.closed {
                return Err(PyOsError::message(OsErrorClass::OSError, "Socket is closed").into());
            }
            if st.eof_sent {
                return Ok(0);
            }
            st.timeout
        };
        // paramiko may send a prefix (window/packet size) and return its length; the
        // whole buffer is sent here (CPACT never inspects the count). UNVERIFIED.
        let fut = self.write.data_bytes(data.to_vec());
        let r = match timeout {
            Some(t) => match self.rt.block_on_timeout(t, fut) {
                Ok(r) => r,
                Err(_elapsed) => return Err(SshError::socket_timeout("")),
            },
            None => self.rt.block_on(fut),
        };
        match r {
            Ok(()) => Ok(data.len()),
            Err(_) => Err(PyOsError::message(OsErrorClass::OSError, "Socket is closed").into()),
        }
    }

    fn closed(&self) -> bool {
        lock(&self.shared.st).closed
    }

    fn eof_received(&self) -> bool {
        lock(&self.shared.st).eof_received
    }

    fn get_pty(&self) -> Result<(), SshError> {
        self.request(ChanRequest::Pty)
    }

    fn invoke_shell(&self) -> Result<(), SshError> {
        self.request(ChanRequest::Shell)
    }

    fn exec_command(&self, command: &str) -> Result<(), SshError> {
        self.request(ChanRequest::Exec(command))
    }

    fn shutdown(&self, how: u8) {
        let send_eof = {
            let mut st = lock(&self.shared.st);
            if how == 0 || how == 2 {
                st.eof_received = true;
            }
            let send = (how == 1 || how == 2) && !st.eof_sent && !st.closed;
            if how == 1 || how == 2 {
                st.eof_sent = true;
            }
            send
        };
        if send_eof {
            let _ignored = self.rt.block_on(self.write.eof());
        }
    }

    fn close(&self) {
        {
            let st = lock(&self.shared.st);
            if st.closed {
                return;
            }
        }
        let _ignored = self.rt.block_on(self.write.close());
        self.shared.update(ChanState::set_closed);
    }
}

// ---------------------------------------------------------------------------------
// SSHClient.
// ---------------------------------------------------------------------------------

/// `paramiko` over russh: every `SSHClient()` gets its own runtime.
#[derive(Clone, Default)]
pub struct RealSshApi {
    sink: Option<Arc<dyn LibrarySink>>,
}

impl RealSshApi {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Report paramiko's own log output (see [`crate::libevents`]) to `sink`.
    #[must_use]
    pub fn with_sink(sink: Arc<dyn LibrarySink>) -> Self {
        Self { sink: Some(sink) }
    }
}

impl SshApi for RealSshApi {
    fn ssh_client(&self) -> Arc<dyn SshClient> {
        Arc::new(RealSshClient::new(self.sink.clone()))
    }
}

/// `paramiko.SSHClient` over russh.
pub struct RealSshClient {
    store: Mutex<HostKeyStore>,
    transport: Mutex<Option<Arc<RealTransport>>>,
    rt: OnceLock<Arc<RtThread>>,
    sink: Option<Arc<dyn LibrarySink>>,
}

impl RealSshClient {
    #[must_use]
    pub fn new(sink: Option<Arc<dyn LibrarySink>>) -> Self {
        Self { store: Mutex::new(HostKeyStore::default()), transport: Mutex::new(None), rt: OnceLock::new(), sink }
    }

    fn runtime(&self) -> Result<Arc<RtThread>, SshError> {
        if let Some(rt) = self.rt.get() {
            return Ok(Arc::clone(rt));
        }
        let rt = Arc::new(RtThread::start("cpact-ssh").map_err(|e| PyOsError::from_io(&e, None))?);
        Ok(Arc::clone(self.rt.get_or_init(|| rt)))
    }

    fn live_transport(&self) -> Option<Arc<RealTransport>> {
        lock(&self.transport).clone()
    }
}

/// russh preferences with paramiko's reordering: the key type of the first known
/// key moves to the front of the host-key algorithms.
pub(crate) fn client_config(preferred_key_types: &[&str], keepalive: Option<Duration>) -> client::Config {
    let mut config = client::Config { keepalive_interval: keepalive, keepalive_max: 0, ..client::Config::default() };
    if !preferred_key_types.is_empty() {
        let mut front: Vec<Algorithm> = Vec::new();
        for name in preferred_key_types {
            if let Ok(a) = Algorithm::new(name) {
                front.push(a);
            }
        }
        let rest = config.preferred.key.iter().filter(|a| !front.contains(a)).cloned();
        let mut keys = front.clone();
        keys.extend(rest);
        config.preferred.key = keys.into();
    }
    config
}

impl SshClient for RealSshClient {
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
        let rt = self.runtime()?;
        let timeout = params.timeout.and_then(secs);
        // paramiko/client.py `_families_and_addresses` + the per-family connect loop.
        let addrs = getaddrinfo(&params.hostname, params.port)?;
        let mut refused: Vec<String> = Vec::new();
        let mut sock = None;
        for addr in &addrs {
            match tcp_connect(addr, timeout) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) if is_refused_or_unreachable(&e) => {
                    let ip = addr.ip().to_string();
                    if !refused.contains(&ip) {
                        refused.push(ip);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        let Some(sock) = sock else {
            return Err(SshError::no_valid_connections(params.port, refused));
        };
        let store = lock(&self.store).clone();
        let preferred = store.preferred_key_type(&params.hostname, params.port);
        let config = client_config(&preferred.iter().map(String::as_str).collect::<Vec<_>>(), None);
        let (transport, server_key) = match negotiate(&rt, sock, config, timeout, self.sink.clone()) {
            Ok(t) => t,
            // `start_client(timeout)` returns silently; `get_remote_server_key()` raises.
            Err(NegotiateError::Timeout) => return Err(SshError::SshException("No existing session".to_owned())),
            Err(NegotiateError::Ssh(msg)) => return Err(SshError::SshException(msg)),
            Err(NegotiateError::Banner { message, context }) => {
                return Err(SshError::SshExceptionInContext { message, context });
            }
        };
        // paramiko assigns `self._transport` before the host-key check and auth.
        *lock(&self.transport) = Some(Arc::clone(&transport));
        store.verify(&params.hostname, params.port, &server_key)?;
        let Some(password) = params.password.as_deref() else {
            return Err(SshError::SshException("No authentication methods available".to_owned()));
        };
        transport.auth_password(&params.username, password)
    }

    fn get_transport(&self) -> Option<Arc<dyn SshTransport>> {
        self.live_transport().map(|t| t as Arc<dyn SshTransport>)
    }

    fn exec_command(&self, command: &str, timeout: Option<f64>) -> Result<ExecStreams, SshError> {
        exec_on_transport(self.get_transport(), command, timeout)
    }

    fn open_sftp(&self) -> Result<Box<dyn SftpClient>, SshError> {
        let Some(t) = self.live_transport() else {
            return Err(sftp_without_transport());
        };
        // SFTPClient.from_transport: open_session(), invoke_subsystem("sftp"), version.
        let mut chan = t.open_raw_session(None)?;
        let rt = Arc::clone(t.runtime());
        let accepted = rt.block_on(async {
            if chan.request_subsystem(true, "sftp").await.is_err() {
                return false;
            }
            loop {
                match chan.wait().await {
                    Some(ChannelMsg::Success) => return true,
                    Some(ChannelMsg::Failure | ChannelMsg::Close) | None => return false,
                    // CATCH-ALL: window adjustments before the reply.
                    Some(_) => {}
                }
            }
        });
        if !accepted {
            return Err(SshError::SshException("Channel closed.".to_owned()));
        }
        let session = rt
            .block_on(russh_sftp::client::SftpSession::new(chan.into_stream()))
            .map_err(|_| SshError::SshException("EOF during negotiation".to_owned()))?;
        session.set_timeout(SFTP_REQUEST_TIMEOUT_SECS);
        Ok(Box::new(RealSftp { rt, session }))
    }

    fn close(&self) {
        if let Some(t) = lock(&self.transport).take() {
            t.close();
        }
    }
}

// ---------------------------------------------------------------------------------
// SFTPClient.
// ---------------------------------------------------------------------------------

/// `paramiko.SFTPClient` over russh-sftp.
pub struct RealSftp {
    rt: Arc<RtThread>,
    session: russh_sftp::client::SftpSession,
}

/// `SFTPClient._convert_status` (paramiko/sftp_client.py:926).
fn sftp_error(e: russh_sftp::client::error::Error) -> SshError {
    use russh_sftp::client::error::Error as E;
    use russh_sftp::protocol::StatusCode;
    match e {
        E::Status(s) => match s.status_code {
            StatusCode::Eof => SshError::Eof(s.error_message),
            StatusCode::NoSuchFile => PyOsError::errno(2, s.error_message, None).into(),
            StatusCode::PermissionDenied => PyOsError::errno(13, s.error_message, None).into(),
            // CATCH-ALL: `raise IOError(text)`.
            _ => PyOsError::message(OsErrorClass::OSError, s.error_message).into(),
        },
        // CATCH-ALL: transport-level failures (paramiko would raise EOFError or
        // SSHException from its packetizer). UNVERIFIED text.
        other => PyOsError::message(OsErrorClass::OSError, other.to_string()).into(),
    }
}

fn io_to_sftp(e: &std::io::Error) -> SshError {
    PyOsError::message(OsErrorClass::OSError, e.to_string()).into()
}

impl SftpClient for RealSftp {
    fn get(&self, remotepath: &str, localpath: &Path) -> Result<(), SshError> {
        let shown = localpath.display().to_string();
        // `with open(localpath, "wb") as fl:` comes first.
        let mut local = std::fs::File::create(localpath).map_err(|e| PyOsError::from_io_open(&e, &shown))?;
        // getfo: `self.stat(remotepath)`, then `self.open(remotepath, "rb")`.
        self.rt.block_on(self.session.metadata(remotepath)).map_err(sftp_error)?;
        let data = self.rt.block_on(async {
            let mut f = self.session.open(remotepath).await.map_err(sftp_error)?;
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).await.map_err(|e| io_to_sftp(&e))?;
            Ok::<_, SshError>(buf)
        })?;
        std::io::Write::write_all(&mut local, &data).map_err(|e| PyOsError::from_io(&e, None))?;
        drop(local);
        let written = std::fs::metadata(localpath).map_err(|e| PyOsError::from_io(&e, Some(&shown)))?.len();
        let size = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if written != size {
            return Err(PyOsError::message(
                OsErrorClass::OSError,
                format!("size mismatch in get!  {written} != {size}"),
            )
            .into());
        }
        Ok(())
    }

    fn put(&self, localpath: &Path, remotepath: &str) -> Result<(), SshError> {
        let shown = localpath.display().to_string();
        // `file_size = os.stat(localpath).st_size`, then `open(localpath, "rb")`.
        std::fs::metadata(localpath).map_err(|e| PyOsError::from_io(&e, Some(&shown)))?;
        let data = std::fs::read(localpath).map_err(|e| PyOsError::from_io_open(&e, &shown))?;
        self.rt.block_on(async {
            let mut f = self.session.create(remotepath).await.map_err(sftp_error)?;
            f.write_all(&data).await.map_err(|e| io_to_sftp(&e))?;
            f.shutdown().await.map_err(|e| io_to_sftp(&e))?;
            Ok::<_, SshError>(())
        })?;
        // confirm=True: `s = self.stat(remotepath)` and compare sizes.
        let remote = self.rt.block_on(self.session.metadata(remotepath)).map_err(sftp_error)?.len();
        let size = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if remote != size {
            return Err(PyOsError::message(
                OsErrorClass::OSError,
                format!("size mismatch in put!  {remote} != {size}"),
            )
            .into());
        }
        Ok(())
    }

    fn close(&self) {
        let _ignored = self.rt.block_on(self.session.close());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::b64;
    use crate::libevents::CollectingSink;
    use crate::ssh::RejectPolicy;
    use crate::ssh::testserver::{TestServer, host_key_for_seed, pkey_of};

    fn params(port: u16, password: Option<&str>, timeout: Option<f64>) -> ConnectParams {
        ConnectParams {
            hostname: "127.0.0.1".into(),
            port,
            username: "root".into(),
            password: password.map(str::to_owned),
            timeout,
            allow_agent: false,
            look_for_keys: false,
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cpact_real_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn known_hosts(dir: &Path, port: u16, key: &PKey) -> std::path::PathBuf {
        let p = dir.join("known_hosts");
        std::fs::write(&p, format!("[127.0.0.1]:{port} {} {}\n", key.get_name(), key.get_base64())).unwrap();
        p
    }

    fn connected(server: &TestServer, tag: &str) -> (Arc<dyn SshClient>, std::path::PathBuf) {
        let dir = temp_dir(tag);
        let kh = known_hosts(&dir, server.port(), &server.host_key);
        let c = RealSshApi::new().ssh_client();
        c.load_host_keys(&kh).unwrap();
        c.connect(&params(server.port(), Some("pw"), Some(10.0))).unwrap();
        (c, dir)
    }

    /// The real channel-open loop ([`paramiko_open_wait`]) on a tokio clock, without a
    /// lab: zero/negative timeouts get one 0.1 s slice, a channel that opens within it
    /// succeeds, NaN never gives up.
    #[test]
    fn open_wait_loop_matches_paramiko() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let later = |ms: u64| async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok::<u8, russh::Error>(7)
        };
        rt.block_on(async {
            assert_eq!(paramiko_open_wait(later(30), 0.0, || true).await.unwrap(), 7);
            assert_eq!(paramiko_open_wait(later(30), -5.0, || true).await.unwrap(), 7);
            let start = tokio::time::Instant::now();
            let r = paramiko_open_wait(std::future::pending::<Result<u8, russh::Error>>(), 0.0, || true).await;
            assert!(matches!(r, Err(None)));
            assert!(start.elapsed() >= CHANNEL_OPEN_SLICE);
            assert_eq!(paramiko_open_wait(later(350), f64::NAN, || true).await.unwrap(), 7);
            assert_eq!(paramiko_open_wait(later(350), f64::INFINITY, || true).await.unwrap(), 7);
            let r = paramiko_open_wait(std::future::pending::<Result<u8, russh::Error>>(), 10.0, || false).await;
            assert!(matches!(r, Err(Some(_))));
        });
        assert_eq!(open_error(None).to_string(), "Timeout opening channel.");
        assert_eq!(open_error(Some(russh::Error::Disconnect)).to_string(), "Unable to open channel.");
    }

    #[test]
    fn exec_streams_exit_status_and_timeouts() {
        let server = TestServer::start("pw");
        let (c, dir) = connected(&server, "exec");
        assert!(c.get_transport().unwrap().is_active());

        let s = c.exec_command("echo hello", None).unwrap();
        assert_eq!(s.stdout.read().unwrap(), b"hello\n");
        assert_eq!(s.stdout.channel().recv_exit_status(), 0);

        let s = c.exec_command("fail", Some(5.0)).unwrap();
        assert_eq!(s.stderr.read().unwrap(), b"boom\n");
        assert_eq!(s.stdout.read().unwrap(), b"");
        assert_eq!(s.stdout.channel().recv_exit_status(), 3);

        // The `_collect_channel_output` polling loop (ssh_connection.py:688-709).
        let s = c.exec_command("echo polled", None).unwrap();
        let ch = Arc::clone(s.stdout.channel());
        let mut out = Vec::new();
        loop {
            let mut busy = false;
            if ch.recv_ready() {
                out.extend(ch.recv(65536).unwrap());
                busy = true;
            }
            if ch.recv_stderr_ready() {
                ch.recv_stderr(65536).unwrap();
                busy = true;
            }
            if !busy && ch.exit_status_ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // Drain what arrived together with the exit status.
        while ch.recv_ready() {
            out.extend(ch.recv(65536).unwrap());
        }
        assert_eq!(out, b"polled\n");

        let e = c.exec_command("reject", None).unwrap_err();
        assert_eq!(e.to_string(), "Channel closed.");

        let s = c.exec_command("sleep", Some(0.3)).unwrap();
        let e = s.stdout.read().unwrap_err();
        assert!(e.is_socket_timeout() && e.to_string().is_empty(), "{e:?}");
        assert!(!s.stdout.channel().exit_status_ready());
        s.stdin.close();
        s.stdout.channel().close();
        assert!(s.stdout.channel().closed());
        assert_eq!(s.stdout.channel().send(b"x").unwrap_err().to_string(), "Socket is closed");

        let s = c.exec_command("nostatus", None).unwrap();
        assert_eq!(s.stdout.read().unwrap(), b"partial");
        assert_eq!(s.stdout.channel().recv_exit_status(), -1);

        let t = c.get_transport().unwrap();
        let live = t.open_session(None).unwrap();
        assert!(t.channels().iter().any(|x| Arc::ptr_eq(x, &live)));
        c.close();
        assert!(live.closed());
        assert!(!t.is_active());
        assert!(c.get_transport().is_none());
        assert_eq!(server.execs.lock().unwrap().first().map(String::as_str), Some("echo hello"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pty_shell_conversation() {
        let server = TestServer::start("pw");
        let (c, dir) = connected(&server, "shell");
        let ch = c.get_transport().unwrap().open_session(None).unwrap();
        ch.get_pty().unwrap();
        ch.invoke_shell().unwrap();
        ch.settimeout(Some(Duration::from_secs(5)));
        let mut text = Vec::new();
        while !String::from_utf8_lossy(&text).contains("$ ") {
            text.extend(ch.recv(4096).unwrap());
        }
        assert_eq!(text, b"Welcome\r\n$ ");
        assert_eq!(ch.send(b"id -u\n").unwrap(), 6);
        let mut text = Vec::new();
        while !String::from_utf8_lossy(&text).ends_with("$ ") {
            text.extend(ch.recv(4096).unwrap());
        }
        assert_eq!(String::from_utf8_lossy(&text), "id -u\r\nok:id -u\r\n$ ");
        // A short channel timeout with nothing to read raises socket.timeout().
        ch.settimeout(Some(Duration::from_millis(100)));
        assert!(ch.recv(4096).unwrap_err().is_socket_timeout());
        ch.send(b"exit\n").unwrap();
        ch.settimeout(Some(Duration::from_secs(5)));
        assert_eq!(ch.recv(4096).unwrap(), b"");
        assert!(ch.eof_received());
        // Requests on a channel that saw EOF are refused locally, as in paramiko.
        assert_eq!(ch.invoke_shell().unwrap_err().to_string(), "Channel is not open");
        ch.shutdown(2);
        ch.close();
        c.close();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sftp_put_get_and_errors() {
        let server = TestServer::start("pw");
        let (c, dir) = connected(&server, "sftp");
        let sftp = c.open_sftp().unwrap();
        let local = dir.join("up.bin");
        let payload: Vec<u8> = (0..70_000u32).map(|i| u8::try_from(i % 251).unwrap()).collect();
        std::fs::write(&local, &payload).unwrap();
        sftp.put(&local, "/remote/up.bin").unwrap();
        assert_eq!(server.files.lock().unwrap().get("/remote/up.bin").unwrap(), &payload);
        let back = dir.join("down.bin");
        sftp.get("/remote/up.bin", &back).unwrap();
        assert_eq!(std::fs::read(&back).unwrap(), payload);
        let missing_local = dir.join("never.bin");
        let e = sftp.get("/nope", &missing_local).unwrap_err();
        assert_eq!(e.to_string(), "[Errno 2] No such file");
        assert!(missing_local.exists(), "paramiko opens the local file before the remote one");
        let e = sftp.put(&dir.join("absent"), "/x").unwrap_err();
        assert!(e.is_os_error());
        sftp.close();
        c.close();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn host_key_and_auth_failures_match_paramiko() {
        let server = TestServer::start("pw");
        // No known_hosts entry + RejectPolicy (paramiko's default).
        let c = RealSshApi::new().ssh_client();
        c.set_missing_host_key_policy(Arc::new(RejectPolicy));
        let e = c.connect(&params(server.port(), Some("pw"), Some(10.0))).unwrap_err();
        assert_eq!(e.to_string(), format!("Server '[127.0.0.1]:{}' not found in known_hosts", server.port()));
        // paramiko keeps the negotiated (unauthenticated) transport after the check fails.
        assert!(c.get_transport().unwrap().is_active());
        c.close();

        // Known key of another server → BadHostKeyException.
        let dir = temp_dir("badkey");
        let other = pkey_of(&host_key_for_seed(9));
        let kh = known_hosts(&dir, server.port(), &other);
        let c = RealSshApi::new().ssh_client();
        c.load_host_keys(&kh).unwrap();
        let e = c.connect(&params(server.port(), Some("pw"), Some(10.0))).unwrap_err();
        assert!(e.is_host_key_error(), "{e}");
        assert_eq!(e.python_type(), "paramiko.ssh_exception.BadHostKeyException");
        assert!(e.to_string().starts_with("Host key for server '127.0.0.1' does not match: got '"));
        c.close();

        // Wrong password.
        let kh = known_hosts(&dir, server.port(), &server.host_key);
        let c = RealSshApi::new().ssh_client();
        c.load_host_keys(&kh).unwrap();
        let e = c.connect(&params(server.port(), Some("bad"), Some(10.0))).unwrap_err();
        assert_eq!(e.traceback_last_line(), "paramiko.ssh_exception.AuthenticationException: Authentication failed.");
        let e = c.connect(&params(server.port(), None, Some(10.0))).unwrap_err();
        assert_eq!(e.to_string(), "No authentication methods available");
        c.close();
        std::fs::remove_dir_all(dir).unwrap();
        let _ = b64::encode(b"");
    }

    #[test]
    fn socket_level_failures_match_the_oracle() {
        // Refused port (oracle: "[Errno None] Unable to connect to port P on 127.0.0.1").
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = l.local_addr().unwrap().port();
        drop(l);
        let c = RealSshApi::new().ssh_client();
        let e = c.connect(&params(dead, Some("pw"), Some(5.0))).unwrap_err();
        assert_eq!(e.to_string(), format!("[Errno None] Unable to connect to port {dead} on 127.0.0.1"));
        assert_eq!(e.python_type(), "paramiko.ssh_exception.NoValidConnectionsError");

        // Server that accepts and never speaks, connect(timeout=0.5) → "No existing session".
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let e = c.connect(&params(port, Some("pw"), Some(0.5))).unwrap_err();
        assert_eq!(e.to_string(), "No existing session");
        drop(silent);

        // Server that closes during the banner.
        let closer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closer.local_addr().unwrap().port();
        let t = std::thread::spawn(move || {
            let (s, _) = closer.accept().unwrap();
            drop(s);
        });
        let sink = Arc::new(CollectingSink::new());
        let c = RealSshApi::with_sink(sink.clone()).ssh_client();
        let e = c.connect(&params(port, Some("pw"), Some(5.0))).unwrap_err();
        t.join().unwrap();
        assert!(e.to_string().starts_with("Error reading SSH protocol banner"), "{e}");
        // `raise SSHException(...)` inside `except`: the handled exception is the context.
        assert_eq!(e.python_type(), "paramiko.ssh_exception.SSHException");
        let SshError::SshExceptionInContext { context, .. } = &e else { panic!("no context: {e:?}") };
        assert_eq!(e.to_string(), format!("Error reading SSH protocol banner{context}"));
        assert!(context.is_eof() || context.is_os_error(), "{context:?}");
        if cfg!(windows) {
            assert_eq!(
                banner_cause(None),
                "[WinError 10053] An established connection was aborted by the software in your host machine"
            );
        }
        let events = sink.take();
        assert_eq!(
            events,
            vec![LibraryEvent::log(PARAMIKO_TRANSPORT_LOGGER, LogLevel::Error, format!("Exception (client): {e}"))]
        );

        // Before connect (oracle texts).
        let c = RealSshApi::new().ssh_client();
        assert_eq!(c.exec_command("x", None).unwrap_err().to_string(), "'NoneType' object has no attribute 'open_session'");
        assert_eq!(
            c.open_sftp().err().unwrap().to_string(),
            "'NoneType' object has no attribute 'open_sftp_client'"
        );
        assert!(c.get_transport().is_none());
    }

    #[test]
    fn unresolvable_host_is_gaierror() {
        let c = RealSshApi::new().ssh_client();
        let mut p = params(22, Some("pw"), Some(5.0));
        p.hostname = "nonexistent.invalid".into();
        let e = c.connect(&p).unwrap_err();
        assert_eq!(e.python_type(), "socket.gaierror");
        if cfg!(windows) {
            assert_eq!(e.to_string(), "[Errno 11001] getaddrinfo failed");
        }
    }
}
