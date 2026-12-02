// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Summaries, tables and the result/diagnostic dumps of `ResultCollector`
//! (`cpact/result_builder/result_builder.py:473-755`).

use std::collections::{HashMap, HashSet};

use cpact_pylibs::tabulate::{self, Align, Headers, MaxColWidths, Options, TableFmt, TabulateError};
use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_index::py_str_slice;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use indexmap::IndexMap;

use super::{ResultCollector, atomic_write_json, is_failed_status, key_of, sorted_items};
use cpact_pyshim::py_ops::{attribute_error, format_fixed_value, py_iter, py_len, type_error};

/// `shorten_string`'s default `max_length`.
pub const SHORTEN_STRING_DEFAULT_MAX_LENGTH: i64 = 20;

/// A tabulate exception as the Python exception it stands for.
fn table_error(e: TabulateError) -> PyException {
    e.to_py_exception()
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_owned())
}

impl ResultCollector {
    /// `print_summary()`: step lines, the diagnostic tables and the final context keys.
    ///
    /// # Errors
    /// What Python raises while formatting (`.2f` of a non-number duration, unhashable
    /// or unorderable diagnostic entries, tabulate errors).
    pub fn print_summary(&self) -> Result<(), PyException> {
        for r in &self.step_results {
            let get = |k: &str| r.get(&StrKey(k));
            let status_icon = if is_failed_status(get("status").unwrap_or(&PyValue::None)) { "[FAIL]" } else { "[PASS]" };
            // r['step_name'], r['step_type'], r['duration'] (KeyError if missing)
            let step_name = get("step_name").ok_or_else(|| super::key_error("step_name"))?;
            let step_type = get("step_type").ok_or_else(|| super::key_error("step_type"))?;
            let duration = get("duration").ok_or_else(|| super::key_error("duration"))?;
            let duration = format_fixed_value(duration, 2)?;
            let message = get("message").map_or_else(String::new, py_fmt::str);
            // Python reference: cpact/result_builder/result_builder.py:481
            self.logger.info(format!(
                "{status_icon} Step: {} | Type: {} | Time: {duration}s | Msg: {message}",
                py_fmt::str(step_name),
                py_fmt::str(step_type),
            ));
        }

        if !self.diagnostics.is_empty() {
            // Python reference: cpact/result_builder/result_builder.py:486
            self.logger.info("\n\u{274c} Detected Diagnostic Issues:");
            let filtered_data = self.filter_unique_diagnostics(&self.diagnostics)?;
            self.diagnostic_table(&filtered_data)?;
            self.diagnostic_summary()?;
        }
        if !self.keys_to_set.is_empty() {
            // Python reference: cpact/result_builder/result_builder.py:492
            self.logger.info("\n\u{1f511} Final Context Keys:");
            for (k, v) in &self.keys_to_set {
                self.logger.info(format!("{} = {}", py_fmt::str(&k.0), py_fmt::str(v)));
            }
        }
        Ok(())
    }

    /// `print_summary_table()`: one grid row per step, grouped by scenario id.
    ///
    /// # Errors
    /// As [`Self::print_summary`].
    pub fn print_summary_table(&self) -> Result<(), PyException> {
        // Python reference: cpact/result_builder/result_builder.py:497
        let headers = ["Scenario ID", "Step Name", "Type", "Status", "Duration (s)", "Message"];

        let mut grouped: IndexMap<PyKey, Vec<&PyDict>> = IndexMap::new();
        for r in &self.step_results {
            let sid = r.get(&StrKey("scenario_id")).cloned().unwrap_or_else(|| s(""));
            grouped.entry(key_of(&sid)?).or_default().push(r);
        }

        let mut table = Vec::new();
        for (scenario_id, steps) in &grouped {
            let mut first = true;
            for r in steps {
                let get = |k: &str| r.get(&StrKey(k));
                let duration = format_fixed_value(get("duration").unwrap_or(&PyValue::Int(0)), 2)?;
                let message = match get("message") {
                    Some(m) if m.is_truthy() => self.shorten_string(m, 50)?,
                    // CATCH-ALL: missing or falsy message
                    _ => s(""),
                };
                table.push(PyValue::List(vec![
                    if first { scenario_id.0.clone() } else { s("") },
                    get("step_name").cloned().unwrap_or_else(|| s("")),
                    get("step_type").cloned().unwrap_or_else(|| s("")),
                    self.color_severity(get("status").unwrap_or(&s(""))),
                    PyValue::Str(duration),
                    message,
                ]));
                first = false;
            }
        }

        let text = tabulate::tabulate(&table, &Headers::strs(&headers), &Options::new(TableFmt::Grid))
            .map_err(table_error)?;
        self.logger.info(format!("\n{text}"));
        Ok(())
    }

