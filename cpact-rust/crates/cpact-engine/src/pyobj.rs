// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python helpers shared by the engine modules: dict-like access on recipe values with
//! Python's exception texts, Python objects that are not plain data ([`Obj`]: test
//! steps, connections, Docker executors) and their `repr()`, the engine's `time`
//! module ([`time`], [`sleep`]) and `ocptv` exception conversion.

use std::sync::{Arc, Mutex, PoisonError};

use cpact_connections::logic::base_connection::ConnectionInterface;
use cpact_connections::logic::docker_executor::DockerExecutor;
use cpact_connections::logic::sys_api::{RealSys, SysApi};
use cpact_pylibs::ocptv::{OcptvError, TestStep};
use cpact_pyshim::py_builtins::hash_key;
use cpact_pyshim::py_exception::{PyException, ToPyException};
use cpact_pyshim::py_fmt;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use indexmap::IndexMap;

// ---------------------------------------------------------------------------------------
// time
// ---------------------------------------------------------------------------------------

/// The engine's `time` module (`time.time`, `time.sleep`); `None` = [`RealSys`].
static SYS: Mutex<Option<Arc<dyn SysApi>>> = Mutex::new(None);

/// Install the `time` implementation the engine uses (`None` = the real clock and
/// `std::thread::sleep`). Tests script `time.sleep` with it, as the oracle capture
/// patches `time.sleep`.
pub fn set_sys(sys: Option<Arc<dyn SysApi>>) {
    *SYS.lock().unwrap_or_else(PoisonError::into_inner) = sys;
}

fn sys() -> Arc<dyn SysApi> {
    SYS.lock().unwrap_or_else(PoisonError::into_inner).clone().unwrap_or_else(|| Arc::new(RealSys))
}

/// `time.time()`.
#[must_use]
pub fn time() -> f64 {
    sys().time()
}

/// `time.sleep(secs)`.
///
/// # Errors
/// `ValueError`/`OverflowError` for invalid durations, as CPython.
pub fn sleep(secs: f64) -> Result<(), PyException> {
    sys().sleep(secs)
}

// ---------------------------------------------------------------------------------------
// test steps
// ---------------------------------------------------------------------------------------

/// An `ocptv` `TestStep` with the `step_details` attribute CPACT sets on it
/// (`scenario_step.__setattr__("step_details", step)`). Clones share the step.
#[derive(Debug, Clone)]
pub struct ScenarioStep {
    /// The `ocptv` step.
    pub step: TestStep,
    /// `scenario_step.step_details`: the recipe's step value (a dict in valid recipes).
    pub step_details: PyValue,
}

impl ScenarioStep {
    /// `repr(scenario_step)` (decision D4).
    #[must_use]
    pub fn py_repr(&self) -> String {
        self.step.py_repr()
    }
}

// ---------------------------------------------------------------------------------------
// objects
// ---------------------------------------------------------------------------------------

/// A Python object the engine keeps in its context dicts.
#[derive(Clone)]
pub enum Obj {
    /// Plain data.
    Py(PyValue),
    /// An `ocptv` test step (with `step_details`).
    Step(ScenarioStep),
    /// A connection object (`ConnectionFactory.get_connection(...)`).
    Connection(Arc<dyn ConnectionInterface>),
    /// A `DockerExecutor`.
    Docker(Arc<DockerExecutor>),
    /// A dict holding any of these.
    Dict(ObjDict),
}

/// A Python dict whose values may be [`Obj`]s (insertion ordered).
pub type ObjDict = IndexMap<PyKey, Obj>;

impl std::fmt::Debug for Obj {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.py_repr())
    }
}

impl Obj {
    /// `None`.
    #[must_use]
    pub const fn none() -> Self {
        Self::Py(PyValue::None)
    }

    /// `bool(x)`: objects without `__bool__`/`__len__` are true; dicts by length.
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Py(v) => v.is_truthy(),
            Self::Dict(d) => !d.is_empty(),
            Self::Step(_) | Self::Connection(_) | Self::Docker(_) => true,
        }
    }

    /// `repr(x)`.
    #[must_use]
    pub fn py_repr(&self) -> String {
        match self {
            Self::Py(v) => py_fmt::repr(v),
            Self::Step(s) => s.py_repr(),
            Self::Connection(c) => c.py_repr(),
            Self::Docker(d) => {
                let addr = Arc::as_ptr(d).addr();
                format!(
                    "<cpact.utils.docker_executor.DockerExecutor object at {}>",
                    cpact_pyshim::py_sys::format_address(addr)
                )
            }
            Self::Dict(d) => obj_dict_repr(d),
        }
    }

    /// `str(x)` (`repr` for everything but plain data).
    #[must_use]
    pub fn py_str(&self) -> String {
        match self {
            Self::Py(v) => py_fmt::str(v),
            // CATCH-ALL: objects and dicts print their repr.
            _ => self.py_repr(),
        }
    }

    /// The plain value, or `None` for an object.
    #[must_use]
    pub fn as_py(&self) -> Option<&PyValue> {
        match self {
            Self::Py(v) => Some(v),
            // CATCH-ALL: not plain data.
            _ => None,
        }
    }

    /// `type(x).__name__`.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Py(v) => v.type_name(),
            Self::Step(_) => "TestStep",
            Self::Connection(c) => c.class_name(),
            Self::Docker(_) => "DockerExecutor",
            Self::Dict(_) => "dict",
        }
    }
}

