// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! In-process SSH server for the real-impl tests (no network access needed).
//!
//! Password auth (`root` / the given password), Ed25519 host key from a fixed seed,
//! session channels with a tiny command set, a PTY shell that echoes `ok`, an
//! in-memory SFTP subsystem and `direct-tcpip` forwarding (for sshtunnel tests).
//!
//! Commands: `echo <text>` (stdout + exit 0), `fail` (stderr `boom` + exit 3),
//! `sleep` (never answers), `reject` (the exec request is refused), `nostatus`
//! (output then close without an exit status).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use russh::keys::PrivateKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
use russh::{Channel, ChannelMsg, ChannelOpenFailure, MethodKind, MethodSet};
use russh_sftp::protocol::{Attrs, Data, FileAttributes, Handle, OpenFlags, Status, StatusCode, Version};

use super::PKey;
use crate::rt::RtThread;

pub(crate) type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

pub(crate) struct TestServer {
    pub addr: SocketAddr,
    pub host_key: PKey,
    pub files: Files,
    /// Commands received by exec requests, in order.
    pub execs: Arc<Mutex<Vec<String>>>,
    _rt: RtThread,
}

pub(crate) fn host_key_for_seed(seed: u8) -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]))
}

pub(crate) fn pkey_of(key: &PrivateKey) -> PKey {
    PKey::from_blob(&key.public_key().to_bytes().unwrap()).unwrap()
}

impl TestServer {
    pub fn start(password: &str) -> Self {
        Self::start_with_key(password, 7)
    }

    pub fn start_with_key(password: &str, seed: u8) -> Self {
        let rt = RtThread::start("test-sshd").unwrap();
        let key = host_key_for_seed(seed);
        let host_key = pkey_of(&key);
        let config = Arc::new(server::Config {
            keys: vec![key],
            auth_rejection_time: std::time::Duration::from_millis(10),
            inactivity_timeout: None,
            ..server::Config::default()
        });
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let addr = std_listener.local_addr().unwrap();
        let files: Files = Arc::default();
        let execs: Arc<Mutex<Vec<String>>> = Arc::default();
        let listener = rt.block_on(async { tokio::net::TcpListener::from_std(std_listener) }).unwrap();
        let (f2, e2, pw) = (Arc::clone(&files), Arc::clone(&execs), password.to_owned());
        rt.spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let handler = SrvHandler { password: pw.clone(), files: Arc::clone(&f2), execs: Arc::clone(&e2) };
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    if let Ok(session) = server::run_stream(config, sock, handler).await {
                        let _ = session.await;
                    }
                });
            }
        });
        Self { addr, host_key, files, execs, _rt: rt }
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }
}

struct SrvHandler {
    password: String,
    files: Files,
    execs: Arc<Mutex<Vec<String>>>,
}

impl server::Handler for SrvHandler {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == "root" && password == self.password {
            return Ok(Auth::Accept);
        }
        // OpenSSH keeps offering password after a failed attempt.
        let methods: &[MethodKind] = &[MethodKind::PublicKey, MethodKind::Password];
        Ok(Auth::Reject { proceed_with_methods: Some(MethodSet::from(methods)), partial_success: false })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        tokio::spawn(drive(channel, session.handle(), Arc::clone(&self.files), Arc::clone(&self.execs)));
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let port = u16::try_from(port_to_connect).unwrap_or(0);
        match tokio::net::TcpStream::connect((host_to_connect, port)).await {
            Ok(mut tcp) => {
                reply.accept().await;
                tokio::spawn(async move {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
                });
            }
            Err(_) => reply.reject(ChannelOpenFailure::ConnectFailed).await,
        }
        Ok(())
    }
}

