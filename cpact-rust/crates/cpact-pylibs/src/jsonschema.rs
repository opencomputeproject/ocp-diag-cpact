// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of `jsonschema` 4.26.0 `Draft7Validator` as CPACT uses it
//! (`Draft7Validator(schema).iter_errors(instance)`, then
//! `sorted(..., key=lambda e: e.path)` and `error.message` / `error.absolute_path`).
//!
//! Python references:
//! * `cpact/schema_checker/validators/validate_config_schema.py:54-56`
//! * `cpact/schema_checker/validators/validate_scenario_schema.py:159-162`, `:297-298`
//! * library: `jsonschema/validators.py` (`create`, `iter_errors`, `descend`, `evolve`,
//!   `is_valid`, `_validate_reference`, `validator_for`), `jsonschema/_keywords.py`,
//!   `jsonschema/_legacy_keywords.py`, `jsonschema/_utils.py`, `jsonschema/_types.py`,
//!   `jsonschema/exceptions.py`, `referencing/_core.py`, `referencing/jsonschema.py`,
//!   `jsonschema_specifications/_core.py`, CPython 3.11.9 `urllib/parse.py`.
//!
//! Behaviour reproduced:
//! * every keyword of drafts 3 to 2020-12 (`format` asserts nothing:
//!   `Draft7Validator(schema)` has no format checker), `$ref` ignoring its siblings
//!   (drafts 3 to 7), error order of the generator chain,
//!   `schema_path` / `path` bookkeeping including the false-schema quirk (no path),
//!   `context` of `anyOf` / `oneOf`;
//! * Python semantics: `type` checks (`bool` is not an integer/number, integral floats are
//!   integers, tuples are not arrays), `equal`/`uniq` (bools apart from 0/1), `re.search`
//!   through [`cpact_pyshim::py_re`], `repr` through [`cpact_pyshim::py_fmt`];
//! * the exceptions Python raises on odd input (`TypeError` for non-string keys under
//!   `patternProperties`, malformed schema values, unresolvable `$ref`s, ...), and the
//!   `TypeError` of `sorted(errors, key=lambda e: e.path)` when paths mix `int` and `str`
//!   at the same position, met at the same comparison as CPython 3.11's `list.sort`;
//! * the lazy generator semantics: `is_valid` stops at the first error, so exceptions
//!   after it are not raised;
//! * `RecursionError`: Python's frame count is modelled (one frame per generator in the
//!   chain plus [`TRANSIENT_FRAMES`]) against the default limit of 1000;
//! * `$ref` resolution as `referencing` 0.37.0 does it: URI joining (`urllib.parse`),
//!   the root registered under its `$id` (or `""`), the lazy registry crawl for `$id`s and
//!   anchors, and the bundled metaschemas and vocabularies of jsonschema-specifications
//!   2025.9.1 (drafts 3, 4, 6, 7, 2019-09, 2020-12: whole documents, JSON pointers,
//!   anchors, `$dynamicRef` / `$recursiveRef` dynamic scope);
//! * `evolve`'s class switch: a (sub)schema whose `$schema` names another draft is
//!   validated by that draft's validator (`Draft3Validator` ... `Draft202012Validator`,
//!   keywords and type checker), as Python's `validator_for` does;
//! * remote references as they behave offline: `Unresolvable(ref)` (Python fetches
//!   http(s)/ftp URLs when the network is up; the port never does);
//! * the `FutureWarning`s `re` prints for data-supplied patterns, attributed to the
//!   jsonschema line that calls `re.search` (D12: file name relative to `site-packages`).
//!
//! Not reproduced (see `tests/jsonschema_cases.rs` ACCEPTED): `$ref`s to `data:` and
//! `file:` URLs, which Python's `urlopen` reads locally, return
//! [`JsonSchemaError::Unsupported`]. `additionalProperties` extras are descended in
//! instance order (Python: `set` order, randomised per process for `str` keys; the sorted
//! errors are identical). The `RecursionError` message suffix and rpds' `PanicException`
//! at the overflow point are not modelled (the depth is). The Python frame model of the
//! 2019-09 / 2020-12 `unevaluated*` helpers (`find_evaluated_*`) is not calibrated.
//!
//! Stack: recursion is bounded by the modelled Python frame limit; the deepest case
//! needs < 4 MiB in a debug build, so callers run on `cpact_pyshim::MIN_STACK_BYTES`.

