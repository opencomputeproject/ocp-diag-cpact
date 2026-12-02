// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python object model for data that crosses CPACT's boundaries: parsed YAML/JSON,
//! values written to JSON, and values formatted into log lines.
//!
//! Dict keys follow Python's equality: `True == 1 == 1.0`, so `{1: "a", True: "b"}`
//! is `{1: 'b'}` (the first key object is kept, the value is replaced, the position
//! is unchanged), exactly as `IndexMap::insert` behaves.

use indexmap::IndexMap;
use std::hash::{Hash, Hasher};

/// A Python `datetime.date`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PyDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

/// A Python `datetime.datetime`. `utc_offset_seconds` is `None` for a naive value.
///
/// Equality and hashing ignore [`PyDateTime::ruamel`] (Python compares a `TimeStamp`
/// equal to the `datetime` with the same fields).
#[derive(Debug, Clone, Copy)]
pub struct PyDateTime {
    pub date: PyDate,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub microsecond: u32,
    pub utc_offset_seconds: Option<i32>,
    /// What the ruamel.yaml round-trip constructor made of a timestamp scalar (its
    /// `TimeStamp` subclass, the named `tzinfo`); `None` for every other datetime.
    pub ruamel: Option<RuamelDateTime>,
}

impl PartialEq for PyDateTime {
    fn eq(&self, other: &Self) -> bool {
        (self.date, self.hour, self.minute, self.second, self.microsecond, self.utc_offset_seconds)
            == (other.date, other.hour, other.minute, other.second, other.microsecond, other.utc_offset_seconds)
    }
}

impl Eq for PyDateTime {}

impl Hash for PyDateTime {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.date, self.hour, self.minute, self.second, self.microsecond, self.utc_offset_seconds).hash(state);
    }
}

/// A datetime loaded by ruamel.yaml's `RoundTripConstructor.construct_yaml_timestamp`
/// (ruamel.yaml 0.19.1 `constructor.py`, `timestamp.py`, `util.create_timestamp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RuamelDateTime {
    /// `type(x) is ruamel.yaml.timestamp.TimeStamp` (the scalar had `T`/`t` or a numeric
    /// time zone); otherwise a plain `datetime.datetime` (with a named `Z` time zone).
    pub timestamp: bool,
    /// `TimeStamp._yaml['t']`: `str()` is `isoformat('T')` instead of `isoformat(' ')`.
    pub t: bool,
    /// The `tzinfo` name, `datetime.timezone(delta, name=tz)` (shown by `repr()`).
    pub tz_name: Option<RuamelTzName>,
}

/// The `tz` text of a ruamel timestamp (`Z|[-+]H[H][:MM]`), the name of its `tzinfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuamelTzName {
    /// `Z`.
    Zulu,
    /// `sign hour [':' minute]` as written (`two_digit_hour`: the hour had two digits).
    Offset { negative: bool, hour: u8, two_digit_hour: bool, minute: Option<u8> },
}

impl RuamelTzName {
    /// The name text (`tz` in `create_timestamp`).
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Zulu => "Z".to_owned(),
            Self::Offset { negative, hour, two_digit_hour, minute } => {
                let sign = if *negative { '-' } else { '+' };
                let mut s = if *two_digit_hour { format!("{sign}{hour:02}") } else { format!("{sign}{hour}") };
                if let Some(m) = minute {
                    s.push_str(&format!(":{m:02}"));
                }
                s
            }
        }
    }
}

impl PyDateTime {
    /// `copy.deepcopy(x)`: a ruamel `TimeStamp` copies through its own `__deepcopy__`,
    /// `TimeStamp(year, month, day, hour, minute, second)` plus a copy of `_yaml`, so it
    /// loses its microseconds and `tzinfo`; every other datetime copies unchanged.
    #[must_use]
    pub fn deepcopy(&self) -> Self {
        match self.ruamel {
            Some(r) if r.timestamp => Self {
                microsecond: 0,
                utc_offset_seconds: None,
                ruamel: Some(RuamelDateTime { tz_name: None, ..r }),
                ..*self
            },
            // CATCH-ALL: datetime.__reduce_ex__ rebuilds an equal object.
            _ => *self,
        }
    }
}

/// A Python value.
#[derive(Debug, Clone)]
pub enum PyValue {
    None,
    Bool(bool),
    Int(i64),
    /// An `int` outside the `i64` range, kept as its canonical decimal digits
    /// (optional leading `-`). Only formatting is supported.
    BigInt(String),
    Float(f64),
    Str(String),
    List(Vec<PyValue>),
    Tuple(Vec<PyValue>),
    Dict(PyDict),
    Date(PyDate),
    DateTime(PyDateTime),
}

pub type PyDict = IndexMap<PyKey, PyValue>;

