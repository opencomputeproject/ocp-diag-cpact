// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/validators/*`.

pub mod schema_validator;
pub mod validate_config_schema;
pub mod validate_scenario_schema;

use cpact_pylibs::jsonschema::ValidationError;
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::value::PyValue;

/// `" : ".join(str(p) for p in error.absolute_path)`.
pub(crate) fn error_path(error: &ValidationError<'_>) -> String {
    error.absolute_path.iter().map(cpact_pylibs::jsonschema::PathElem::py_str).collect::<Vec<_>>().join(" : ")
}

/// `obj.get(key, default)`: a dict lookup, or `AttributeError` for any other object
/// (`type_name` gives `type(obj).__name__` for the loader that produced `obj`).
pub(crate) fn get_or(
    obj: &PyValue,
    key: &str,
    default: PyValue,
    type_name: fn(&PyValue) -> &'static str,
) -> Result<PyValue, PyException> {
    match obj {
        PyValue::Dict(_) => Ok(obj.get(key).cloned().unwrap_or(default)),
        other => Err(PyException::builtin(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", type_name(other)),
        )),
    }
}

/// `type(x).__name__` for a value built by ruamel's round-trip constructor:
/// `CommentedMap`, `CommentedSeq`, `ScalarFloat`, and `TimeStamp` for a timestamp written
/// with `T`/`t` or a numeric zone (`PyDateTime::ruamel`); other scalars keep their builtin
/// names (a `Z`-zoned timestamp is a plain `datetime`).
/// Approximation: anchored booleans (`ScalarBoolean`), underscored/hex/octal/binary ints
/// (`ScalarInt`, `HexInt`, ...) and block/quoted scalar strings
/// (`LiteralScalarString`, ...) are not distinguished by the value model.
pub(crate) fn ruamel_type_name(v: &PyValue) -> &'static str {
    match v {
        PyValue::Dict(_) => "CommentedMap",
        PyValue::List(_) => "CommentedSeq",
        PyValue::Float(_) => "ScalarFloat",
        PyValue::DateTime(dt) if dt.ruamel.is_some_and(|r| r.timestamp) => "TimeStamp",
        // CATCH-ALL: other values are plain builtins in the round-trip constructor.
        other => other.type_name(),
    }
}
