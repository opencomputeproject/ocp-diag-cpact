// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Real `SSHTunnelForwarder`: a russh session to the gateway, a `std::net::TcpListener`
//! on the local bind address, an accept thread, and one `direct-tcpip` channel per
//! accepted connection (piped on the forwarder's private runtime).
//!
//! Follows sshtunnel 0.5.1 + paramiko 4.0 step by step: `paramiko.Transport((host,
//! port))` (getaddrinfo, blocking connect per address, `SSHException("Unable to
//! connect to {host}: {reason}")`), `Transport.connect(hostkey=, username=,
//! password=)` (host-key algorithms restricted to the expected key's type,
//! `SSHException("Bad host key from server")`, password auth), then the local
//! `TCPServer` (IPv4 only, like `socketserver.TCPServer`).
//!
//! Divergence (UNVERIFIED): Python's `TCPServer` sets `SO_REUSEADDR`, which on Windows
//! lets it bind a port another socket already listens on; `std` does not, so a busy
//! local port fails here with sshtunnel's "Couldn't open tunnel" message.

use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use cpact_pyshim::py_fmt::str_repr;
use russh::keys::ssh_key::Algorithm;

use super::mock::lock;
use super::{
    ForwarderParams, TUNNEL_TIMEOUT_SECS, TunnelApi, TunnelError, TunnelForwarder, address_to_str, check_started,
    validate,
};
use crate::libevents::{self, LibraryEvent, LibrarySink, LogLevel, PARAMIKO_TRANSPORT_LOGGER, SSHTUNNEL_LOGGER};
use crate::rt::RtThread;
use crate::ssh::PKey;
use crate::ssh::SshTransport;
use crate::ssh::real::{NegotiateError, RealTransport, client_config, getaddrinfo, negotiate, secs, tcp_connect};

/// paramiko `Transport.banner_timeout` (paramiko/transport.py:563).
const BANNER_TIMEOUT: Duration = Duration::from_secs(15);
/// `_serve_forever_wrapper(poll_interval=0.1)`.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// `sshtunnel` over russh.
#[derive(Clone, Default)]
pub struct RealTunnelApi {
    sink: Option<Arc<dyn LibrarySink>>,
}

impl RealTunnelApi {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Report sshtunnel/paramiko log output (see [`crate::libevents`]) to `sink`.
    #[must_use]
    pub fn with_sink(sink: Arc<dyn LibrarySink>) -> Self {
        Self { sink: Some(sink) }
    }
}

impl TunnelApi for RealTunnelApi {
    fn create_logger(&self) {
        libevents::emit(self.sink.as_ref(), LibraryEvent::SshtunnelLoggerInstalled);
    }

    fn forwarder(&self, params: &ForwarderParams) -> Result<Arc<dyn TunnelForwarder>, TunnelError> {
        validate(params)?;
        Ok(Arc::new(RealForwarder { params: params.clone(), sink: self.sink.clone(), state: Mutex::new(State::default()) }))
    }
}

struct Server {
    local: SocketAddr,
    listener: Option<TcpListener>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    rt: Option<Arc<RtThread>>,
    transport: Option<Arc<RealTransport>>,
    server: Option<Server>,
    alive: bool,
}

impl State {
    fn active(&self) -> bool {
        self.transport.as_ref().is_some_and(|t| t.is_active())
    }
}

/// One `SSHTunnelForwarder`.
pub struct RealForwarder {
    params: ForwarderParams,
    sink: Option<Arc<dyn LibrarySink>>,
    state: Mutex<State>,
}

enum GatewayError {
    /// `socket.gaierror` from `paramiko.Transport((host, port))`.
    Unresolved,
    /// `paramiko.SSHException` / `socket.error`: `e.args[0]`.
    Failed(String),
}

/// `Transport.connect(hostkey=...)` restricts the host-key algorithms to the key's type
/// (paramiko/transport.py, `connect`).
fn tunnel_config(host_key: Option<&PKey>, keepalive: f64) -> russh::client::Config {
    let keepalive = if keepalive > 0.0 { secs(keepalive) } else { None };
    let mut config = client_config(&[], keepalive);
    let names: Vec<&str> = match host_key {
        Some(k) if k.get_name() == "ssh-rsa" => vec!["rsa-sha2-512", "rsa-sha2-256", "ssh-rsa"],
        Some(k) => vec![k.get_name()],
        None => Vec::new(),
    };
    let algos: Vec<Algorithm> = names.iter().filter_map(|n| Algorithm::new(n).ok()).collect();
    if !algos.is_empty() {
        config.preferred.key = algos.into();
    }
    config
}