impl PyValue {
    /// `copy.deepcopy(x)`: containers (and dict keys) are copied recursively; a ruamel
    /// `TimeStamp` goes through its own `__deepcopy__` ([`PyDateTime::deepcopy`], which
    /// drops the microseconds and `tzinfo`); every other value copies unchanged.
    #[must_use]
    pub fn deepcopy(&self) -> Self {
        match self {
            Self::List(v) => Self::List(v.iter().map(Self::deepcopy).collect()),
            Self::Tuple(v) => Self::Tuple(v.iter().map(Self::deepcopy).collect()),
            Self::Dict(d) => Self::Dict(d.iter().map(|(k, v)| (PyKey(k.0.deepcopy()), v.deepcopy())).collect()),
            Self::DateTime(dt) => Self::DateTime(dt.deepcopy()),
            // CATCH-ALL: immutable scalars (`copy._deepcopy_atomic`) and dates.
            other => other.clone(),
        }
    }
}

impl PyValue {
    /// Python's `type(x).__name__`.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::None => "NoneType",
            Self::Bool(_) => "bool",
            Self::Int(_) | Self::BigInt(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
            Self::List(_) => "list",
            Self::Tuple(_) => "tuple",
            Self::Dict(_) => "dict",
            Self::Date(_) => "date",
            Self::DateTime(dt) if dt.ruamel.is_some_and(|r| r.timestamp) => "TimeStamp",
            Self::DateTime(_) => "datetime",
        }
    }

    /// `Py_TYPE(x)->tp_name`, the type name CPython puts in `TypeError` /
    /// `AttributeError` messages (`datetime.date`, not `date`; a class defined in Python,
    /// such as ruamel's `TimeStamp`, has its plain name).
    #[must_use]
    pub fn tp_name(&self) -> &'static str {
        match self {
            Self::Date(_) => "datetime.date",
            Self::DateTime(dt) if dt.ruamel.is_some_and(|r| r.timestamp) => "TimeStamp",
            Self::DateTime(_) => "datetime.datetime",
            // CATCH-ALL: builtin types print their `__name__`.
            _ => self.type_name(),
        }
    }

    /// Python truthiness (`bool(x)`).
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::None => false,
            Self::Bool(b) => *b,
            Self::Int(i) => *i != 0,
            Self::BigInt(_) | Self::Date(_) | Self::DateTime(_) => true,
            Self::Float(f) => *f != 0.0,
            Self::Str(s) => !s.is_empty(),
            Self::List(v) | Self::Tuple(v) => !v.is_empty(),
            Self::Dict(d) => !d.is_empty(),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_dict(&self) -> Option<&PyDict> {
        match self {
            Self::Dict(d) => Some(d),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_dict_mut(&mut self) -> Option<&mut PyDict> {
        match self {
            Self::Dict(d) => Some(d),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_list(&self) -> Option<&[PyValue]> {
        match self {
            Self::List(v) | Self::Tuple(v) => Some(v),
            _ => None,
        }
    }

    /// `d.get(key)` for a `str` key, without allocating.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&PyValue> {
        self.as_dict().and_then(|d| d.get(&StrKey(key)))
    }

    /// Whether the value can be a dict key (`hash(x)` would not raise).
    #[must_use]
    pub fn is_hashable(&self) -> bool {
        match self {
            Self::List(_) | Self::Dict(_) => false,
            Self::Tuple(items) => items.iter().all(Self::is_hashable),
            _ => true,
        }
    }
}

/// Python `==` between two values (numbers compare across bool/int/float).
impl PartialEq for PyValue {
    fn eq(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (Number::of(self), Number::of(other)) {
            return a == b;
        }
        match (self, other) {
            (Self::None, Self::None) => true,
            (Self::Str(a), Self::Str(b)) | (Self::BigInt(a), Self::BigInt(b)) => a == b,
            (Self::List(a), Self::List(b)) | (Self::Tuple(a), Self::Tuple(b)) => a == b,
            (Self::Dict(a), Self::Dict(b)) => {
                a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| v == w))
            }
            (Self::Date(a), Self::Date(b)) => a == b,
            (Self::DateTime(a), Self::DateTime(b)) => a == b,
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
enum Number {
    Int(i64),
    Float(f64),
}

impl Number {
    fn of(v: &PyValue) -> Option<Self> {
        match v {
            PyValue::Bool(b) => Some(Self::Int(i64::from(*b))),
            PyValue::Int(i) => Some(Self::Int(*i)),
            PyValue::Float(f) => Some(Self::Float(*f)),
            _ => None,
        }
    }

    /// The integer a float equals exactly, if any.
    fn integral(f: f64) -> Option<i64> {
        // 2^63 is exactly representable; every finite f64 in [-2^63, 2^63) with no
        // fractional part converts exactly.
        const LIMIT: f64 = 9_223_372_036_854_775_808.0;
        if f.is_finite() && f.fract() == 0.0 && (-LIMIT..LIMIT).contains(&f) {
            #[expect(clippy::cast_possible_truncation, reason = "range-checked above; exact")]
            Some(f as i64)
        } else {
            None
        }
    }
}

impl PartialEq for Number {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a == b,
            (Self::Int(i), Self::Float(f)) | (Self::Float(f), Self::Int(i)) => Self::integral(f) == Some(i),
        }
    }
}

/// A hashable dict key with Python's key equality.
#[derive(Debug, Clone)]
pub struct PyKey(pub PyValue);

impl PyKey {
    #[must_use]
    pub fn str(s: impl Into<String>) -> Self {
        Self(PyValue::Str(s.into()))
    }
}

impl From<&str> for PyKey {
    fn from(s: &str) -> Self {
        Self::str(s)
    }
}

impl From<String> for PyKey {
    fn from(s: String) -> Self {
        Self::str(s)
    }
}

impl PartialEq for PyKey {
    fn eq(&self, other: &Self) -> bool {
        // NaN keys: Python compares by identity first; two parsed NaNs are distinct
        // objects, so they never collide. `PyValue::eq` gives exactly that.
        self.0 == other.0
    }
}

impl Eq for PyKey {}

const TAG_NONE: u8 = 0;
const TAG_NUMBER: u8 = 1;
const TAG_STR: u8 = 2;
const TAG_TUPLE: u8 = 3;
const TAG_OTHER: u8 = 4;

fn hash_value<H: Hasher>(v: &PyValue, state: &mut H) {
    match v {
        PyValue::None => state.write_u8(TAG_NONE),
        PyValue::Bool(_) | PyValue::Int(_) | PyValue::Float(_) => {
            state.write_u8(TAG_NUMBER);
            match Number::of(v) {
                Some(Number::Int(i)) => i.hash(state),
                Some(Number::Float(f)) => match Number::integral(f) {
                    Some(i) => i.hash(state),
                    None => f.to_bits().hash(state),
                },
                None => {}
            }
        }
        PyValue::Str(s) => {
            state.write_u8(TAG_STR);
            s.hash(state);
        }
        PyValue::Tuple(items) => {
            state.write_u8(TAG_TUPLE);
            for item in items {
                hash_value(item, state);
            }
        }
        PyValue::BigInt(s) => {
            state.write_u8(TAG_OTHER);
            s.hash(state);
        }
        PyValue::Date(d) => {
            state.write_u8(TAG_OTHER);
            d.hash(state);
        }
        PyValue::DateTime(d) => {
            state.write_u8(TAG_OTHER);
            d.hash(state);
        }
        // Unhashable; never stored as a key (callers check `is_hashable`).
        PyValue::List(_) | PyValue::Dict(_) => state.write_u8(TAG_OTHER),
    }
}

impl Hash for PyKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_value(&self.0, state);
    }
}

