// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython builtins over [`PyValue`] with CPython 3.11's semantics and messages:
//! `float(x)`, int → float conversion, `hash(x)` (dict-key hashability).
//!
//! Errors are [`BuiltinError`] (`Display` = `str(exc)`, [`BuiltinError::python_type`]);
//! callers convert into their crate's error enum or into a [`PyException`].
//!
//! Python reference: CPython v3.11.9 `Objects/floatobject.c` (`PyFloat_FromString`,
//! `float_new_impl`), `Objects/longobject.c` (`PyLong_AsDouble`), `Objects/object.c`
//! (`PyObject_Hash`).

use crate::py_exception::{PyException, ToPyException};
use crate::py_fmt::str_repr;
use crate::py_str::{is_decimal, is_space};
use crate::value::{PyKey, PyValue};

/// An exception raised by a builtin. `Display` is `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BuiltinError {
    /// `TypeError(msg)` (`float(None)`, `unhashable type: 'list'`).
    #[error("{0}")]
    Type(String),
    /// `ValueError(msg)` (`could not convert string to float: 'x'`).
    #[error("{0}")]
    Value(String),
    /// `OverflowError(msg)` (`int too large to convert to float`).
    #[error("{0}")]
    Overflow(String),
}

impl BuiltinError {
    /// The exception type as a traceback prints it.
    #[must_use]
    pub fn python_type(&self) -> &'static str {
        match self {
            Self::Type(_) => "TypeError",
            Self::Value(_) => "ValueError",
            Self::Overflow(_) => "OverflowError",
        }
    }
}

impl ToPyException for BuiltinError {
    fn to_py_exception(&self) -> PyException {
        PyException::builtin(self.python_type(), self.to_string())
    }
}

/// `float(n)` for an `int`: correctly rounded, ties to even (exact for |n| <= 2^53).
#[must_use]
pub fn int_to_float(n: i64) -> f64 {
    // hi * 2^32 is exact; adding lo rounds once, so the result is correctly rounded.
    let hi = i32::try_from(n.wrapping_shr(32)).unwrap_or(0);
    let lo = u32::try_from(n & 0xFFFF_FFFF).unwrap_or(0);
    f64::from(hi).mul_add(4_294_967_296.0, f64::from(lo))
}

/// `float(n)` for a `usize` count (`len(...)`).
#[must_use]
pub fn count_to_float(n: usize) -> f64 {
    int_to_float(i64::try_from(n).unwrap_or(i64::MAX))
}

/// `hash(x)` succeeds: the key for a dict/set lookup.
///
/// # Errors
/// `TypeError: unhashable type: 'list'` (the first unhashable element, depth first).
pub fn hash_key(v: &PyValue) -> Result<PyKey, BuiltinError> {
    match first_unhashable(v) {
        Some(name) => Err(BuiltinError::Type(format!("unhashable type: '{name}'"))),
        None => Ok(PyKey(v.clone())),
    }
}

fn first_unhashable(v: &PyValue) -> Option<&'static str> {
    match v {
        PyValue::List(_) | PyValue::Dict(_) => Some(v.type_name()),
        PyValue::Tuple(items) => items.iter().find_map(first_unhashable),
        // CATCH-ALL: every other PyValue variant is a hashable scalar.
        _ => None,
    }
}

/// `float(x)` (`PyNumber_Float`).
///
/// # Errors
/// CPython 3.11's `TypeError` / `ValueError` / `OverflowError`.
pub fn float(v: &PyValue) -> Result<f64, BuiltinError> {
    match v {
        PyValue::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        PyValue::Int(i) => Ok(int_to_float(*i)),
        PyValue::BigInt(digits) => match digits.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(f),
            // `parse` rounds correctly and overflows to inf exactly where CPython's
            // `PyLong_AsDouble` raises.
            Ok(_) | Err(_) => Err(BuiltinError::Overflow("int too large to convert to float".to_owned())),
        },
        PyValue::Float(f) => Ok(*f),
        PyValue::Str(s) => float_from_str(s)
            .ok_or_else(|| BuiltinError::Value(format!("could not convert string to float: {}", str_repr(s)))),
        PyValue::None
        | PyValue::List(_)
        | PyValue::Tuple(_)
        | PyValue::Dict(_)
        | PyValue::Date(_)
        | PyValue::DateTime(_) => Err(BuiltinError::Type(format!(
            "float() argument must be a string or a real number, not '{}'",
            v.tp_name()
        ))),
    }
}

