// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Helpers shared by the executors: connection lookup with Python's argument errors,
//! `CustomExceptionHandler.print_exception` inside an `except` block, `traceback`
//! output and `ocptv` step logging.

use std::sync::Arc;

use cpact_connections::logic::base_connection::ConnectionInterface;
use cpact_connections::logic::connection_factory::ConnectionFactory;
use cpact_pylibs::ocptv::LogSeverity;
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_sys;
use cpact_pyshim::value::PyValue;
use cpact_utils::custom_exception_handler::CustomExceptionHandler;

use crate::pyobj::{OcptvResultExt as _, ScenarioStep, fstr};

/// `ConnectionFactory.get_instance().get_connection(connection_name, connection_type)`
/// for recipe values: the cache key is `f"{name}_{type}"`; a miss with non-`str`
/// arguments raises what `create_connection` raises first (`self.config.get(name)`
/// hashes the name, then `_resolve_type_key` calls `connection_type.lower()` and
/// `connection_name.lower()`).
///
/// # Errors
/// `TypeError`/`AttributeError` for invalid arguments; what `create_connection` raises.
pub fn get_connection(name: &PyValue, ctype: &PyValue) -> Result<Arc<dyn ConnectionInterface>, PyException> {
    let factory = ConnectionFactory::instance();
    let (name_s, type_s) = (fstr(name), fstr(ctype));
    let key = format!("{name_s}_{type_s}");
    if factory.connection_keys().contains(&key) {
        return factory.get_connection(&name_s, &type_s);
    }
    match (name, ctype) {
        (PyValue::Str(n), PyValue::Str(t)) => factory.get_connection(n, t),
        // `self.config.get` is looked up before the name is hashed (non-dict config).
        _ if factory.config().as_dict().is_none() => Err(cpact_pyshim::py_ops::attribute_error(&factory.config(), "get")),
        _ if !name.is_hashable() => {
            Err(PyException::builtin("TypeError", format!("unhashable type: '{}'", name.tp_name())))
        }
        (_, PyValue::Str(_)) => Err(cpact_pyshim::py_ops::attribute_error(name, "lower")),
        // CATCH-ALL: `connection_type.lower()` fails first.
        _ => Err(cpact_pyshim::py_ops::attribute_error(ctype, "lower")),
    }
}

/// `CustomExceptionHandler.print_exception(e)` inside `except ... as e:` (an exception
/// it raises has `e` as context).
///
/// # Errors
/// What printing raises.
pub fn print_exception(e: &PyException) -> Result<(), PyException> {
    CustomExceptionHandler::print_exception(e).map_err(|x| x.with_context(e.clone()))
}

/// `"".join(traceback.format_exception(type(e), e, e.__traceback__))`.
#[must_use]
pub fn format_traceback(e: &PyException) -> String {
    e.format_traceback()
}

/// `traceback.print_exc()` while handling `e`: each chunk printed to `sys.stderr`
/// with `print(line, file=sys.stderr, end="")`.
///
/// # Errors
/// What writing to `sys.stderr` raises (with `e` as context).
pub fn print_exc(e: &PyException) -> Result<(), PyException> {
    for chunk in e.traceback_chunks() {
        py_sys::stderr().write(&chunk).map_err(|x| PyException::from(x).with_context(e.clone()))?;
    }
    Ok(())
}

/// `scenario_step.add_log(severity, message)`.
///
/// # Errors
/// `ocptv` type checks and writer errors.
#[track_caller]
pub fn add_log(step: &ScenarioStep, severity: LogSeverity, message: impl Into<String>) -> Result<(), PyException> {
    step.step.add_log(severity, message.into()).py()
}