/// Borrowed `str` lookup key: `dict.get(&StrKey("name"))`.
#[derive(Debug, Clone, Copy)]
pub struct StrKey<'a>(pub &'a str);

impl Hash for StrKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u8(TAG_STR);
        self.0.hash(state);
    }
}

impl indexmap::Equivalent<PyKey> for StrKey<'_> {
    fn equivalent(&self, key: &PyKey) -> bool {
        matches!(&key.0, PyValue::Str(s) if s == self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dict_keys_follow_python_equality() {
        let mut d = PyDict::new();
        d.insert(PyKey(PyValue::Int(1)), PyValue::Str("a".into()));
        d.insert(PyKey(PyValue::Bool(true)), PyValue::Str("b".into()));
        d.insert(PyKey(PyValue::Float(1.0)), PyValue::Str("c".into()));
        assert_eq!(d.len(), 1);
        let (k, v) = d.get_index(0).unwrap();
        assert!(matches!(k.0, PyValue::Int(1)));
        assert_eq!(v, &PyValue::Str("c".into()));
        d.insert(PyKey::str("x"), PyValue::None);
        assert!(d.get(&StrKey("x")).is_some());
        assert!(d.get(&StrKey("y")).is_none());
        assert_ne!(PyKey(PyValue::Float(f64::NAN)), PyKey(PyValue::Float(f64::NAN)));
    }

    #[test]
    fn truthiness_matches_python() {
        assert!(!PyValue::Str(String::new()).is_truthy());
        assert!(!PyValue::List(vec![]).is_truthy());
        assert!(!PyValue::Float(0.0).is_truthy());
        assert!(PyValue::Float(f64::NAN).is_truthy());
        assert!(!PyValue::None.is_truthy());
    }
}