    /// `shorten_string(text, max_length=20)`: `text[: max_length - 3] + "..."` when longer.
    ///
    /// # Errors
    /// What `len()`/slicing/concatenation raise for a non-`str` text.
    pub fn shorten_string(&self, text: &PyValue, max_length: i64) -> Result<PyValue, PyException> {
        let len = py_len(text)?;
        if i64::try_from(len).unwrap_or(i64::MAX) > max_length {
            return match text {
                PyValue::Str(t) => {
                    Ok(PyValue::Str(format!("{}...", py_str_slice(t, None, Some(max_length.saturating_sub(3))))))
                }
                PyValue::List(_) => Err(type_error("can only concatenate list (not \"str\") to list")),
                PyValue::Tuple(_) => Err(type_error("can only concatenate tuple (not \"str\") to tuple")),
                // CATCH-ALL: py_len only succeeds for str/list/tuple/dict; dict slicing hashes the slice.
                _ => Err(type_error("unhashable type: 'slice'")),
            };
        }
        Ok(text.clone())
    }

    /// `dump_results(file_path)`: `get_results()` as JSON (`indent=4`).
    ///
    /// # Errors
    /// `OSError` / JSON encoding errors from writing the file.
    pub fn dump_results(&self, file_path: &str) -> Result<(), PyException> {
        atomic_write_json(file_path, &self.get_results(), 4)?;
        // Python reference: cpact/result_builder/result_builder.py:551
        self.logger.info(format!("Results saved to {file_path}"));
        Ok(())
    }

    /// `dump_diagnostics(file_path, dump_data)`: the unique diagnostics when `dump_data`
    /// is falsy, else `build_drc_summary(dump_data)`.
    ///
    /// # Errors
    /// `OSError` / JSON encoding errors from writing the file, and what
    /// `filter_unique_diagnostics` raises.
    pub fn dump_diagnostics(&self, file_path: &str, dump_data: &PyValue) -> Result<(), PyException> {
        let data = if dump_data.is_truthy() {
            self.build_drc_summary(dump_data)
        } else {
            self.filter_unique_diagnostics(&self.diagnostics)?
        };
        atomic_write_json(file_path, &PyValue::Dict(data), 4)?;
        // Python reference: cpact/result_builder/result_builder.py:566
        self.logger.info(format!("Diagnostics saved to {file_path}"));
        Ok(())
    }

