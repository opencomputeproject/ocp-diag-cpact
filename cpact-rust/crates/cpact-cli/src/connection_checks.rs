// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/connection_checks.py` (`--discover_connections`: test every
//! configured connection combination and summarise the results).

use std::cmp::Ordering;

use cpact_connections::logic::connection_discovery::{ConnectionDiscovery, DEFAULT_CSV_FILENAME};
use cpact_connections::logic::connection_factory::ConnectionFactory;
use cpact_connections::process::PyNum;
use cpact_engine::pyobj::dict;
use cpact_pyshim::py_builtins::{count_to_float, hash_key};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_ops::py_str_join;
use cpact_pyshim::py_sys;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};

/// `print(text)`.
fn print(text: &str) -> Result<(), PyException> {
    py_sys::print(&[text]).map_err(PyException::from)
}

/// `d[key]` on one of the discovery dicts (`KeyError` when missing).
fn item<'a>(d: &'a PyDict, key: &str) -> Result<&'a PyValue, PyException> {
    d.get(&StrKey(key)).ok_or_else(|| PyException::builtin("KeyError", py_fmt::str_repr(key)))
}

/// `{timeout}` in an f-string.
fn num_str(n: PyNum) -> String {
    match n {
        PyNum::Int(i) => i.to_string(),
        PyNum::Float(f) => py_fmt::float_repr(f),
    }
}

/// `discover_and_test_connections(config, timeout=10, export_csv=False)`: discover the
/// connection combinations of `config`, test each (printing a table), and return
/// `{"discovery", "test_results", "statistics"}`.
/// Python reference: cpact/connection_checks.py:24
///
/// # Errors
/// `print()` failures (D1: a redirected stdout cannot encode the emoji) and what
/// discovery, testing or the CSV export raise.
pub fn discover_and_test_connections(config: &PyValue, timeout: PyNum, export_csv: bool) -> Result<PyDict, PyException> {
    // Python reference: cpact/connection_checks.py:38
    print("\u{1f50d} DISCOVERING ALL POSSIBLE CONNECTIONS...")?;

    let factory = ConnectionFactory::initialize(Some(config))?;
    let discovery = ConnectionDiscovery::new(std::sync::Arc::clone(&factory));

    // Discover all connections
    let discovery_result = discovery.discover_all_connections()?;
    // Python reference: cpact/connection_checks.py:45
    print(&format!(
        "\u{1f4ca} Found {} possible connection combinations:",
        py_fmt::str(item(&discovery_result, "total_combinations")?)
    ))?;
    print(&format!(
        "   \u{2022} Connection Names: {}",
        py_str_join(", ", item(&discovery_result, "available_connection_names")?)?
    ))?;
    print(&format!(
        "   \u{2022} Connection Types: {}",
        py_str_join(", ", item(&discovery_result, "available_connection_types")?)?
    ))?;

    // Test all connections
    // Python reference: cpact/connection_checks.py:56
    print(&format!("\n\u{1f9ea} TESTING CONNECTIVITY (timeout: {}s per test)...", num_str(timeout)))?;
    let test_results = discovery.test_all_connections(timeout)?;

    // Print results table (keep behavior)
    discovery.print_connection_table(&test_results)?;

    // Export to CSV if requested
    if export_csv {
        discovery.export_results_to_csv(&test_results, DEFAULT_CSV_FILENAME)?;
    }

    // Calculate detailed statistics
    let stats = calculate_connection_statistics(&test_results)?;

    // Clean up
    factory.close_all_connections();

    Ok(dict(vec![
        ("discovery", PyValue::Dict(discovery_result)),
        ("test_results", PyValue::List(test_results.into_iter().map(PyValue::Dict).collect())),
        ("statistics", PyValue::Dict(stats)),
    ]))
}

/// `r.get(key) == "SUCCESS"`-style comparison of a result field with a `str`.
fn field_is(r: &PyDict, key: &str, value: &str) -> bool {
    matches!(r.get(&StrKey(key)), Some(PyValue::Str(x)) if x == value)
}

/// `{"total": 0, "success": 0, "failed": 0}` counters of one `defaultdict` entry.
#[derive(Debug, Default, Clone, Copy)]
struct Counts {
    total: i64,
    success: i64,
    failed: i64,
}

impl Counts {
    fn to_dict(self) -> PyDict {
        dict(vec![
            ("total", PyValue::Int(self.total)),
            ("success", PyValue::Int(self.success)),
            ("failed", PyValue::Int(self.failed)),
        ])
    }
}