impl RealForwarder {
    fn log(&self, message: String) {
        libevents::emit(self.sink.as_ref(), LibraryEvent::log(SSHTUNNEL_LOGGER, LogLevel::Error, message));
    }

    fn runtime(st: &mut State) -> Result<Arc<RtThread>, GatewayError> {
        if let Some(rt) = &st.rt {
            return Ok(Arc::clone(rt));
        }
        let rt = Arc::new(RtThread::start("cpact-tunnel").map_err(|e| GatewayError::Failed(e.to_string()))?);
        st.rt = Some(Arc::clone(&rt));
        Ok(rt)
    }

    /// `_connect_to_gateway` (password path; sshtunnel.py:1403).
    fn connect_to_gateway(&self, st: &mut State) -> Result<(), GatewayError> {
        let Some(password) = self.params.ssh_password.as_deref().filter(|p| !p.is_empty()) else {
            self.log("Could not open connection to gateway".to_owned());
            return Ok(());
        };
        let rt = Self::runtime(st)?;
        let (host, port) = &self.params.ssh_address_or_host;
        // paramiko.Transport((host, port)).
        let addrs = getaddrinfo(host, *port).map_err(|_| GatewayError::Unresolved)?;
        let mut reason = "No suitable address family".to_owned();
        let mut sock: Option<TcpStream> = None;
        for addr in &addrs {
            match tcp_connect(addr, None) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => reason = e.to_string(),
            }
        }
        let sock = sock.ok_or_else(|| GatewayError::Failed(format!("Unable to connect to {host}: {reason}")))?;
        // transport.connect(hostkey=..., username=..., password=...).
        let config = tunnel_config(self.params.ssh_host_key.as_ref(), self.params.set_keepalive);
        let (transport, server_key) = match negotiate(&rt, sock, config, Some(BANNER_TIMEOUT), self.sink.clone()) {
            Ok(t) => t,
            Err(NegotiateError::Timeout) => {
                let msg = "Error reading SSH protocol banner".to_owned();
                libevents::emit(
                    self.sink.as_ref(),
                    LibraryEvent::log(PARAMIKO_TRANSPORT_LOGGER, LogLevel::Error, format!("Exception (client): {msg}")),
                );
                return Err(GatewayError::Failed(msg));
            }
            Err(NegotiateError::Ssh(msg) | NegotiateError::Banner { message: msg, .. }) => {
                return Err(GatewayError::Failed(msg));
            }
        };
        st.transport = Some(Arc::clone(&transport));
        if let Some(expected) = &self.params.ssh_host_key
            && (server_key.get_name() != expected.get_name() || server_key.asbytes() != expected.asbytes())
        {
            return Err(GatewayError::Failed("Bad host key from server".to_owned()));
        }
        match transport.auth_password(&self.params.ssh_username, password) {
            Ok(()) => Ok(()),
            Err(e) if e.is_authentication_exception() => {
                // `except paramiko.AuthenticationException: self._stop_transport()`.
                transport.close();
                self.log("Could not open connection to gateway".to_owned());
                Ok(())
            }
            Err(e) => Err(GatewayError::Failed(e.to_string())),
        }
    }

    /// `_make_ssh_forward_server`: bind `(local_host, local_port)` (AF_INET).
    fn bind(&self) -> Option<TcpListener> {
        let (host, port) = &self.params.local_bind_address;
        let addr = (host.as_str(), *port).to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)?;
        TcpListener::bind(addr).ok()
    }
}

/// Python's repr of an `(ip, port)` tuple.
fn tuple_repr(host: &str, port: u16) -> String {
    format!("({}, {port})", str_repr(host))
}

struct HandlerCtx {
    transport: Arc<RealTransport>,
    remote: (String, u16),
    sink: Option<Arc<dyn LibrarySink>>,
}