/// `repr(d)` of a dict with [`Obj`] values.
#[must_use]
pub fn obj_dict_repr(d: &ObjDict) -> String {
    let items: Vec<String> = d.iter().map(|(k, v)| format!("{}: {}", py_fmt::repr(&k.0), v.py_repr())).collect();
    format!("{{{}}}", items.join(", "))
}

/// `obj.get(key, default)` on an [`ObjDict`] with a `str` key.
#[must_use]
pub fn obj_get(d: &ObjDict, key: &str) -> Option<Obj> {
    d.get(&StrKey(key)).cloned()
}

// ---------------------------------------------------------------------------------------
// dict-like access with Python's exceptions
// ---------------------------------------------------------------------------------------

/// `hash(x)` for use as a dict key (`TypeError: unhashable type: 'list'`).
///
/// # Errors
/// `TypeError` for unhashable values.
pub fn key_of(v: &PyValue) -> Result<PyKey, PyException> {
    hash_key(v).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))
}

/// `AttributeError: '<type>' object has no attribute '<attr>'`.
#[must_use]
pub fn attribute_error(v: &PyValue, attr: &str) -> PyException {
    cpact_pyshim::py_ops::attribute_error(v, attr)
}

/// `d.get(key, default)` where `d` must be a dict (`AttributeError` otherwise).
///
/// # Errors
/// `AttributeError: '<type>' object has no attribute 'get'`.
pub fn get_or(d: &PyValue, key: &str, default: PyValue) -> Result<PyValue, PyException> {
    match d {
        PyValue::Dict(map) => Ok(map.get(&StrKey(key)).cloned().unwrap_or(default)),
        // CATCH-ALL: only dicts have `.get`.
        other => Err(attribute_error(other, "get")),
    }
}

/// `d.get(key)`.
///
/// # Errors
/// See [`get_or`].
pub fn get(d: &PyValue, key: &str) -> Result<PyValue, PyException> {
    get_or(d, key, PyValue::None)
}

/// `d[key]` for a `str` key, with Python's `KeyError`/`TypeError` texts.
///
/// # Errors
/// `KeyError('key')`; `TypeError` for non-subscriptable values or sequence indices.
pub fn getitem(d: &PyValue, key: &str) -> Result<PyValue, PyException> {
    match d {
        PyValue::Dict(map) => {
            map.get(&StrKey(key)).cloned().ok_or_else(|| PyException::builtin("KeyError", py_fmt::str_repr(key)))
        }
        PyValue::Str(_) => Err(PyException::builtin("TypeError", "string indices must be integers, not 'str'")),
        PyValue::List(_) | PyValue::Tuple(_) => Err(PyException::builtin(
            "TypeError",
            format!("{} indices must be integers or slices, not str", d.type_name()),
        )),
        // CATCH-ALL: not subscriptable.
        other => Err(PyException::builtin("TypeError", format!("'{}' object is not subscriptable", other.tp_name()))),
    }
}

/// `str(x)` (f-string field).
#[must_use]
pub fn fstr(v: &PyValue) -> String {
    py_fmt::str(v)
}

/// A Python `str` value.
#[must_use]
pub fn s(v: &str) -> PyValue {
    PyValue::Str(v.to_owned())
}

/// A dict literal with `str` keys, in order.
#[must_use]
pub fn dict(items: Vec<(&str, PyValue)>) -> PyDict {
    items.into_iter().map(|(k, v)| (PyKey::str(k), v)).collect()
}

/// `x in d` for a `str` key on a value that must support `in`.
///
/// # Errors
/// `TypeError` for non-containers.
pub fn contains(container: &PyValue, item: &str) -> Result<bool, PyException> {
    cpact_pyshim::py_ops::py_contains(container, &s(item))
}

/// `a == b` with `str` on one side (Python `==`).
#[must_use]
pub fn eq_str(v: &PyValue, text: &str) -> bool {
    matches!(v, PyValue::Str(x) if x == text)
}

