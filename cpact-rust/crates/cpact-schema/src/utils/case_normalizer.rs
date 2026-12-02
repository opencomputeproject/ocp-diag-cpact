// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/utils/case_normalizer.py`.
//!
//! Connection identifiers (`connection`, `connection_type`, `connections`,
//! `connection_types`) are validated case-insensitively: the document and the schema are
//! copied, and only the values of those keys (data) and the `enum`/`const` constraints
//! beneath those properties (schema) are lowercased. Inputs are never mutated.
//!
//! **Recursion.** The Python functions recurse once per nesting level (plus one
//! comprehension frame where a comprehension recurses), and each starts with
//! `isinstance(x, Mapping)`, whose ABC check fails with
//! `RecursionError: maximum recursion depth exceeded in comparison` once the function's
//! frame is deeper than [`NORMALIZE_MAX_FRAME`] (measured with the oracle for list, tuple,
//! dict, case-insensitive and `properties` nestings at two caller depths). The functions
//! take the caller's Python frame depth (`len(inspect.stack(0))` at the call site) and
//! raise at the same nesting as Python. Comprehension frames themselves never reach the
//! interpreter limit first.

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::value::{PyDict, PyKey, PyValue};

/// `CASE_INSENSITIVE_KEYS`.
// Python reference: cpact/schema_checker/utils/case_normalizer.py:24
pub const CASE_INSENSITIVE_KEYS: [&str; 4] = ["connection", "connection_type", "connections", "connection_types"];

/// The deepest Python frame (counted from `main.py`'s module frame = 1) at which a
/// normalizer function still runs; one deeper raises `RecursionError` (CPython 3.11,
/// recursion limit 1000; measured).
pub const NORMALIZE_MAX_FRAME: usize = 996;

/// The message CPython gives at that point.
const RECURSION_MESSAGE: &str = "maximum recursion depth exceeded in comparison";

fn enter(frame: usize) -> Result<(), PyException> {
    if frame > NORMALIZE_MAX_FRAME {
        Err(PyException::builtin("RecursionError", RECURSION_MESSAGE))
    } else {
        Ok(())
    }
}

/// `key in CASE_INSENSITIVE_KEYS`.
fn is_case_insensitive(key: &PyKey) -> bool {
    matches!(&key.0, PyValue::Str(s) if CASE_INSENSITIVE_KEYS.contains(&s.as_str()))
}

/// `_lower(value)`: `value.lower()` for a `str`, otherwise the value itself.
#[must_use]
pub fn lower(value: PyValue) -> PyValue {
    match value {
        PyValue::Str(s) => PyValue::Str(cpact_pyshim::py_str::lower(&s)),
        other => other,
    }
}

/// `_copy_plain(value)`: plain `dict`/`list` copy (tuples become lists).
///
/// # Errors
/// `RecursionError` for nesting deeper than Python allows from `caller_frames`.
pub fn copy_plain(value: &PyValue, caller_frames: usize) -> Result<PyValue, PyException> {
    copy_plain_at(value, caller_frames.saturating_add(1))
}

fn copy_plain_at(value: &PyValue, frame: usize) -> Result<PyValue, PyException> {
    enter(frame)?;
    // Comprehension frame + the recursive call.
    let child = frame.saturating_add(2);
    match value {
        PyValue::Dict(d) => {
            let mut out = PyDict::new();
            for (k, v) in d {
                out.insert(k.clone(), copy_plain_at(v, child)?);
            }
            Ok(PyValue::Dict(out))
        }
        PyValue::List(items) | PyValue::Tuple(items) => {
            Ok(PyValue::List(items.iter().map(|v| copy_plain_at(v, child)).collect::<Result<_, _>>()?))
        }
        // CATCH-ALL: scalars are returned as they are.
        other => Ok(other.clone()),
    }
}

/// `normalize_data(data)`: a plain copy of `data` with the values of case-insensitive
/// keys lowercased (strings, or strings inside lists).
///
/// # Errors
/// `RecursionError` for nesting deeper than Python allows from `caller_frames`.
pub fn normalize_data(data: &PyValue, caller_frames: usize) -> Result<PyValue, PyException> {
    normalize_data_at(data, caller_frames.saturating_add(1))
}

fn normalize_data_at(data: &PyValue, frame: usize) -> Result<PyValue, PyException> {
    enter(frame)?;
    match data {
        PyValue::Dict(d) => {
            let mut result = PyDict::new();
            for (key, value) in d {
                let new = if is_case_insensitive(key) {
                    match value {
                        // [_lower(_copy_plain(v)) for v in value]
                        PyValue::List(items) | PyValue::Tuple(items) => PyValue::List(
                            items
                                .iter()
                                .map(|v| copy_plain_at(v, frame.saturating_add(2)).map(lower))
                                .collect::<Result<_, _>>()?,
                        ),
                        // CATCH-ALL: any other value: _lower(_copy_plain(value))
                        other => lower(copy_plain_at(other, frame.saturating_add(1))?),
                    }
                } else {
                    normalize_data_at(value, frame.saturating_add(1))?
                };
                result.insert(key.clone(), new);
            }
            Ok(PyValue::Dict(result))
        }
        PyValue::List(items) | PyValue::Tuple(items) => Ok(PyValue::List(
            items.iter().map(|v| normalize_data_at(v, frame.saturating_add(2))).collect::<Result<_, _>>()?,
        )),
        // CATCH-ALL: scalars are returned as they are.
        other => Ok(other.clone()),
    }
}

/// `_lower_constraints(schema)`: every string `enum` member and `const` lowercased.
///
/// # Errors
/// `RecursionError` for nesting deeper than Python allows from `caller_frames`.
pub fn lower_constraints(schema: &PyValue, caller_frames: usize) -> Result<PyValue, PyException> {
    lower_constraints_at(schema, caller_frames.saturating_add(1))
}