async fn drive(mut ch: Channel<Msg>, h: server::Handle, files: Files, execs: Arc<Mutex<Vec<String>>>) {
    let id = ch.id();
    let mut shell = false;
    let mut pending = String::new();
    loop {
        match ch.wait().await {
            Some(ChannelMsg::RequestPty { .. }) => {
                let _ = h.channel_success(id).await;
            }
            Some(ChannelMsg::RequestShell { .. }) => {
                shell = true;
                let _ = h.channel_success(id).await;
                let _ = h.data(id, "Welcome\r\n$ ").await;
            }
            Some(ChannelMsg::Exec { command, .. }) => {
                let cmd = String::from_utf8_lossy(&command).into_owned();
                execs.lock().unwrap().push(cmd.clone());
                if cmd == "reject" {
                    let _ = h.channel_failure(id).await;
                    continue;
                }
                let _ = h.channel_success(id).await;
                if let Some(text) = cmd.strip_prefix("echo ") {
                    let _ = h.data(id, format!("{text}\n")).await;
                    let _ = h.exit_status_request(id, 0).await;
                } else if cmd == "fail" {
                    let _ = h.extended_data(id, 1, "boom\n").await;
                    let _ = h.exit_status_request(id, 3).await;
                } else if cmd == "nostatus" {
                    let _ = h.data(id, "partial").await;
                } else if cmd == "sleep" {
                    continue;
                } else {
                    let _ = h.exit_status_request(id, 127).await;
                }
                let _ = h.eof(id).await;
                let _ = h.close(id).await;
            }
            Some(ChannelMsg::RequestSubsystem { name, .. }) if name == "sftp" => {
                let _ = h.channel_success(id).await;
                let sftp = MemSftp { files, handles: HashMap::new(), next: 0 };
                russh_sftp::server::run(ch.into_stream(), sftp).await;
                return;
            }
            Some(ChannelMsg::RequestSubsystem { .. }) => {
                let _ = h.channel_failure(id).await;
            }
            Some(ChannelMsg::Data { data }) if shell => {
                pending.push_str(&String::from_utf8_lossy(&data));
                while let Some(pos) = pending.find('\n') {
                    let line: String = pending.drain(..=pos).collect();
                    let line = line.trim_end().to_owned();
                    if line == "exit" {
                        let _ = h.eof(id).await;
                        let _ = h.close(id).await;
                    } else {
                        let _ = h.data(id, format!("{line}\r\nok:{line}\r\n$ ")).await;
                    }
                }
            }
            None | Some(ChannelMsg::Close) => return,
            Some(_) => {}
        }
    }
}

/// In-memory SFTP file system.
struct MemSftp {
    files: Files,
    handles: HashMap<String, String>,
    next: u32,
}

impl MemSftp {
    fn path_of(&self, handle: &str) -> Result<String, StatusCode> {
        self.handles.get(handle).cloned().ok_or(StatusCode::Failure)
    }

    fn attrs(&self, id: u32, path: &str) -> Result<Attrs, StatusCode> {
        let files = self.files.lock().unwrap();
        let data = files.get(path).ok_or(StatusCode::NoSuchFile)?;
        let mut attrs = FileAttributes::empty();
        attrs.size = Some(u64::try_from(data.len()).unwrap());
        Ok(Attrs { id, attrs })
    }
}

fn ok_status(id: u32) -> Status {
    Status { id, status_code: StatusCode::Ok, error_message: "Ok".to_owned(), language_tag: "en-US".to_owned() }
}

impl russh_sftp::server::Handler for MemSftp {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _version: u32, _extensions: HashMap<String, String>) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        {
            let mut files = self.files.lock().unwrap();
            let exists = files.contains_key(&filename);
            if pflags.contains(OpenFlags::CREATE) {
                if pflags.contains(OpenFlags::TRUNCATE) || !exists {
                    files.insert(filename.clone(), Vec::new());
                }
            } else if !exists {
                return Err(StatusCode::NoSuchFile);
            }
        }
        self.next = self.next.saturating_add(1);
        let handle = self.next.to_string();
        self.handles.insert(handle.clone(), filename);
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        self.handles.remove(&handle);
        Ok(ok_status(id))
    }

    async fn read(&mut self, id: u32, handle: String, offset: u64, len: u32) -> Result<Data, Self::Error> {
        let path = self.path_of(&handle)?;
        let files = self.files.lock().unwrap();
        let data = files.get(&path).ok_or(StatusCode::NoSuchFile)?;
        let start = usize::try_from(offset).unwrap();
        if start >= data.len() {
            return Err(StatusCode::Eof);
        }
        let end = data.len().min(start.saturating_add(usize::try_from(len).unwrap()));
        Ok(Data { id, data: data[start..end].to_vec() })
    }

    async fn write(&mut self, id: u32, handle: String, offset: u64, data: Vec<u8>) -> Result<Status, Self::Error> {
        let path = self.path_of(&handle)?;
        let mut files = self.files.lock().unwrap();
        let file = files.entry(path).or_default();
        let start = usize::try_from(offset).unwrap();
        let end = start.saturating_add(data.len());
        if file.len() < end {
            file.resize(end, 0);
        }
        file[start..end].copy_from_slice(&data);
        Ok(ok_status(id))
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        self.attrs(id, &path)
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        self.attrs(id, &path)
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        let path = self.path_of(&handle)?;
        self.attrs(id, &path)
    }
}
