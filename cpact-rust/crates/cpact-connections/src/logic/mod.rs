// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Phase 3 LOGIC: the CPACT connection classes, translated on top of the Phase 2b
//! boundary traits.
//!
//! One Rust module per Python module (same name), except `tunnel_connection.py`, whose two
//! classes are split by base class:
//!
//! | Python | Rust |
//! |---|---|
//! | `cpact/system_connections/base_connection.py` | [`base_connection`] (`ConnectionInterface` trait) |
//! | `cpact/system_connections/constants.py` | [`constants`] |
//! | `cpact/system_connections/retry.py` | [`retry`] |
//! | `cpact/system_connections/connection_config.py` | [`connection_config`] |
//! | `cpact/system_connections/local_connection.py` | [`local_connection`] |
//! | `cpact/system_connections/ssh_client.py` | [`ssh_client`] |
//! | `cpact/system_connections/privilege.py` | [`privilege`] |
//! | `cpact/system_connections/ssh_tasks.py` | [`ssh_tasks`] |
//! | `cpact/system_connections/ssh_connection.py` | [`ssh_connection`] |
//! | `cpact/system_connections/tunnel_connection.py` (`TunnelConnection`) | [`tunnel_connection`] |
//! | `cpact/system_connections/tunnel_connection.py` (`TunneledRedfishConnection`) | [`tunneled_redfish_connection`] |
//! | `cpact/system_connections/redfish_connection.py` | [`redfish_connection`] (`ServerHostnameAdapter` is the `http` boundary's) |
//! | `cpact/system_connections/connection_factory.py` | [`connection_factory`] |
//! | `cpact/system_connections/connection_discovery.py` | [`connection_discovery`] |
//! | `cpact/utils/docker_executor.py` | [`docker_executor`] |
//!
//! Support modules (no CPACT counterpart): [`sys_api`] (the injected
//! [`sys_api::Boundaries`] bundle plus `time`/`uuid`/`threading`/`queue` primitives),
//! [`pylib_output`] (routes [`crate::libevents`] through `py_logging` the way sshtunnel's
//! `create_logger` and `warnings` do), [`shlex`] (CPython `shlex.split`/`shlex.quote`).
//! Python's `int()`/`float()`/`str()` and `os`/`shutil`/`tempfile` come from
//! `cpact_pyshim` (`py_ops`, `py_builtins`, `py_fmt`, `py_os`, `py_shutil`, `py_tempfile`).
//!
//! Every connection class takes its boundaries by injection ([`sys_api::Boundaries`]);
//! [`connection_factory::ConnectionFactory`] wires [`sys_api::Boundaries::real`] by default.

pub mod base_connection;
pub mod connection_config;
pub mod connection_discovery;
pub mod connection_factory;
pub mod constants;
pub mod docker_executor;
pub mod local_connection;
pub mod privilege;
pub mod pylib_output;
pub mod redfish_connection;
pub mod retry;
pub mod shlex;
pub mod ssh_client;
pub mod ssh_connection;
pub mod ssh_tasks;
pub mod sys_api;
pub mod tunnel_connection;
pub mod tunneled_redfish_connection;