fn lower_constraints_at(schema: &PyValue, frame: usize) -> Result<PyValue, PyException> {
    enter(frame)?;
    match schema {
        PyValue::Dict(d) => {
            let mut result = PyDict::new();
            for (key, value) in d {
                let key_str = key.0.as_str();
                let new = match (key_str, value) {
                    (Some("enum"), PyValue::List(items)) => PyValue::List(items.iter().cloned().map(lower).collect()),
                    (Some("const"), v) => lower(v.clone()),
                    // CATCH-ALL: every other key (and a non-list `enum`) recurses.
                    (_, v) => lower_constraints_at(v, frame.saturating_add(1))?,
                };
                result.insert(key.clone(), new);
            }
            Ok(PyValue::Dict(result))
        }
        PyValue::List(items) | PyValue::Tuple(items) => Ok(PyValue::List(
            items.iter().map(|v| lower_constraints_at(v, frame.saturating_add(2))).collect::<Result<_, _>>()?,
        )),
        // CATCH-ALL: scalars are returned as they are.
        other => Ok(other.clone()),
    }
}

/// `normalize_schema(schema)`: a copy of `schema` whose `enum`/`const` values under
/// case-insensitive properties are lowercased.
///
/// # Errors
/// `RecursionError` for nesting deeper than Python allows from `caller_frames`.
pub fn normalize_schema(schema: &PyValue, caller_frames: usize) -> Result<PyValue, PyException> {
    normalize_schema_at(schema, caller_frames.saturating_add(1))
}

fn normalize_schema_at(schema: &PyValue, frame: usize) -> Result<PyValue, PyException> {
    enter(frame)?;
    match schema {
        PyValue::Dict(d) => {
            let mut result = PyDict::new();
            for (key, value) in d {
                let new = match (key.0.as_str(), value) {
                    (Some("properties"), PyValue::Dict(props)) => {
                        // Dict comprehension frame + the call.
                        let child = frame.saturating_add(2);
                        let mut out = PyDict::new();
                        for (prop, sub) in props {
                            let v = if is_case_insensitive(prop) {
                                lower_constraints_at(sub, child)?
                            } else {
                                normalize_schema_at(sub, child)?
                            };
                            out.insert(prop.clone(), v);
                        }
                        PyValue::Dict(out)
                    }
                    // CATCH-ALL: every other key (and a non-mapping `properties`) recurses.
                    (_, v) => normalize_schema_at(v, frame.saturating_add(1))?,
                };
                result.insert(key.clone(), new);
            }
            Ok(PyValue::Dict(result))
        }
        PyValue::List(items) | PyValue::Tuple(items) => Ok(PyValue::List(
            items.iter().map(|v| normalize_schema_at(v, frame.saturating_add(2))).collect::<Result<_, _>>()?,
        )),
        // CATCH-ALL: scalars are returned as they are.
        other => Ok(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpact_pyshim::py_fmt::repr;

    fn s(x: &str) -> PyValue {
        PyValue::Str(x.to_owned())
    }

    fn dict(items: Vec<(&str, PyValue)>) -> PyValue {
        PyValue::Dict(items.into_iter().map(|(k, v)| (PyKey::str(k), v)).collect())
    }

    #[test]
    fn data_lowercases_connection_values_only() {
        let data = dict(vec![
            ("connection", s("LOCAL")),
            ("Connection", s("KEEP")),
            ("connections", PyValue::Tuple(vec![s("A"), PyValue::List(vec![s("B")])])),
            ("other", dict(vec![("connection_type", s("SSH"))])),
        ]);
        let out = normalize_data(&data, 7).unwrap();
        assert_eq!(
            repr(&out),
            "{'connection': 'local', 'Connection': 'KEEP', 'connections': ['a', ['B']], 'other': {'connection_type': 'ssh'}}"
        );
    }

    #[test]
    fn schema_lowercases_constraints_under_properties() {
        let schema = dict(vec![(
            "properties",
            dict(vec![
                ("connection", dict(vec![("enum", PyValue::List(vec![s("Local"), PyValue::Int(1)])), ("const", s("X"))])),
                ("other", dict(vec![("enum", PyValue::List(vec![s("Keep")]))])),
            ]),
        )]);
        let out = normalize_schema(&schema, 7).unwrap();
        assert_eq!(
            repr(&out),
            "{'properties': {'connection': {'enum': ['local', 1], 'const': 'x'}, 'other': {'enum': ['Keep']}}}"
        );
    }

    #[test]
    fn recursion_thresholds_match_the_oracle() {
        let nest = |n: usize, list: bool| {
            let mut v = s("X");
            for _ in 0..n {
                v = if list { PyValue::List(vec![v]) } else { dict(vec![("k", v)]) };
            }
            v
        };
        let run = |f: &dyn Fn() -> Result<PyValue, PyException>| f().is_ok();
        std::thread::Builder::new()
            .stack_size(cpact_pyshim::MIN_STACK_BYTES)
            .spawn(move || {
                // Oracle (caller frame 9 = c+1 of the capture's caller 8): list 493, dict 986.
                assert!(run(&|| normalize_data(&nest(493, true), 9)));
                assert!(!run(&|| normalize_data(&nest(494, true), 9)));
                assert!(run(&|| normalize_data(&nest(986, false), 9)));
                assert!(!run(&|| normalize_data(&nest(987, false), 9)));
                let e = normalize_data(&nest(987, false), 9).unwrap_err();
                assert_eq!(e.to_string(), RECURSION_MESSAGE);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