/// `defaultdict(lambda: {...})` keyed by `r.get(field, "UNKNOWN")`, in first-seen order.
fn breakdown(test_results: &[PyDict], field: &str) -> Result<PyDict, PyException> {
    let mut stats: Vec<(PyKey, Counts)> = Vec::new();
    for r in test_results {
        let t = r.get(&StrKey(field)).cloned().unwrap_or_else(|| PyValue::Str("UNKNOWN".to_owned()));
        let key = hash_key(&t).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?;
        let idx = match stats.iter().position(|(k, _)| k == &key) {
            Some(i) => i,
            None => {
                stats.push((key, Counts::default()));
                stats.len().saturating_sub(1)
            }
        };
        if let Some((_, c)) = stats.get_mut(idx) {
            c.total = c.total.saturating_add(1);
            if field_is(r, "status", "SUCCESS") {
                c.success = c.success.saturating_add(1);
            } else {
                c.failed = c.failed.saturating_add(1);
            }
        }
    }
    Ok(stats.into_iter().map(|(k, c)| (k, PyValue::Dict(c.to_dict()))).collect())
}

/// `min(xs)` / `max(xs)` of floats: the first item, replaced by each later item that
/// compares `<` (min) / `>` (max), as `builtin_min_max` does.
fn min_max(xs: &[f64], wanted: Ordering) -> f64 {
    let mut it = xs.iter();
    let Some(&first) = it.next() else { return 0.0 };
    it.fold(first, |best, &x| if x.partial_cmp(&best) == Some(wanted) { x } else { best })
}

/// `calculate_connection_statistics(test_results)`: summary counts, breakdowns by type
/// and by name, and timing aggregates of the successful tests; `{}` for no results.
/// Python reference: cpact/connection_checks.py:79
///
/// # Errors
/// `TypeError` for an unhashable `connection_type`/`connection_name`.
pub fn calculate_connection_statistics(test_results: &[PyDict]) -> Result<PyDict, PyException> {
    if test_results.is_empty() {
        return Ok(PyDict::new());
    }

    let total = test_results.len();
    let count = |status: &str| test_results.iter().filter(|r| field_is(r, "status", status)).count();
    let success_count = count("SUCCESS");
    let partial_count = count("PARTIAL");
    let failed_count = count("FAILED");
    let error_count = count("ERROR");

    // Stats by connection type
    let type_stats = breakdown(test_results, "connection_type")?;

    // Stats by connection name
    let name_stats = breakdown(test_results, "connection_name")?;

    // Timing stats for successful results with numeric total_time
    // (isinstance(x, (int, float)) includes bool; float(x) of an int rounds to nearest)
    let mut successful_times: Vec<f64> = Vec::new();
    for r in test_results.iter().filter(|r| field_is(r, "status", "SUCCESS")) {
        match r.get(&StrKey("total_time")) {
            Some(PyValue::Float(f)) => successful_times.push(*f),
            Some(v @ (PyValue::Int(_) | PyValue::Bool(_) | PyValue::BigInt(_))) => {
                successful_times.push(cpact_pyshim::py_builtins::float(v).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?);
            }
            // CATCH-ALL: other types are skipped by the isinstance filter.
            _ => {}
        }
    }
    let (avg_time, min_time, max_time) = if successful_times.is_empty() {
        (0.0, 0.0, 0.0)
    } else {
        // sum() starts from int 0; 0 + x == x for every float, then plain addition.
        let sum = successful_times.iter().fold(0.0_f64, |acc, x| acc + x);
        (
            sum / count_to_float(successful_times.len()),
            min_max(&successful_times, Ordering::Less),
            min_max(&successful_times, Ordering::Greater),
        )
    };

    let as_int = |n: usize| PyValue::Int(i64::try_from(n).unwrap_or(i64::MAX));
    // (success_count / total * 100.0) if total > 0 else 0.0
    let success_rate = count_to_float(success_count) / count_to_float(total) * 100.0;

    Ok(dict(vec![
        (
            "summary",
            PyValue::Dict(dict(vec![
                ("total_tests", as_int(total)),
                ("success_count", as_int(success_count)),
                ("partial_count", as_int(partial_count)),
                ("failed_count", as_int(failed_count)),
                ("error_count", as_int(error_count)),
                ("success_rate", PyValue::Float(success_rate)),
            ])),
        ),
        ("by_connection_type", PyValue::Dict(type_stats)),
        ("by_connection_name", PyValue::Dict(name_stats)),
        (
            "timing",
            PyValue::Dict(dict(vec![
                ("avg_connection_time", PyValue::Float(avg_time)),
                ("min_connection_time", PyValue::Float(min_time)),
                ("max_connection_time", PyValue::Float(max_time)),
                ("successful_connections", as_int(successful_times.len())),
            ])),
        ),
    ]))
}