/// `_ForwardHandler.handle` for one accepted connection.
fn handle(ctx: &HandlerCtx, sock: TcpStream, peer: SocketAddr) {
    let src = peer.ip().to_string();
    let timeout = secs(TUNNEL_TIMEOUT_SECS).unwrap_or(Duration::from_secs(10));
    match ctx.transport.open_direct_tcpip((&ctx.remote.0, ctx.remote.1), (&src, peer.port()), timeout) {
        Ok(chan) => {
            if sock.set_nonblocking(true).is_err() {
                return;
            }
            ctx.transport.runtime().spawn(async move {
                if let Ok(mut tcp) = tokio::net::TcpStream::from_std(sock) {
                    let mut stream = chan.into_stream();
                    let _ignored = tokio::io::copy_bidirectional(&mut tcp, &mut stream).await;
                }
            });
        }
        Err(e) => {
            // HandlerSSHTunnelForwarderError(exc_msg) → _ForwardServer.handle_error, then
            // socketserver's shutdown_request: `request.shutdown(SHUT_WR)` + `close()`
            // (the client sees an orderly EOF rather than a reset).
            let kind = if e.is_ssh_exception() { "ssh " } else { "" };
            let local = sock.local_addr().map(|a| tuple_repr(&a.ip().to_string(), a.port())).unwrap_or_default();
            libevents::emit(
                ctx.sink.as_ref(),
                LibraryEvent::log(
                    SSHTUNNEL_LOGGER,
                    LogLevel::Error,
                    format!(
                        "Could not establish connection from local {local} to remote {} side of the tunnel: open new channel {kind}error: {e}",
                        tuple_repr(&ctx.remote.0, ctx.remote.1)
                    ),
                ),
            );
            let _ignored = sock.shutdown(std::net::Shutdown::Write);
        }
    }
}

fn serve(listener: TcpListener, stop: &AtomicBool, ctx: &Arc<HandlerCtx>) {
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((sock, peer)) => {
                if sock.set_nonblocking(false).is_err() {
                    continue;
                }
                let ctx = Arc::clone(ctx);
                let _detached = std::thread::Builder::new()
                    .name("cpact-tunnel-conn".to_owned())
                    .spawn(move || handle(&ctx, sock, peer));
            }
            // CATCH-ALL: WouldBlock (nothing pending) or a transient accept error.
            Err(_) => std::thread::sleep(POLL_INTERVAL),
        }
    }
}

impl TunnelForwarder for RealForwarder {
    fn start(&self) -> Result<(), TunnelError> {
        let mut st = lock(&self.state);
        if st.alive {
            // `self.logger.warning('Already started!')` (below the handler level).
            return Ok(());
        }
        // _create_tunnels.
        let mut make_servers = true;
        if !st.active() {
            let (host, port) = self.params.ssh_address_or_host.clone();
            match self.connect_to_gateway(&mut st) {
                Ok(()) => {}
                Err(GatewayError::Unresolved) => {
                    self.log(format!("Could not resolve IP address for {host}, aborting!"));
                    make_servers = false;
                }
                Err(GatewayError::Failed(reason)) => {
                    self.log(format!("Could not connect to gateway {host}:{port} : {reason}"));
                    make_servers = false;
                }
            }
        }
        if make_servers && st.server.is_none() {
            match self.bind() {
                Some(listener) => {
                    let local = listener.local_addr().unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)));
                    st.server = Some(Server { local, listener: Some(listener), stop: Arc::new(AtomicBool::new(false)), thread: None });
                }
                None => self.log(format!(
                    "Problem setting SSH Forwarder up: Couldn't open tunnel {} <> {} might be in use or destination not reachable",
                    address_to_str(&self.params.local_bind_address),
                    address_to_str(&self.params.remote_bind_address)
                )),
            }
        }
        if !st.active() {
            return Err(TunnelError::not_established());
        }
        let transport = st.transport.clone();
        if let (Some(srv), Some(transport)) = (st.server.as_mut(), transport)
            && let Some(listener) = srv.listener.take()
        {
            let ctx = Arc::new(HandlerCtx {
                transport,
                remote: self.params.remote_bind_address.clone(),
                sink: self.sink.clone(),
            });
            let stop = Arc::clone(&srv.stop);
            srv.thread = std::thread::Builder::new()
                .name(format!("Srv-{}", srv.local.port()))
                .spawn(move || serve(listener, &stop, &ctx))
                .ok();
        }
        st.alive = st.server.is_some();
        if st.alive { Ok(()) } else { Err(TunnelError::tunnels_failed()) }
    }

    fn stop(&self) {
        let mut st = lock(&self.state);
        if let Some(mut srv) = st.server.take() {
            srv.stop.store(true, Ordering::SeqCst);
            if let Some(t) = srv.thread.take() {
                let _ignored = t.join();
            }
        }
        st.alive = false;
        if let Some(t) = &st.transport
            && t.is_active()
        {
            t.close();
        }
    }

    fn is_active(&self) -> bool {
        lock(&self.state).active()
    }

    fn local_bind_port(&self) -> Result<u16, TunnelError> {
        let st = lock(&self.state);
        check_started(st.active(), st.alive, st.server.is_some(), "local_bind_ports")?;
        Ok(st.server.as_ref().map_or(0, |s| s.local.port()))
    }

    fn local_bind_host(&self) -> Result<String, TunnelError> {
        let st = lock(&self.state);
        check_started(st.active(), st.alive, st.server.is_some(), "local_bind_hosts")?;
        Ok(st.server.as_ref().map(|s| s.local.ip().to_string()).unwrap_or_default())
    }
}