/// `x[:n]` for a value (`str`, `list`, `tuple`), with Python's `TypeError` otherwise.
///
/// # Errors
/// `TypeError: unhashable type: 'slice'` for dicts, `'<type>' object is not
/// subscriptable` for scalars.
pub fn slice_prefix(v: &PyValue, n: i64) -> Result<PyValue, PyException> {
    use cpact_pyshim::py_index::{py_slice, py_str_slice};
    match v {
        PyValue::Str(x) => Ok(PyValue::Str(py_str_slice(x, None, Some(n)).to_owned())),
        PyValue::List(items) => Ok(PyValue::List(py_slice(items, None, Some(n)).to_vec())),
        PyValue::Tuple(items) => Ok(PyValue::Tuple(py_slice(items, None, Some(n)).to_vec())),
        PyValue::Dict(_) => Err(PyException::builtin("TypeError", "unhashable type: 'slice'")),
        // CATCH-ALL: scalars are not subscriptable.
        other => Err(PyException::builtin("TypeError", format!("'{}' object is not subscriptable", other.tp_name()))),
    }
}

// ---------------------------------------------------------------------------------------
// ocptv
// ---------------------------------------------------------------------------------------

/// The Python exception an `ocptv` call raised.
#[must_use]
pub fn ocptv_exception(e: &OcptvError) -> PyException {
    match e {
        OcptvError::TypeCheck(_) => PyException::new("ocptv.output.runtime_checks", e.py_type_name(), e.to_string()),
        // CATCH-ALL: the other classes are builtins (RuntimeError, TypeError, ValueError,
        // RecursionError, OverflowError, the writer's OSError family).
        _ => PyException::builtin(e.py_type_name(), e.to_string()),
    }
}

/// `?`-friendly conversion of `ocptv` results.
pub trait OcptvResultExt<T> {
    /// Map the error to its Python exception.
    ///
    /// # Errors
    /// The converted exception.
    fn py(self) -> Result<T, PyException>;
}

impl<T> OcptvResultExt<T> for Result<T, OcptvError> {
    fn py(self) -> Result<T, PyException> {
        self.map_err(|e| ocptv_exception(&e))
    }
}

/// `with step.scope(): body` (`ocptv` `TestStep.scope()`): start, the body, then the
/// `COMPLETE` end on a normal exit (including `break`, the `Ok` value here). Any other
/// exception passes through without an end artifact (CPACT never raises
/// `TestStepError`).
///
/// # Errors
/// The start/end errors or the body's error.
pub fn scoped<T>(step: &TestStep, body: impl FnOnce() -> Result<T, PyException>) -> Result<T, PyException> {
    step.start().py()?;
    let value = body()?;
    step.end(cpact_pylibs::ocptv::TestStatus::Complete).py()?;
    Ok(value)
}

/// `?`-friendly conversion of library errors with [`ToPyException`].
pub trait PyResultExt<T> {
    /// Map the error to its Python exception.
    ///
    /// # Errors
    /// The converted exception.
    fn py(self) -> Result<T, PyException>;
}

impl<T, E: ToPyException> PyResultExt<T> for Result<T, E> {
    fn py(self) -> Result<T, PyException> {
        self.map_err(|e| e.to_py_exception())
    }
}

/// `StopIteration`-free iteration helper: Python's `for x in v`.
///
/// # Errors
/// `TypeError: '<type>' object is not iterable`.
pub fn iterate(v: &PyValue) -> Result<Vec<PyValue>, PyException> {
    cpact_pyshim::py_ops::py_iter(v)
}

/// `x > other` for a float `x` (`float.__gt__`, then the reflected `__lt__`).
///
/// # Errors
/// `TypeError: '>' not supported between instances of 'float' and '<type>'`.
pub fn float_gt(x: f64, other: &PyValue) -> Result<bool, PyException> {
    match other {
        PyValue::Float(f) => Ok(x > *f),
        PyValue::Int(i) => Ok(cpact_pyshim::py_ops::PyInt::from_i64(*i).cmp_f64(x) == Some(std::cmp::Ordering::Less)),
        PyValue::Bool(b) => Ok(x > f64::from(u8::from(*b))),
        PyValue::BigInt(_) => Ok(cpact_pyshim::py_ops::PyInt::of(other)
            .and_then(|n| n.cmp_f64(x))
            .is_some_and(|o| o == std::cmp::Ordering::Less)),
        // CATCH-ALL: not a number.
        _ => Err(PyException::builtin(
            "TypeError",
            format!("'>' not supported between instances of 'float' and '{}'", other.tp_name()),
        )),
    }
}

/// `dict(items)` helper keeping insertion order with Python key semantics.
#[must_use]
pub fn obj_dict(items: Vec<(&str, Obj)>) -> ObjDict {
    let mut d: ObjDict = IndexMap::new();
    for (k, v) in items {
        d.insert(PyKey::str(k), v);
    }
    d
}
