// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/connection_discovery.py`
//! (`ConnectionDiscovery`).
//!
//! Port notes:
//! * Results are the Python dicts ([`PyDict`], key order kept); `print()` goes through
//!   `py_sys` (D1: a redirected stdout encodes with the ANSI code page and raises
//!   `UnicodeEncodeError` for the emoji, as Python does), so the printing methods return
//!   `Result`.
//! * `time.time()` is the factory boundaries' [`super::sys_api::SysApi::time`].
//! * `self.config = factory.config` aliases the factory's config in Python; here it is a
//!   copy taken at construction (the factory does not change it during discovery). It
//!   is any JSON value: `self.config.get("Connection", {})` raises `AttributeError` for a
//!   non-dict, as in Python.

use std::io::Write as _;
use std::sync::Arc;

use cpact_pyshim::py_exception::{OsApi, PyException};
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_ops::{dict_get, format_fixed_value, py_contains, py_iter};
use cpact_pyshim::py_str;
use cpact_pyshim::py_sys;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};

use super::base_connection::{ConnectionInterface, ExecKwargs, ExecResult};
use super::connection_config::py_lower;
use super::connection_factory::ConnectionFactory;
use super::constants::{num_value, opt_str_value};
use crate::process::PyNum;

fn s(v: &str) -> PyValue {
    PyValue::Str(v.to_owned())
}

fn dict(items: Vec<(&str, PyValue)>) -> PyDict {
    items.into_iter().map(|(k, v)| (PyKey::str(k), v)).collect()
}

fn get<'a>(d: &'a PyDict, key: &str) -> Option<&'a PyValue> {
    d.get(&StrKey(key))
}

/// `d[key]` (`KeyError` when missing).
fn item<'a>(d: &'a PyDict, key: &str) -> Result<&'a PyValue, PyException> {
    get(d, key).ok_or_else(|| PyException::builtin("KeyError", py_fmt::str_repr(key)))
}

fn print(text: &str) -> Result<(), PyException> {
    py_sys::print(&[text]).map_err(PyException::from)
}

/// `str.lower()` of a value that must be a `str`.
fn lower_of(v: &PyValue) -> Result<String, PyException> {
    match v {
        PyValue::Str(x) => Ok(py_lower(x)),
        // CATCH-ALL: `.lower()` exists on `str` only.
        other => Err(PyException::builtin("AttributeError", format!("'{}' object has no attribute 'lower'", other.tp_name()))),
    }
}

/// `x[:n]` for a value that must be a `str`.
fn str_prefix(v: &PyValue, n: usize) -> Result<String, PyException> {
    match v {
        PyValue::Str(x) => Ok(py_str::prefix(x, n).to_owned()),
        // CATCH-ALL: slicing other types is not reached with discovery's own dicts.
        other => Err(PyException::builtin("TypeError", format!("'{}' object is not subscriptable", other.tp_name()))),
    }
}

/// `class ConnectionDiscovery`. Python reference: cpact/system_connections/connection_discovery.py:42
pub struct ConnectionDiscovery {
    factory: Arc<ConnectionFactory>,
    /// `self.config = factory.config` (any JSON value; normally a dict).
    config: PyValue,
}

impl std::fmt::Debug for ConnectionDiscovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionDiscovery").finish_non_exhaustive()
    }
}

impl ConnectionDiscovery {
    /// `ConnectionDiscovery(factory)`. Python reference: cpact/system_connections/connection_discovery.py:45
    #[must_use]
    pub fn new(factory: Arc<ConnectionFactory>) -> Self {
        let config = factory.config();
        Self { factory, config }
    }