impl Drop for RealForwarder {
    /// Stop serving when the forwarder is gone (Python's daemon threads die with the
    /// process; CPACT always calls `stop()` first).
    fn drop(&mut self) {
        let st = lock(&self.state);
        if let Some(srv) = &st.server {
            srv.stop.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libevents::CollectingSink;
    use crate::ssh::testserver::{TestServer, host_key_for_seed, pkey_of};
    use std::io::{Read, Write};

    fn echo_server() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                std::thread::spawn(move || {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = s.read(&mut buf) {
                        if n == 0 || s.write_all(&buf[..n]).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    fn dead_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    fn params(server: &TestServer, password: &str, key: PKey, local: (&str, u16), remote_port: u16) -> ForwarderParams {
        ForwarderParams {
            ssh_address_or_host: ("127.0.0.1".into(), server.port()),
            ssh_host_key: Some(key),
            ssh_username: "root".into(),
            ssh_password: Some(password.into()),
            local_bind_address: (local.0.into(), local.1),
            remote_bind_address: ("127.0.0.1".into(), remote_port),
            set_keepalive: 30.0,
        }
    }

    fn wait_for_log(sink: &CollectingSink, needle: &str) -> Vec<LibraryEvent> {
        let mut all = Vec::new();
        for _ in 0..100 {
            all.extend(sink.take());
            if all.iter().any(|e| matches!(e, LibraryEvent::Log { message, .. } if message.contains(needle))) {
                return all;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("log {needle:?} never arrived: {all:?}");
    }

    #[test]
    fn forwards_bytes_and_stops() {
        let server = TestServer::start("pw");
        let echo = echo_server();
        let api = RealTunnelApi::new();
        let f = api.forwarder(&params(&server, "pw", server.host_key.clone(), ("localhost", 0), echo)).unwrap();
        assert!(!f.is_active());
        f.start().unwrap();
        f.start().unwrap(); // already started: no-op
        assert!(f.is_active());
        assert_eq!(f.local_bind_host().unwrap(), "127.0.0.1");
        let port = f.local_bind_port().unwrap();
        for msg in [b"ping".as_slice(), b"second connection"] {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            c.write_all(msg).unwrap();
            let mut got = vec![0u8; msg.len()];
            c.read_exact(&mut got).unwrap();
            assert_eq!(got, msg);
        }
        f.stop();
        assert!(!f.is_active());
        assert_eq!(f.local_bind_port().unwrap_err().to_string(), "Server is not started. Please .start() first!");
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "listener must be closed by stop()");
    }

    #[test]
    fn gateway_failures_log_and_raise_like_sshtunnel() {
        let server = TestServer::start("pw");
        let sink = Arc::new(CollectingSink::new());
        let api = RealTunnelApi::with_sink(sink.clone());

        // Expected key of another host: transport stays up, no tunnel.
        let other = pkey_of(&host_key_for_seed(9));
        api.create_logger();
        let f = api.forwarder(&params(&server, "pw", other, ("127.0.0.1", 0), 22)).unwrap();
        assert_eq!(f.start().unwrap_err(), TunnelError::tunnels_failed());
        assert!(f.is_active());
        let events = sink.take();
        assert_eq!(events.first(), Some(&LibraryEvent::SshtunnelLoggerInstalled));
        assert_eq!(
            events.get(1),
            Some(&LibraryEvent::log(
                SSHTUNNEL_LOGGER,
                LogLevel::Error,
                format!("Could not connect to gateway 127.0.0.1:{} : Bad host key from server", server.port())
            ))
        );
        f.stop();
        assert!(!f.is_active());

        // Wrong password.
        let f = api.forwarder(&params(&server, "bad", server.host_key.clone(), ("127.0.0.1", 0), 22)).unwrap();
        assert_eq!(f.start().unwrap_err(), TunnelError::not_established());
        assert!(sink.take().contains(&LibraryEvent::log(SSHTUNNEL_LOGGER, LogLevel::Error, "Could not open connection to gateway")));
        f.stop();

        // Gateway port closed (oracle text on Windows).
        let dead = dead_port();
        let mut p = params(&server, "pw", server.host_key.clone(), ("127.0.0.1", 0), 22);
        p.ssh_address_or_host.1 = dead;
        api.create_logger();
        let f = api.forwarder(&p).unwrap();
        assert_eq!(f.start().unwrap_err().to_string(), "Could not establish session to SSH gateway");
        let events = sink.take();
        let LibraryEvent::Log { message, .. } = events.get(1).unwrap() else { panic!("{events:?}") };
        let prefix = format!("Could not connect to gateway 127.0.0.1:{dead} : Unable to connect to 127.0.0.1: ");
        assert!(message.starts_with(&prefix), "{message}");
        if cfg!(windows) {
            assert_eq!(
                message.strip_prefix(&prefix).unwrap(),
                "[WinError 10061] No connection could be made because the target machine actively refused it"
            );
        }

        // Unresolvable gateway.
        p.ssh_address_or_host.0 = "nonexistent.invalid".into();
        let f = api.forwarder(&p).unwrap();
        assert_eq!(f.start().unwrap_err().to_string(), "Could not establish session to SSH gateway");
        assert!(sink.take().contains(&LibraryEvent::log(
            SSHTUNNEL_LOGGER,
            LogLevel::Error,
            "Could not resolve IP address for nonexistent.invalid, aborting!"
        )));
    }

    #[test]
    fn unreachable_target_is_logged_per_connection() {
        let server = TestServer::start("pw");
        let sink = Arc::new(CollectingSink::new());
        let api = RealTunnelApi::with_sink(sink.clone());
        let dead = dead_port();
        let f = api.forwarder(&params(&server, "pw", server.host_key.clone(), ("127.0.0.1", 0), dead)).unwrap();
        f.start().unwrap();
        let port = f.local_bind_port().unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        // The client has already sent data the handler never reads (a banner, a
        // request): socketserver's shutdown_request still ends with an orderly EOF.
        c.write_all(b"SSH-2.0-client\r\n").unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(c.read(&mut buf).unwrap(), 0);
        let events = wait_for_log(&sink, "side of the tunnel");
        let expected = format!(
            "Could not establish connection from local ('127.0.0.1', {port}) to remote ('127.0.0.1', {dead}) side of the tunnel: open new channel ssh error: ChannelException(2, 'Connect failed')"
        );
        let handler_error = LibraryEvent::log(SSHTUNNEL_LOGGER, LogLevel::Error, expected.as_str());
        assert!(events.contains(&handler_error), "{events:?}");
        // paramiko's transport logs the failure first ("Secsh channel 0 open FAILED: <server
        // description>: Connect failed").
        let secsh = events.iter().position(|e| {
            matches!(e, LibraryEvent::Log { logger, message, .. } if logger == PARAMIKO_TRANSPORT_LOGGER
                && message.starts_with("Secsh channel 0 open FAILED: ") && message.ends_with(": Connect failed"))
        });
        let handler = events.iter().position(|e| *e == handler_error);
        assert!(secsh.is_some() && secsh < handler, "{events:?}");
        f.stop();
    }

    #[test]
    fn busy_local_port_reports_couldnt_open_tunnel() {
        let server = TestServer::start("pw");
        let sink = Arc::new(CollectingSink::new());
        let api = RealTunnelApi::with_sink(sink.clone());
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = busy.local_addr().unwrap().port();
        let f = api.forwarder(&params(&server, "pw", server.host_key.clone(), ("127.0.0.1", port), 22)).unwrap();
        assert_eq!(f.start().unwrap_err(), TunnelError::tunnels_failed());
        assert!(sink.take().contains(&LibraryEvent::log(
            SSHTUNNEL_LOGGER,
            LogLevel::Error,
            format!(
                "Problem setting SSH Forwarder up: Couldn't open tunnel 127.0.0.1:{port} <> 127.0.0.1:22 might be in use or destination not reachable"
            )
        )));
        f.stop();
    }
}
