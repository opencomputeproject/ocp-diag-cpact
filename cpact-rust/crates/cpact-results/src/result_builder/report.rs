// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Schema report export and ANSI/color helpers of `ResultCollector`
//! (`cpact/result_builder/result_builder.py:1239-1307`).

use std::sync::LazyLock;

use cpact_pylibs::colorama::{Fore, Style};
use cpact_pyshim::py_csv;
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_re::{self, Flags, ReError, Regex};
use cpact_pyshim::value::{PyDict, PyKey, PyValue};

use super::{ResultCollector, atomic_write, atomic_write_json, enable_color, key_of, re_exception};
use cpact_pyshim::py_ops::{attribute_error, py_iter};

/// `clean_ansi`'s pattern `r'\x1B\[[0-?]*[ -/]*[@-~]'`.
// Python reference: cpact/result_builder/result_builder.py:1291
const ANSI_ESCAPE: &str = r"\x1B\[[0-?]*[ -/]*[@-~]";

static ANSI_ESCAPE_RE: LazyLock<Result<Regex, ReError>> = LazyLock::new(|| py_re::compile(ANSI_ESCAPE, Flags::NONE));

fn strip_ansi(text: &str) -> Result<String, PyException> {
    let re = ANSI_ESCAPE_RE.as_ref().map_err(re_exception)?;
    re.sub("", text, 0).map_err(|e| re_exception(&e))
}

impl ResultCollector {
    /// `generate_schema_report(report, output_file, output_type="json")`: writes
    /// `<output_file>.json` (`indent=2`) for `"json"`/`"both"` and `<output_file>.csv`
    /// for `"csv"`/`"both"`, with ANSI codes stripped from every value.
    ///
    /// # Errors
    /// `OSError` / encoding errors from writing; `AttributeError` from the CSV writer
    /// for rows that are not dicts.
    pub fn generate_schema_report(&self, report: &[PyValue], output_file: &str, output_type: &str) -> Result<(), PyException> {
        let cleaned: Vec<PyValue> = report.iter().map(|entry| self.clean_entry(entry)).collect::<Result<_, _>>()?;

        if matches!(output_type, "json" | "both") {
            atomic_write_json(&format!("{output_file}.json"), &PyValue::List(cleaned.clone()), 2)?;
        }

        if matches!(output_type, "csv" | "both") {
            let mut fieldnames: Vec<PyValue> = Vec::new();
            for entry in &cleaned {
                for key in py_iter(entry)? {
                    if !fieldnames.contains(&key) {
                        fieldnames.push(key);
                    }
                }
            }

            let write_csv = || -> Result<String, PyException> {
                // csv.DictWriter(fh, fieldnames=fieldnames)
                let mut out = String::new();
                if !fieldnames.is_empty() {
                    // writeheader(): writerow(dict(zip(fieldnames, fieldnames)))
                    py_csv::writerow(&mut out, &fieldnames);
                }
                for row in &cleaned {
                    // _dict_to_list: rowdict.keys() - fieldnames (extrasaction="raise"),
                    // then rowdict.get(key, restval="") per field.
                    let PyValue::Dict(d) = row else { return Err(attribute_error(row, "keys")) };
                    let mut fields = Vec::with_capacity(fieldnames.len());
                    for name in &fieldnames {
                        fields.push(d.get(&key_of(name)?).cloned().unwrap_or_else(|| PyValue::Str(String::new())));
                    }
                    py_csv::writerow(&mut out, &fields);
                }
                Ok(out)
            };
            atomic_write(&format!("{output_file}.csv"), write_csv, Some(""))?;
        }
        Ok(())
    }

    /// `_clean_entry(entry)`: ANSI codes stripped from a report row, keeping dict rows as dicts.
    ///
    /// # Errors
    /// Only a regex engine limit.
    pub fn clean_entry(&self, entry: &PyValue) -> Result<PyValue, PyException> {
        match entry {
            PyValue::Dict(d) => {
                let mut out = PyDict::new();
                for (key, value) in d {
                    out.insert(PyKey(key.0.clone()), self.clean_ansi(value)?);
                }
                Ok(PyValue::Dict(out))
            }
            other => self.clean_ansi(other),
        }
    }

    /// `clean_ansi(text)`: `str(text)` (each item for a list) without ANSI CSI sequences.
    ///
    /// # Errors
    /// Only a regex engine limit.
    pub fn clean_ansi(&self, text: &PyValue) -> Result<PyValue, PyException> {
        match text {
            PyValue::List(items) => Ok(PyValue::List(
                items.iter().map(|t| strip_ansi(&py_fmt::str(t)).map(PyValue::Str)).collect::<Result<_, _>>()?,
            )),
            other => Ok(PyValue::Str(strip_ansi(&py_fmt::str(other))?)),
        }
    }

    /// `color_severity(sev)`: the severity wrapped in a colorama color when `ENABLE_COLOR`.
    #[must_use]
    pub fn color_severity(&self, sev: &PyValue) -> PyValue {
        if !enable_color() {
            return sev.clone();
        }
        let sev_upper = cpact_pyshim::py_str::upper(&py_fmt::str(sev));
        let color = match sev_upper.as_str() {
            // Python reference: cpact/result_builder/result_builder.py:1301
            "FAIL" | "FAILED" | "FAILURE" | "ERROR" => Fore::RED,
            "WARNING" => Fore::YELLOW,
            "INFO" | "PASSED" | "SUCCESS" => Fore::GREEN,
            // CATCH-ALL: other severities are returned unchanged.
            _ => return sev.clone(),
        };
        // Only a `str` can print as one of the matched words.
        PyValue::Str(format!("{color}{}{}", py_fmt::str(sev), Style::RESET_ALL))
    }
}