    /// `discover_all_connections()`. Python reference: cpact/system_connections/connection_discovery.py:54
    ///
    /// # Errors
    /// `AttributeError`/`TypeError` for malformed `Connection` sections.
    pub fn discover_all_connections(&self) -> Result<PyDict, PyException> {
        let mut discovered: Vec<PyValue> = Vec::new();

        // self.config.get("Connection", {}): `AttributeError` for a non-dict config.
        let connection_config = dict_get(&self.config, "Connection")?.cloned().unwrap_or_else(|| PyValue::Dict(PyDict::new()));
        let empty = PyDict::new();
        let config = self.config.as_dict().unwrap_or(&empty);
        let available_connections =
            dict_get(&connection_config, "connections")?.cloned().unwrap_or_else(|| PyValue::List(Vec::new()));
        // Copy: appending "local" must not mutate the caller's config.
        let types_raw = dict_get(&connection_config, "connection_types")?.cloned().unwrap_or(PyValue::List(Vec::new()));
        let mut available_types = if types_raw.is_truthy() { py_iter(&types_raw)? } else { Vec::new() };

        // Also add 'local' type as it's always available.
        if !available_types.iter().any(|t| t == &s("local")) {
            available_types.push(s("local"));
        }

        for connection_name in py_iter(&available_connections)? {
            let key = cpact_pyshim::py_builtins::hash_key(&connection_name)
                .map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?;
            let Some(conn_config) = config.get(&key) else { continue };
            for conn_type in &available_types {
                if self.is_valid_combination(&connection_name, conn_type, conn_config)? {
                    let description = self.get_connection_description(&connection_name, conn_type, conn_config)?;
                    discovered.push(PyValue::Dict(dict(vec![
                        ("connection_name", connection_name.clone()),
                        ("connection_type", conn_type.clone()),
                        ("config_available", PyValue::Bool(true)),
                        ("description", s(&description)),
                    ])));
                }
            }
        }

        Ok(dict(vec![
            ("total_combinations", PyValue::Int(i64::try_from(discovered.len()).unwrap_or(i64::MAX))),
            ("connections", PyValue::List(discovered)),
            ("available_connection_names", available_connections),
            ("available_connection_types", PyValue::List(available_types)),
        ]))
    }

