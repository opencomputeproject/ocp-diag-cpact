// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! BOUNDARY crate. Python sources: `cpact/system_connections/*` and
//! `cpact/utils/docker_executor.py`.
//!
//! Phase 2b (effect boundaries): every third-party surface the connection classes call
//! sits behind a synchronous trait that mirrors exactly the subset of the Python library
//! API CPACT uses, with a real impl, a scripted multi-step mock and a record/replay impl:
//!
//! | Module | Python library | Real impl |
//! |---|---|---|
//! | [`process`] | `subprocess`, `os.getpgid/getpgrp/killpg` | `std::process` |
//! | [`ssh`] | `paramiko` (`SSHClient`, `Transport`, `Channel`, `SFTPClient`, `HostKeys`) | `russh` + `russh-sftp` |
//! | [`tunnel`] | `sshtunnel.SSHTunnelForwarder` | `russh` direct-tcpip |
//! | [`http`] | `requests` (`Session`, `HTTPAdapter` mount, `Response`) | `ureq` + own rustls connector |
//! | [`docker`] | `docker` SDK (`from_env`, `containers.list`, `stop`, `remove`) | `bollard` |
//!
//! Async runtimes stay private to the real `russh`/`bollard` impls ([`rt`],
//! architecture-patterns.md §18). Output the Python libraries print themselves
//! (sshtunnel/paramiko log records, urllib3 warnings) is reported through
//! [`libevents`]. The connection classes themselves (LOGIC) are translated in Phase 3
//! on top of these traits. Call-site table and fidelity gaps:
//! `translation/boundaries.md`.
//!
//! Phase 2b status: complete. Every boundary has its trait, real impl, scripted mock
//! and record/replay impl (captures via [`capture`]). Real impls are tested offline
//! against in-process servers (SSH/SFTP/direct-tcpip, HTTP/HTTPS, a fake Docker
//! daemon); behaviour against lab equipment is UNVERIFIED until lab captures exist.

pub mod b64;
pub mod capture;
pub mod console;
pub mod docker;
pub mod http;
pub mod libevents;
pub mod logic;
pub mod process;
pub mod pyerr;
pub mod reparse;
pub mod rt;
pub mod ssh;
pub mod tunnel;