    /// `find_first_key(data, target_key)`: depth-first search of dicts and lists for the
    /// first value under `target_key`; `None` also stands for a found `None` (Python
    /// cannot tell them apart either).
    #[must_use]
    pub fn find_first_key<'a>(&self, data: &'a PyValue, target_key: &str) -> Option<&'a PyValue> {
        let found = match data {
            PyValue::Dict(d) => {
                if let Some(v) = d.get(&StrKey(target_key)) {
                    return (!matches!(v, PyValue::None)).then_some(v);
                }
                d.values().find_map(|v| self.find_first_key(v, target_key))
            }
            PyValue::List(items) | PyValue::Tuple(items) => {
                items.iter().find_map(|v| self.find_first_key(v, target_key))
            }
            // CATCH-ALL: scalars (and str, excluded from Sequence here) hold no keys.
            _ => None,
        };
        found.filter(|v| !matches!(v, PyValue::None))
    }

    /// `build_drc_summary(report)`: the entries of the first `diagnostic_result_codes`
    /// block, per DRC code.
    #[must_use]
    pub fn build_drc_summary(&self, report: &PyValue) -> PyDict {
        let Some(PyValue::Dict(drc_block)) = self.find_first_key(report, "diagnostic_result_codes") else {
            return PyDict::new();
        };
        let mut new_dict = PyDict::new();
        for (drc_code, items) in drc_block {
            // Normalize non-list payloads into a list so appending is consistent.
            let items: Vec<PyValue> = match items {
                PyValue::List(v) => v.clone(),
                other => vec![other.clone()],
            };
            let bucket = new_dict.entry(drc_code.clone()).or_insert_with(|| PyValue::List(Vec::new()));
            for entry in items {
                // Skip unexpected entry types safely.
                if let (PyValue::Dict(_), PyValue::List(b)) = (&entry, &mut *bucket) {
                    b.push(entry);
                }
            }
        }
        new_dict
    }

    /// `diagnostic_table(diagnostic_data)`: one grid row per diagnostic entry, columns in
    /// first-seen order.
    ///
    /// # Errors
    /// What iterating the entries or tabulate raise.
    pub fn diagnostic_table(&self, diagnostic_data: &PyDict) -> Result<(), PyException> {
        let mut rows: Vec<PyDict> = Vec::new();
        let mut all_columns: Vec<PyValue> = vec![s("Diagnostic Code")];

        // Flatten data and dynamically track all column headers in insertion order
        for (main_key, entries) in diagnostic_data {
            for entry in py_iter(entries)? {
                let mut flat_entry = PyDict::new();
                flat_entry.insert(PyKey::str("Diagnostic Code"), main_key.0.clone());
                let mut entry = entry;
                // Only update if entry is a dict
                if let PyValue::Dict(d) = &entry {
                    if d.values().any(|v| *v == main_key.0) {
                        entry = PyValue::Dict(d.iter().filter(|(_, v)| **v != main_key.0).map(|(k, v)| (k.clone(), v.clone())).collect());
                    }
                    if let PyValue::Dict(d) = &entry {
                        for (k, v) in d {
                            flat_entry.insert(k.clone(), v.clone());
                        }
                    }
                }
                rows.push(flat_entry);
                // Add new keys to columns dynamically
                if let PyValue::Dict(d) = &entry {
                    for k in d.keys() {
                        if !all_columns.contains(&k.0) {
                            all_columns.push(k.0.clone());
                        }
                    }
                }
            }
        }
        // Convert rows to consistent list for tabulate
        let mut table_data = Vec::with_capacity(rows.len());
        for r in &rows {
            let mut cells = Vec::with_capacity(all_columns.len());
            for c in &all_columns {
                let key = key_of(c)?;
                cells.push(match r.get(&key) {
                    Some(v) if !matches!(v, PyValue::None) => v.clone(),
                    // CATCH-ALL: missing or None cell
                    _ => s(""),
                });
            }
            table_data.push(PyValue::List(cells));
        }
        if table_data.is_empty() {
            // Python reference: cpact/result_builder/result_builder.py:696
            self.logger.info("No diagnostic data to display.");
        } else {
            // Print as a table with clean formatting
            let options = Options {
                stralign: Align::Left,
                // Python reference: cpact/result_builder/result_builder.py:691
                maxcolwidths: Some(MaxColWidths::Columns(vec![Some(25), Some(25), Some(40), Some(20)])),
                ..Options::new(TableFmt::Grid)
            };
            let text = tabulate::tabulate(&table_data, &Headers::Values(all_columns), &options).map_err(table_error)?;
            self.logger.info(format!("\n{text}"));
        }
        Ok(())
    }

    /// `diagnostic_summary()`: occurrences per diagnostic code.
    ///
    /// # Errors
    /// What iterating the codes or tabulate raise.
    pub fn diagnostic_summary(&self) -> Result<(), PyException> {
        if self.diagnostics.is_empty() {
            // Python reference: cpact/result_builder/result_builder.py:705
            self.logger.info("No diagnostics to summarize.");
            return Ok(());
        }

        let mut code_count: IndexMap<PyKey, i64> = IndexMap::new();
        for diag in &self.diagnostics {
            let codes = diag.get(&StrKey("codes")).cloned().unwrap_or_else(|| PyValue::List(Vec::new()));
            for code in py_iter(&codes)? {
                let counter = code_count.entry(key_of(&code)?).or_insert(0);
                *counter = counter.saturating_add(1);
            }
        }

        // Python reference: cpact/result_builder/result_builder.py:713
        self.logger.info("\n\u{1f4ca} Diagnostic Codes Summary:");
        let table: Vec<PyValue> =
            code_count.into_iter().map(|(code, count)| PyValue::List(vec![code.0, PyValue::Int(count)])).collect();
        let text = tabulate::tabulate(
            &table,
            &Headers::strs(&["Diagnostic Code", "Occurrences"]),
            &Options::new(TableFmt::Grid),
        )
        .map_err(table_error)?;
        self.logger.info(format!("\n{text}"));
        Ok(())
    }

    /// `filter_unique_diagnostics(diagnostic_data)`: unique entries per diagnostic code.
    ///
    /// # Errors
    /// `AttributeError` for non-dict `codes`, `TypeError` for non-iterable entries and
    /// unhashable/unorderable entry contents, as Python raises them.
    pub fn filter_unique_diagnostics(&self, diagnostic_data: &[PyDict]) -> Result<PyDict, PyException> {
        let mut merged_codes = PyDict::new();
        let mut unique_tracker: HashMap<PyKey, HashSet<PyKey>> = HashMap::new();
        for item in diagnostic_data {
            let codes = item.get(&StrKey("codes")).cloned().unwrap_or_else(|| PyValue::Dict(PyDict::new()));
            let PyValue::Dict(codes) = &codes else { return Err(attribute_error(&codes, "items")) };
            for (code, entries) in codes {
                for entry in py_iter(entries)? {
                    if let PyValue::Str(text) = &entry
                        && PyValue::Str(cpact_pyshim::py_str::strip(text).to_owned()) == code.0
                    {
                        continue;
                    }
                    let without_code = |d: &PyDict| -> PyDict {
                        d.iter().filter(|(_, v)| **v != code.0).map(|(k, v)| (k.clone(), v.clone())).collect()
                    };
                    let entry_tuple = match &entry {
                        PyValue::Dict(d) => PyValue::Tuple(sorted_items(&without_code(d))?),
                        PyValue::List(items) | PyValue::Tuple(items) => PyValue::Tuple(items.clone()),
                        other => PyValue::Tuple(vec![other.clone()]),
                    };
                    let tuple_key = key_of(&entry_tuple)?;
                    let tracker = unique_tracker.entry(code.clone()).or_default();
                    if !tracker.contains(&tuple_key) {
                        tracker.insert(tuple_key);
                        let entry_data = match &entry {
                            PyValue::Dict(d) => without_code(d),
                            other => {
                                let mut m = PyDict::new();
                                m.insert(PyKey::str("message"), other.clone());
                                m
                            }
                        };
                        if !entry_data.is_empty() {
                            let bucket = merged_codes.entry(code.clone()).or_insert_with(|| PyValue::List(Vec::new()));
                            if let PyValue::List(b) = bucket {
                                b.push(PyValue::Dict(entry_data));
                            }
                        }
                    }
                }
            }
        }
        Ok(merged_codes)
    }
}