mod engine;
mod pyops;
mod refs;
mod urlparse;

use cpact_pyshim::py_fmt;
use cpact_pyshim::py_re::ReError;
use cpact_pyshim::py_sort::py_list_sort;
use cpact_pyshim::value::PyValue;
use std::collections::VecDeque;
use std::fmt;

/// CPython's default recursion limit (`sys.getrecursionlimit()`).
pub const PY_RECURSION_LIMIT: usize = 1000;

/// Python frames above the deepest generator frame at the point CPython overflows
/// (attribute lookups, `evolve`, `is_type`, the resolver). Calibrated against the oracle
/// (`tests/data/jsonschema/cases.json`, "recursion" group).
pub const TRANSIENT_FRAMES: usize = 5;

/// Python frames on the stack when CPACT calls `sorted(validator.iter_errors(...))`,
/// counted from `main.py`'s module frame to the calling method inclusive (measured with
/// the oracle): `--schema_check`: `validate_schema` 7, `validate_map_schema` 8; a run
/// with schema checking: `validate_schema` 8, `validate_map_schema` 9 (one more per
/// nested `invoke_scenario` level). [`Draft7Validator::iter_errors`] uses 8; callers that
/// know their path pass the exact value to [`Draft7Validator::iter_errors_at_depth`].
pub const CPACT_CALLER_FRAMES: usize = 8;

/// An element of `error.path` / `error.schema_path`: a `str` or `int` in Python (or any
/// hashable dict key the instance used).
#[derive(Debug, Clone, Copy)]
pub enum PathElem<'a> {
    /// A key object (from the instance or the schema).
    Key(&'a PyValue),
    /// A list index or `allOf`/`anyOf`/`oneOf`/`items` position.
    Index(usize),
    /// A keyword name (`schema_path` only), or `"then"` / `"else"`.
    Keyword(&'static str),
}

impl PathElem<'_> {
    /// The element as a Python value.
    #[must_use]
    pub fn to_value(&self) -> PyValue {
        match self {
            Self::Key(v) => (*v).clone(),
            Self::Index(i) => PyValue::Int(i64::try_from(*i).unwrap_or(i64::MAX)),
            Self::Keyword(k) => PyValue::Str((*k).to_owned()),
        }
    }

    /// `str(elem)`: what CPACT joins with `" : "`.
    #[must_use]
    pub fn py_str(&self) -> String {
        match self {
            Self::Key(v) => py_fmt::str(v),
            Self::Index(i) => i.to_string(),
            Self::Keyword(k) => (*k).to_owned(),
        }
    }

    /// `repr(elem)`.
    #[must_use]
    pub fn py_repr(&self) -> String {
        match self {
            Self::Key(v) => py_fmt::repr(v),
            Self::Index(i) => i.to_string(),
            Self::Keyword(k) => py_fmt::str_repr(k),
        }
    }
}

impl fmt::Display for PathElem<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.py_str())
    }
}

/// A Python `deque` of path elements.
pub type Path<'a> = VecDeque<PathElem<'a>>;