/// `PyFloat_FromString`: `_PyUnicode_TransformDecimalAndSpaceToASCII`, ASCII whitespace
/// strip, `_Py_string_to_number_with_underscores`, then `_PyOS_ascii_strtod` (whose
/// grammar, including `inf`/`infinity`/`nan`, is the grammar of Rust's `f64::from_str`;
/// both round correctly). `None` where Python raises `ValueError`.
#[must_use]
pub fn float_from_str(s: &str) -> Option<f64> {
    let mut ascii = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            ascii.push(c);
        } else if is_space(c) {
            ascii.push(' ');
        } else if let Some(d) = decimal_value(c) {
            ascii.push(d);
        } else {
            ascii.push('?');
        }
    }
    let trimmed = ascii.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'));
    let cleaned = if trimmed.contains('_') { remove_underscores(trimmed)? } else { trimmed.to_owned() };
    cleaned.parse::<f64>().ok()
}

/// `_Py_string_to_number_with_underscores`: `_` only between two ASCII digits.
fn remove_underscores(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut prev = '\0';
    for c in s.chars() {
        if c == '_' {
            if !prev.is_ascii_digit() {
                return None;
            }
        } else {
            out.push(c);
            if prev == '_' && !c.is_ascii_digit() {
                return None;
            }
        }
        prev = c;
    }
    if prev == '_' { None } else { Some(out) }
}

/// `Py_UNICODE_TODECIMAL(c)` as an ASCII digit. Unicode guarantees `Nd` characters come
/// in contiguous runs of ten, 0 through 9, so the value is the offset from the start
/// of the run modulo 10.
pub(crate) fn decimal_value(c: char) -> Option<char> {
    if !is_decimal(c) {
        return None;
    }
    let cp = u32::from(c);
    let mut start = cp;
    while let Some(prev) = start.checked_sub(1).and_then(char::from_u32) {
        if !is_decimal(prev) {
            break;
        }
        start = u32::from(prev);
    }
    let offset = cp.checked_sub(start)?.checked_rem(10)?;
    char::from_digit(offset, 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_to_float_rounds_like_python() {
        assert_eq!(int_to_float(0), 0.0);
        assert_eq!(int_to_float(-7), -7.0);
        assert_eq!(int_to_float(9_007_199_254_740_993), 9_007_199_254_740_992.0);
        assert_eq!(int_to_float(i64::MAX), 9_223_372_036_854_775_808.0);
        assert_eq!(int_to_float(i64::MIN), -9_223_372_036_854_775_808.0);
    }

    #[test]
    fn float_strings() {
        assert_eq!(float_from_str("1_0e1_0"), Some(1e11));
        assert_eq!(float_from_str("\u{0661}_\u{0662}"), Some(12.0));
        assert_eq!(float_from_str("\u{1d7d9}"), Some(1.0));
        assert_eq!(float_from_str("\u{2003}-1.5\u{3000}"), Some(-1.5));
        assert_eq!(float_from_str("\x1c1"), None);
        assert_eq!(float_from_str("1e"), None);
        assert_eq!(float_from_str("_1"), None);
        assert_eq!(float_from_str("1._5"), None);
        assert!(float_from_str("InFiNiTy").is_some_and(f64::is_infinite));
        // Moved from cpact_pylibs::tabulate::pynum (tabulate's `float(str)` cases).
        assert_eq!(float_from_str(" 1e5 "), Some(100_000.0));
        assert_eq!(float_from_str("1_0.5"), Some(10.5));
        assert_eq!(float_from_str("1."), Some(1.0));
        assert_eq!(float_from_str(".5"), Some(0.5));
        assert_eq!(float_from_str("."), None);
        assert_eq!(float_from_str("1,000"), None);
        assert!(float_from_str("-Infinity").is_some_and(|f| f.is_infinite() && f < 0.0));
        assert!(float_from_str("nan").is_some_and(f64::is_nan));
        assert_eq!(float_from_str("1\x1f"), None);
    }

    #[test]
    fn errors_and_hashing() {
        assert_eq!(
            float(&PyValue::None).map_err(|e| (e.python_type(), e.to_string())),
            Err(("TypeError", "float() argument must be a string or a real number, not 'NoneType'".to_owned()))
        );
        let k = hash_key(&PyValue::Tuple(vec![PyValue::Int(1), PyValue::List(vec![])]));
        assert_eq!(k.map_err(|e| e.to_string()).err().as_deref(), Some("unhashable type: 'list'"));
    }
}