    /// `_is_valid_combination(connection_name, conn_type, conn_config)`.
    /// Python reference: cpact/system_connections/connection_discovery.py:96
    ///
    /// # Errors
    /// `AttributeError` (non-`str` name), `TypeError` (`in` on a scalar section).
    pub fn is_valid_combination(&self, connection_name: &PyValue, conn_type: &PyValue, conn_config: &PyValue) -> Result<bool, PyException> {
        // Local connections are always valid.
        if conn_type == &s("local") {
            return Ok(true);
        }
        let indicators: &[&str] = if conn_type == &s("ssh") {
            &["_host", "_ssh_port", "_username"]
        } else if conn_type == &s("redfish") {
            &["_host", "_redfish_port"]
        } else {
            return Ok(false);
        };
        let lname = lower_of(connection_name)?;
        let names: Vec<String> = indicators.iter().map(|suffix| format!("{lname}{suffix}")).collect();
        for indicator in names {
            if contains(conn_config, &indicator)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `_get_connection_description(connection_name, conn_type, conn_config)`.
    /// Python reference: cpact/system_connections/connection_discovery.py:124
    ///
    /// # Errors
    /// `AttributeError` for a non-dict section or non-`str` name/type.
    pub fn get_connection_description(
        &self,
        connection_name: &PyValue,
        conn_type: &PyValue,
        conn_config: &PyValue,
    ) -> Result<String, PyException> {
        if conn_type == &s("local") {
            return Ok(format!("Local system commands via {}", py_fmt::str(connection_name)));
        }
        let lname = lower_of(connection_name)?;
        let host = dict_get(conn_config, &format!("{lname}_host"))?.cloned().unwrap_or_else(|| s("unknown"));
        let tunnel_info = |cfg: &PyValue| -> Result<&'static str, PyException> {
            if connection_name == &s("NodeManager") && dict_get(cfg, "nodemanager_tunnel")?.is_some_and(PyValue::is_truthy) {
                Ok(" (via SSH tunnel)")
            } else {
                Ok("")
            }
        };
        if conn_type == &s("ssh") {
            let port = dict_get(conn_config, &format!("{lname}_ssh_port"))?.cloned().unwrap_or(PyValue::Int(22));
            let tunnel = tunnel_info(conn_config)?;
            return Ok(format!("SSH to {}:{}{tunnel}", py_fmt::str(&host), py_fmt::str(&port)));
        } else if conn_type == &s("redfish") {
            let port = dict_get(conn_config, &format!("{lname}_redfish_port"))?.cloned().unwrap_or(PyValue::Int(443));
            let tunnel = tunnel_info(conn_config)?;
            return Ok(format!("Redfish API to {}:{}{tunnel}", py_fmt::str(&host), py_fmt::str(&port)));
        }
        let upper = match conn_type {
            PyValue::Str(t) => cpact_pyshim::py_str::upper(t),
            // CATCH-ALL: `.upper()` exists on `str` only.
            other => {
                return Err(PyException::builtin("AttributeError", format!("'{}' object has no attribute 'upper'", other.tp_name())));
            }
        };
        Ok(format!("{upper} connection to {}", py_fmt::str(connection_name)))
    }

    /// `test_all_connections(timeout=10)`. Python reference: cpact/system_connections/connection_discovery.py:157
    ///
    /// # Errors
    /// `print()` failures (D1) and discovery errors.
    pub fn test_all_connections(&self, timeout: PyNum) -> Result<Vec<PyDict>, PyException> {
        let discovery_result = self.discover_all_connections()?;
        let mut test_results = Vec::new();
        let total = py_fmt::str(item(&discovery_result, "total_combinations")?);

        print(&format!("Testing {total} connection combinations..."))?;

        let connections = item(&discovery_result, "connections")?.as_list().map(<[PyValue]>::to_vec).unwrap_or_default();
        for (i, conn_info) in connections.iter().enumerate() {
            let Some(conn_info) = conn_info.as_dict() else { continue };
            let connection_name = item(conn_info, "connection_name")?;
            let connection_type = item(conn_info, "connection_type")?;
            print(&format!(
                "Testing {}/{total}: {} ({})",
                i.saturating_add(1),
                py_fmt::str(connection_name),
                py_fmt::str(connection_type)
            ))?;
            let description = py_fmt::str(item(conn_info, "description")?);
            let test_result = self.test_single_connection(connection_name, connection_type, &description, timeout)?;
            test_results.push(test_result);
        }
        Ok(test_results)
    }

    /// `_test_single_connection(connection_name, connection_type, description, timeout)`.
    /// Python reference: cpact/system_connections/connection_discovery.py:183
    ///
    /// # Errors
    /// Only a failing `print()` in the `finally` block (the warning line).
    pub fn test_single_connection(
        &self,
        connection_name: &PyValue,
        connection_type: &PyValue,
        description: &str,
        timeout: PyNum,
    ) -> Result<PyDict, PyException> {
        let sys = ConnectionFactory::default_boundaries().sys;
        let start_time = sys.time();
        let mut connection: Option<Arc<dyn ConnectionInterface>> = None;

        let base = |status: &str, error: PyValue, connect: PyValue, command: PyValue, total: f64, details: String| {
            dict(vec![
                ("connection_name", connection_name.clone()),
                ("connection_type", connection_type.clone()),
                ("description", s(description)),
                ("status", s(status)),
                ("error", error),
                ("connect_time", connect),
                ("command_time", command),
                ("total_time", PyValue::Float(total)),
                ("details", s(&details)),
            ])
        };

        let mut body = || -> Result<PyDict, PyException> {
            let (name, ctype) = match (connection_name, connection_type) {
                (PyValue::Str(n), PyValue::Str(t)) => (n.as_str(), t.as_str()),
                // CATCH-ALL: `_resolve_type_key` calls `connection_type.lower()` first, then
                // `connection_name.lower()`.
                (n, t) => {
                    let culprit = if matches!(t, PyValue::Str(_)) { n } else { t };
                    return Err(PyException::builtin(
                        "AttributeError",
                        format!("'{}' object has no attribute 'lower'", culprit.tp_name()),
                    ));
                }
            };
            // Create connection
            let conn = self.factory.create_connection(name, ctype)?;
            connection = Some(Arc::clone(&conn));

            // Test connection
            let connect_success = conn.connect()?;
            let connect_time = sys.time() - start_time;
            if !connect_success.unwrap_or(false) {
                return Ok(base(
                    "FAILED",
                    s("Connection failed"),
                    PyValue::Float(connect_time),
                    PyValue::None,
                    connect_time,
                    "Unable to establish connection".to_owned(),
                ));
            }

            // Test command execution
            let cmd_start_time = sys.time();
            let command_result = self.execute_test_command(conn.as_ref(), ctype, timeout);
            let command_time = sys.time() - cmd_start_time;
            let total_time = sys.time() - start_time;

            if get(&command_result, "success").is_some_and(PyValue::is_truthy) {
                let output = get(&command_result, "output").cloned().unwrap_or_else(|| s(""));
                Ok(base(
                    "SUCCESS",
                    PyValue::None,
                    PyValue::Float(connect_time),
                    PyValue::Float(command_time),
                    total_time,
                    format!("Command output: {}...", str_prefix(&output, 50)?),
                ))
            } else {
                let error = get(&command_result, "error").cloned().unwrap_or_else(|| s("Command execution failed"));
                Ok(base(
                    "PARTIAL",
                    error,
                    PyValue::Float(connect_time),
                    PyValue::Float(command_time),
                    total_time,
                    "Connection successful but command failed".to_owned(),
                ))
            }
        };
        let outcome = body();
        let result = match outcome {
            Ok(r) => r,
            Err(e) => {
                let total_time = sys.time() - start_time;
                base(
                    "ERROR",
                    s(&e.message),
                    PyValue::None,
                    PyValue::None,
                    total_time,
                    format!("Exception during testing: {}", e.type_name()),
                )
            }
        };
        // finally: always release the connection, including when the test raised.
        if let Some(conn) = connection
            && let Err(e) = conn.disconnect()
        {
            print(&format!(
                "Warning: failed to disconnect {} ({}): {}",
                py_fmt::str(connection_name),
                py_fmt::str(connection_type),
                e.message
            ))?;
        }
        Ok(result)
    }

    /// `_normalize_result(result)`: a TaskResult (SSH/Local) or dict (Redfish) as
    /// `{success, stdout, stderr, error[, status_code]}`.
    /// Python reference: cpact/system_connections/connection_discovery.py:269
    #[must_use]
    pub fn normalize_result(result: &ExecResult) -> PyDict {
        match result {
            ExecResult::None => dict(vec![
                ("success", PyValue::Bool(false)),
                ("stdout", s("")),
                ("stderr", s("")),
                ("error", s("no result")),
            ]),
            ExecResult::Dict(d) => dict(vec![
                ("success", get(d, "success").cloned().unwrap_or(PyValue::Bool(false))),
                ("stdout", get(d, "stdout").cloned().unwrap_or_else(|| s(""))),
                ("stderr", get(d, "stderr").cloned().unwrap_or_else(|| s(""))),
                ("error", get(d, "error").cloned().unwrap_or_else(|| s(""))),
                ("status_code", get(d, "status_code").cloned().unwrap_or(PyValue::None)),
            ]),
            ExecResult::Task(t) => {
                let stderr = opt_str_value(t.stderr.as_deref());
                let error = if stderr.is_truthy() { stderr.clone() } else { s("") };
                dict(vec![
                    ("success", PyValue::Bool(t.status.value() == "completed")),
                    ("stdout", opt_str_value(t.stdout.as_deref())),
                    ("stderr", stderr),
                    ("error", error),
                ])
            }
        }
    }

    /// `_execute_test_command(connection, connection_type, timeout)`.
    /// Python reference: cpact/system_connections/connection_discovery.py:296
    #[must_use]
    pub fn execute_test_command(&self, connection: &dyn ConnectionInterface, connection_type: &str, timeout: PyNum) -> PyDict {
        let attempt = || -> Result<PyDict, PyException> {
            let or = |a: &PyValue, b: &PyValue| if a.is_truthy() { a.clone() } else { b.clone() };
            if connection_type == "ssh" {
                let kwargs = ExecKwargs { timeout: Some(num_value(timeout)), ..ExecKwargs::default() };
                let raw = connection.execute_command(&s("echo \"SSH test successful\""), &kwargs)?;
                let r = Self::normalize_result(&raw);
                return Ok(dict(vec![
                    ("success", item(&r, "success")?.clone()),
                    ("output", item(&r, "stdout")?.clone()),
                    ("error", or(item(&r, "stderr")?, item(&r, "error")?)),
                ]));
            } else if connection_type == "redfish" {
                let kwargs = ExecKwargs { timeout: Some(num_value(timeout)), ..ExecKwargs::default() };
                let result = connection.execute_command(&s("/redfish/v1/"), &kwargs)?;
                let d = match result {
                    ExecResult::Dict(d) => d,
                    ExecResult::Task(_) => {
                        return Err(PyException::builtin("AttributeError", "'TaskResult' object has no attribute 'get'"));
                    }
                    ExecResult::None => {
                        return Err(PyException::builtin("AttributeError", "'NoneType' object has no attribute 'get'"));
                    }
                };
                let status_code = get(&d, "status_code").cloned().unwrap_or_else(|| s("unknown"));
                return Ok(dict(vec![
                    ("success", get(&d, "success").cloned().unwrap_or(PyValue::Bool(false))),
                    ("output", s(&format!("HTTP {}", py_fmt::str(&status_code)))),
                    ("error", get(&d, "error").cloned().unwrap_or_else(|| s(""))),
                ]));
            } else if connection_type == "local" {
                let kwargs = ExecKwargs { shell: Some(true), timeout: Some(num_value(timeout)), ..ExecKwargs::default() };
                let raw = connection.execute_command(&s("echo \"Local test successful\""), &kwargs)?;
                let r = Self::normalize_result(&raw);
                return Ok(dict(vec![
                    ("success", item(&r, "success")?.clone()),
                    ("output", item(&r, "stdout")?.clone()),
                    ("error", or(item(&r, "stderr")?, item(&r, "error")?)),
                ]));
            }
            Ok(dict(vec![
                ("success", PyValue::Bool(false)),
                ("output", s("")),
                ("error", s(&format!("Unknown connection type: {connection_type}"))),
            ]))
        };
        attempt().unwrap_or_else(|e| {
            dict(vec![("success", PyValue::Bool(false)), ("output", s("")), ("error", s(&e.message))])
        })
    }

    /// `print_connection_table(test_results)`.
    /// Python reference: cpact/system_connections/connection_discovery.py:341
    ///
    /// # Errors
    /// `print()` failures (D1); `KeyError`/`TypeError` for malformed result dicts.
    pub fn print_connection_table(&self, test_results: &[PyDict]) -> Result<(), PyException> {
        let rule = "=".repeat(120);
        let dash = "-".repeat(120);
        print(&format!("\n{rule}"))?;
        print(&format!("{:^120}", "CONNECTION TEST RESULTS"))?;
        print(&rule)?;

        let header = format!(
            "{:<15} {:<8} {:<8} {:<8} {:<8} {:<8} {:<35} {:<25}",
            "Connection", "Type", "Status", "Connect", "Command", "Total", "Description", "Details"
        );
        print(&header)?;
        print(&dash)?;

        // Sort results by status (SUCCESS, PARTIAL, FAILED, ERROR); stable like sorted().
        let order = |r: &PyDict| -> Result<i64, PyException> {
            Ok(match item(r, "status")? {
                PyValue::Str(st) if st == "SUCCESS" => 1,
                PyValue::Str(st) if st == "PARTIAL" => 2,
                PyValue::Str(st) if st == "FAILED" => 3,
                PyValue::Str(st) if st == "ERROR" => 4,
                // CATCH-ALL: status_order.get(status, 5).
                _ => 5,
            })
        };
        let mut keyed = Vec::with_capacity(test_results.len());
        for r in test_results {
            keyed.push((order(r)?, r));
        }
        keyed.sort_by_key(|(k, _)| *k);

        let timing = |r: &PyDict, key: &str| -> Result<String, PyException> {
            let v = item(r, key)?;
            if v.is_truthy() { Ok(format!("{}s", format_fixed_value(v, 2)?)) } else { Ok("N/A".to_owned()) }
        };
        for (_, result) in keyed {
            let connection = str_prefix(item(result, "connection_name")?, 14)?;
            let conn_type = str_prefix(item(result, "connection_type")?, 7)?;
            let status = str_prefix(item(result, "status")?, 7)?;
            let connect_time = timing(result, "connect_time")?;
            let command_time = timing(result, "command_time")?;
            let total_time = timing(result, "total_time")?;
            let description = str_prefix(item(result, "description")?, 34)?;
            let details_v = item(result, "details")?;
            let details = if details_v.is_truthy() { str_prefix(details_v, 24)? } else { String::new() };

            // Color coding for status
            let status_symbol = match status.as_str() {
                "SUCCESS" => "\u{2705}",
                "PARTIAL" => "\u{26a0}\u{fe0f} ",
                "FAILED" => "\u{274c}",
                "ERROR" => "\u{1f4a5}",
                // CATCH-ALL: unknown status symbol.
                _ => "\u{2753}",
            };
            let row = format!(
                "{connection:<15} {conn_type:<8} {status_symbol}{status:<7} {connect_time:<8} {command_time:<8} {total_time:<8} \
                 {description:<35} {details:<25}"
            );
            print(&row)?;
        }

        print(&dash)?;

        let count = |st: &str| test_results.iter().filter(|r| get(r, "status") == Some(&s(st))).count();
        let total_tests = test_results.len();
        let successful = count("SUCCESS");
        let partial = count("PARTIAL");
        let failed = count("FAILED");
        let errors = count("ERROR");

        print(&format!(
            "SUMMARY: Total: {total_tests} | \u{2705} Success: {successful} | \u{26a0}\u{fe0f}  Partial: {partial} | \u{274c} Failed: {failed} | \u{1f4a5} Error: {errors}"
        ))?;

        let success_rate = if total_tests > 0 {
            PyValue::Float(
                cpact_pyshim::py_builtins::count_to_float(successful) / cpact_pyshim::py_builtins::count_to_float(total_tests)
                    * 100.0,
            )
        } else {
            PyValue::Int(0)
        };
        print(&format!("SUCCESS RATE: {}%", format_fixed_value(&success_rate, 1)?))?;
        print(&rule)?;
        Ok(())
    }

    /// `export_results_to_csv(test_results, filename="connection_test_results.csv")`.
    /// Python reference: cpact/system_connections/connection_discovery.py:410
    ///
    /// # Errors
    /// Only a failing `print()` (D1); every other exception is reported and `False`.
    pub fn export_results_to_csv(&self, test_results: &[PyDict], filename: &str) -> Result<bool, PyException> {
        match write_csv(test_results, filename) {
            Ok(()) => {
                print(&format!("\n\u{1f4c4} Results exported to: {filename}"))?;
                Ok(true)
            }
            Err(e) => {
                print(&format!("\u{274c} Failed to export CSV: {}", e.message))?;
                Ok(false)
            }
        }
    }
}

/// `export_results_to_csv`'s default `filename`.
pub const DEFAULT_CSV_FILENAME: &str = "connection_test_results.csv";

/// `DictWriter` field names. Python reference: cpact/system_connections/connection_discovery.py:420
const CSV_FIELDNAMES: [&str; 9] = [
    "connection_name",
    "connection_type",
    "status",
    "description",
    "connect_time",
    "command_time",
    "total_time",
    "error",
    "details",
];

/// `open(filename, "w", newline="", encoding="utf-8")` + `csv.DictWriter`: header, then
/// each row (`extrasaction="raise"`, `restval=""`), written as Python's buffered file
/// would leave it (rows before a failing one are kept).
fn write_csv(test_results: &[PyDict], filename: &str) -> Result<(), PyException> {
    let mut file = std::fs::File::create(filename).map_err(|e| PyException::from_io(&e, Some(filename), OsApi::Crt))?;
    let mut out = String::new();
    let header: Vec<PyValue> = CSV_FIELDNAMES.iter().map(|f| s(f)).collect();
    cpact_pyshim::py_csv::writerow(&mut out, &header);
    let mut failure = None;
    for result in test_results {
        let wrong: Vec<String> = result
            .keys()
            .filter(|k| !matches!(&k.0, PyValue::Str(name) if CSV_FIELDNAMES.contains(&name.as_str())))
            .map(|k| py_fmt::repr(&k.0))
            .collect();
        if !wrong.is_empty() {
            // Python builds this from a set difference (order not defined for 2+ keys).
            failure = Some(PyException::builtin(
                "ValueError",
                format!("dict contains fields not in fieldnames: {}", wrong.join(", ")),
            ));
            break;
        }
        let row: Vec<PyValue> = CSV_FIELDNAMES.iter().map(|f| get(result, f).cloned().unwrap_or_else(|| s(""))).collect();
        cpact_pyshim::py_csv::writerow(&mut out, &row);
    }
    let written = file.write_all(out.as_bytes()).and_then(|()| file.flush());
    if let Some(e) = failure {
        return Err(e);
    }
    written.map_err(|e| PyException::from_io(&e, Some(filename), OsApi::Crt))
}

/// `x in container` with a `str` needle (dict keys, substrings, list items).
fn contains(container: &PyValue, needle: &str) -> Result<bool, PyException> {
    match container {
        PyValue::Dict(d) => Ok(d.contains_key(&StrKey(needle))),
        // CATCH-ALL: other containers follow `py_ops::py_contains`.
        other => py_contains(other, &s(needle)),
    }
}