/// `jsonschema.exceptions.ValidationError`.
#[derive(Debug, Clone)]
pub struct ValidationError<'a> {
    /// `error.message`
    pub message: String,
    /// `error.path` (== `error.relative_path`)
    pub path: Path<'a>,
    /// `error.schema_path` (== `error.relative_schema_path`)
    pub schema_path: Path<'a>,
    /// `error.absolute_path` (prefixed with the parents' paths for `context` errors)
    pub absolute_path: Path<'a>,
    /// `error.absolute_schema_path`
    pub absolute_schema_path: Path<'a>,
    /// `error.validator`: the keyword, `None` for a `false` schema.
    pub validator: Option<&'static str>,
    /// `error.validator_value` (Python `None` for a `false` schema)
    pub validator_value: &'a PyValue,
    /// `error.instance`
    pub instance: &'a PyValue,
    /// `error.schema`
    pub schema: &'a PyValue,
    /// `error.context` (`anyOf` / `oneOf` sub-errors)
    pub context: Vec<ValidationError<'a>>,
    /// Whether `_set` has filled `validator`..`schema` (Python's `_unset` sentinel).
    pub(crate) is_set: bool,
}

impl ValidationError<'_> {
    /// `repr(error)`: `<ValidationError: 'message'>`.
    #[must_use]
    pub fn py_repr(&self) -> String {
        format!("<ValidationError: {}>", py_fmt::str_repr(&self.message))
    }
}

/// An exception raised while validating (Python would propagate it out of
/// `sorted(validator.iter_errors(...))`).
#[derive(Debug, Clone, thiserror::Error)]
pub enum JsonSchemaError {
    /// `TypeError`
    #[error("{0}")]
    TypeError(String),
    /// `AttributeError`
    #[error("{0}")]
    AttributeError(String),
    /// `ValueError`
    #[error("{0}")]
    ValueError(String),
    /// `ZeroDivisionError`
    #[error("{0}")]
    ZeroDivisionError(String),
    /// `OverflowError`
    #[error("{0}")]
    OverflowError(String),
    /// `RecursionError`
    #[error("{0}")]
    RecursionError(String),
    /// `jsonschema.exceptions.UnknownType`. `Display` is `str(e)`; exact when both
    /// `repr`s fit `pprint`'s 72-column width (longer ones are not re-wrapped).
    #[error("{0}")]
    UnknownType(String),
    /// `jsonschema.exceptions._WrappedReferencingError`; `Display` is
    /// `"{type(wrapped).__name__}: {wrapped}"`.
    #[error("{0}")]
    Referencing(String),
    /// `referencing.exceptions.NoSuchResource` (a `KeyError`, not wrapped by
    /// `_validate_reference`); `Display` is `str(e)` (the `repr` of the URI).
    #[error("{0}")]
    NoSuchResource(String),
    /// An error raised by `re` (`re.error`, ...).
    #[error(transparent)]
    Re(#[from] ReError),
    /// Python would do something this port does not reproduce.
    #[error("unsupported by the jsonschema port: {0}")]
    Unsupported(String),
}

impl JsonSchemaError {
    /// `type(e).__name__` of the Python exception (`None` when there is no counterpart).
    #[must_use]
    pub fn python_type(&self) -> Option<&'static str> {
        match self {
            Self::TypeError(_) => Some("TypeError"),
            Self::AttributeError(_) => Some("AttributeError"),
            Self::ValueError(_) => Some("ValueError"),
            Self::ZeroDivisionError(_) => Some("ZeroDivisionError"),
            Self::OverflowError(_) => Some("OverflowError"),
            Self::RecursionError(_) => Some("RecursionError"),
            Self::UnknownType(_) => Some("UnknownType"),
            Self::Referencing(_) => Some("_WrappedReferencingError"),
            Self::NoSuchResource(_) => Some("NoSuchResource"),
            Self::Re(e) => e.python_type(),
            Self::Unsupported(_) => None,
        }
    }
}

impl cpact_pyshim::py_exception::ToPyException for JsonSchemaError {
    /// The Python exception (`jsonschema.exceptions.UnknownType`, ...). `Unsupported` (a
    /// schema feature the port does not reproduce) has no Python counterpart: reported as
    /// `RuntimeError` (UNVERIFIED divergence). Moved from `cpact_schema::pycompat`.
    fn to_py_exception(&self) -> cpact_pyshim::py_exception::PyException {
        use cpact_pyshim::py_exception::PyException;
        match self {
            Self::UnknownType(m) => PyException::new("jsonschema.exceptions", "UnknownType", m.clone()),
            Self::Referencing(m) => PyException::new("jsonschema.exceptions", "_WrappedReferencingError", m.clone()),
            Self::NoSuchResource(m) => PyException::new("referencing.exceptions", "NoSuchResource", m.clone()),
            Self::Re(r) => cpact_pyshim::py_re::re_exception(r),
            Self::Unsupported(m) => PyException::builtin("RuntimeError", m.clone()),
            other => PyException::builtin(other.python_type().unwrap_or("RuntimeError"), other.to_string()),
        }
    }
}

/// `jsonschema.Draft7Validator(schema)`.
#[derive(Debug, Clone)]
pub struct Draft7Validator {
    schema: PyValue,
}

impl Draft7Validator {
    /// `Draft7Validator(schema)`.
    ///
    /// # Errors
    /// What `__attrs_post_init__` raises for a schema that is neither a dict nor a bool
    /// (`AttributeError: 'list' object has no attribute 'get'`, ...) or has a non-string
    /// `$id`.
    pub fn new(schema: PyValue) -> Result<Self, JsonSchemaError> {
        engine::check_root(&schema)?;
        Ok(Self { schema })
    }

    /// The schema (`validator.schema`).
    #[must_use]
    pub fn schema(&self) -> &PyValue {
        &self.schema
    }

    /// `list(validator.iter_errors(instance))`, called from CPACT's stack depth
    /// ([`CPACT_CALLER_FRAMES`]).
    ///
    /// # Errors
    /// The exception Python raises while iterating (the errors yielded before it are
    /// discarded, as `sorted()` discards them).
    pub fn iter_errors<'a>(&'a self, instance: &'a PyValue) -> Result<Vec<ValidationError<'a>>, JsonSchemaError> {
        self.iter_errors_at_depth(instance, CPACT_CALLER_FRAMES)
    }

    /// [`Self::iter_errors`] with an explicit count of Python frames already on the
    /// stack (`len(inspect.stack(0))` at the call site).
    ///
    /// # Errors
    /// As [`Self::iter_errors`].
    pub fn iter_errors_at_depth<'a>(
        &'a self,
        instance: &'a PyValue,
        caller_frames: usize,
    ) -> Result<Vec<ValidationError<'a>>, JsonSchemaError> {
        engine::iter_errors(&self.schema, instance, caller_frames, false)
    }

    /// `validator.is_valid(instance)`.
    ///
    /// # Errors
    /// The exception Python raises before the first error is found.
    pub fn is_valid(&self, instance: &PyValue) -> Result<bool, JsonSchemaError> {
        // `is_valid` adds its own frame before `iter_errors`.
        engine::iter_errors(&self.schema, instance, CPACT_CALLER_FRAMES.saturating_add(1), true).map(|e| e.is_empty())
    }
}

/// `sorted(errors, key=lambda e: e.path)`: a stable sort with CPython 3.11's comparison
/// sequence, comparing paths as Python deques.
///
/// # Errors
/// `TypeError` when two paths are compared whose first differing elements have no
/// ordering (`'<' not supported between instances of 'int' and 'str'`).
pub fn sorted_by_path(errors: Vec<ValidationError<'_>>) -> Result<Vec<ValidationError<'_>>, JsonSchemaError> {
    let order = {
        let paths: Vec<&Path<'_>> = errors.iter().map(|e| &e.path).collect();
        let at = |i: usize| paths.get(i).copied();
        py_list_sort(paths.len(), &mut |i, j| match (at(i), at(j)) {
            (Some(a), Some(b)) => engine::deque_lt(a, b),
            // Invariant: indices come from 0..len.
            _ => Ok(false),
        })?
    };
    let mut slots: Vec<Option<ValidationError<'_>>> = errors.into_iter().map(Some).collect();
    Ok(order.into_iter().filter_map(|i| slots.get_mut(i).and_then(Option::take)).collect())
}
