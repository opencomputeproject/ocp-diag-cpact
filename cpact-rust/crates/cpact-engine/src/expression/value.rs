// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The objects an entry-criteria expression can produce: what `ast.Constant`, `[...]`,
//! `(...)`, `{...}` displays, the allowed operators and the `names` mapping (a
//! [`PyDict`]) yield, with CPython 3.11's `str()`/`repr()`, truthiness, `==`/`<`/`in`,
//! `hash()` (set iteration order) and object identity (`is`).
//!
//! Identity: every [`Value`] holding an `Arc` is one Python object (cloning the `Value`
//! is a new reference to the same object). CPython's singletons and caches are modelled
//! by value: `None`, `True`, `False`, `Ellipsis`, the small ints `-5..=256`, the empty
//! `str`/`bytes`/`tuple`, and 1-character `str` (code point < 256) / 1-byte `bytes`.
//!
//! `str` values cannot hold lone surrogates (Rust strings); an escape such as `'\ud800'`
//! decodes to U+FFFD (an accepted divergence, see the differential test).
//!
//! Hashes follow `Python/pyhash.c` (siphash13 for `str`/`bytes` with the key of
//! `PYTHONHASHSEED=0`, the setting of the oracle capture; production CPython randomizes
//! it, so the iteration order of a `set` of strings is arbitrary there anyway).
//! `hash(None)`, `hash(Ellipsis)` and `hash(nan)` are addresses in CPython 3.11; a fixed
//! stand-in is used (set order with those members is not reproducible).

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::sync::Arc;

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_ops::MAX_STR_DIGITS;
use cpact_pyshim::value::{PyDict, PyValue};

use super::bigint::{BigInt, HASH_MODULUS, f64_parts};

/// A Python object produced while evaluating an expression.
#[derive(Clone, Debug)]
pub enum Value {
    None,
    Bool(bool),
    Ellipsis,
    Int(Arc<BigIntObj>),
    Float(Arc<f64>),
    Complex(Arc<(f64, f64)>),
    Str(Arc<String>),
    Bytes(Arc<Vec<u8>>),
    List(Arc<Vec<Value>>),
    Tuple(Arc<Vec<Value>>),
    Set(Arc<SetObj>),
    Dict(Arc<Vec<(Value, Value)>>),
    /// `datetime.date` / `datetime.datetime` from `names` (only compared and printed).
    Other(Arc<PyValue>),
}

/// An `int` object.
#[derive(Clone, Debug)]
pub struct BigIntObj(pub(crate) BigInt);

/// A `set` object: CPython's open-addressing table (`Objects/setobject.c`), kept for
/// its iteration order.
#[derive(Clone, Debug, Default)]
pub struct SetObj {
    table: Vec<Option<(i64, Value)>>,
    used: usize,
}

pub(crate) fn type_error(msg: impl Into<String>) -> PyException {
    PyException::builtin("TypeError", msg)
}

impl Value {
    pub(crate) fn int(i: BigInt) -> Self {
        Self::Int(Arc::new(BigIntObj(i)))
    }

    pub(crate) fn int_i64(i: i64) -> Self {
        Self::int(BigInt::from_i64(i))
    }

    pub(crate) fn float(f: f64) -> Self {
        Self::Float(Arc::new(f))
    }

    pub(crate) fn str(s: impl Into<String>) -> Self {
        Self::Str(Arc::new(s.into()))
    }

    /// `type(x).__name__`.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::None => "NoneType",
            Self::Bool(_) => "bool",
            Self::Ellipsis => "ellipsis",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Complex(_) => "complex",
            Self::Str(_) => "str",
            Self::Bytes(_) => "bytes",
            Self::List(_) => "list",
            Self::Tuple(_) => "tuple",
            Self::Set(_) => "set",
            Self::Dict(_) => "dict",
            Self::Other(v) => v.type_name(),
        }
    }

    /// `Py_TYPE(x)->tp_name` (C-level messages).
    pub(crate) fn tp_name(&self) -> &'static str {
        match self {
            Self::Other(v) => v.tp_name(),
            // CATCH-ALL: builtin types print their `__name__`.
            _ => self.type_name(),
        }
    }

    /// `bool(x)`.
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::None => false,
            Self::Bool(b) => *b,
            Self::Ellipsis | Self::Other(_) => true,
            Self::Int(i) => !i.0.is_zero(),
            Self::Float(f) => **f != 0.0,
            Self::Complex(c) => c.0 != 0.0 || c.1 != 0.0,
            Self::Str(s) => !s.is_empty(),
            Self::Bytes(b) => !b.is_empty(),
            Self::List(v) | Self::Tuple(v) => !v.is_empty(),
            Self::Set(s) => s.used != 0,
            Self::Dict(d) => !d.is_empty(),
        }
    }

    /// `x is y`.
    #[must_use]
    pub fn is(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) | (Self::Ellipsis, Self::Ellipsis) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => {
                Arc::ptr_eq(a, b) || (a.0.is_small() && b.0.is_small() && a.0.cmp_int(&b.0) == Ordering::Equal)
            }
            (Self::Float(a), Self::Float(b)) => Arc::ptr_eq(a, b),
            (Self::Complex(a), Self::Complex(b)) => Arc::ptr_eq(a, b),
            (Self::Str(a), Self::Str(b)) => Arc::ptr_eq(a, b) || (cached_str(a) && a == b),
            (Self::Bytes(a), Self::Bytes(b)) => Arc::ptr_eq(a, b) || (a.len() <= 1 && a == b),
            (Self::List(a), Self::List(b)) => Arc::ptr_eq(a, b),
            (Self::Tuple(a), Self::Tuple(b)) => Arc::ptr_eq(a, b) || (a.is_empty() && b.is_empty()),
            (Self::Set(a), Self::Set(b)) => Arc::ptr_eq(a, b),
            (Self::Dict(a), Self::Dict(b)) => Arc::ptr_eq(a, b),
            (Self::Other(a), Self::Other(b)) => Arc::ptr_eq(a, b),
            // CATCH-ALL: objects of different types are distinct.
            _ => false,
        }
    }

    /// `str(x)` (also `f"{x}"`).
    ///
    /// # Errors
    /// `ValueError` for an `int` over 4300 digits (anywhere inside `x`).
    pub fn py_str(&self) -> Result<String, PyException> {
        match self {
            Self::Str(s) => Ok(s.as_str().to_owned()),
            Self::Other(v) => Ok(py_fmt::str(v)),
            // CATCH-ALL: every other type's `str` is its `repr`.
            _ => self.py_repr(),
        }
    }

    /// `repr(x)`.
    ///
    /// # Errors
    /// `ValueError` for an `int` over 4300 digits (anywhere inside `x`).
    pub fn py_repr(&self) -> Result<String, PyException> {
        let mut out = String::new();
        self.write_repr(&mut out)?;
        Ok(out)
    }

    fn write_repr(&self, out: &mut String) -> Result<(), PyException> {
        match self {
            Self::None => out.push_str("None"),
            Self::Bool(true) => out.push_str("True"),
            Self::Bool(false) => out.push_str("False"),
            Self::Ellipsis => out.push_str("Ellipsis"),
            Self::Int(i) => out.push_str(&int_str(&i.0)?),
            Self::Float(f) => out.push_str(&py_fmt::float_repr(**f)),
            Self::Complex(c) => out.push_str(&complex_repr(c.0, c.1)),
            Self::Str(s) => out.push_str(&py_fmt::str_repr(s)),
            Self::Bytes(b) => out.push_str(&bytes_repr(b)),
            Self::List(items) => {
                out.push('[');
                write_items(out, items.iter())?;
                out.push(']');
            }
            Self::Tuple(items) => {
                out.push('(');
                write_items(out, items.iter())?;
                if items.len() == 1 {
                    out.push(',');
                }
                out.push(')');
            }
            Self::Set(s) => {
                if s.used == 0 {
                    out.push_str("set()");
                } else {
                    out.push('{');
                    write_items(out, s.iter())?;
                    out.push('}');
                }
            }
            Self::Dict(d) => {
                out.push('{');
                for (i, (k, v)) in d.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    k.write_repr(out)?;
                    out.push_str(": ");
                    v.write_repr(out)?;
                }
                out.push('}');
            }
            Self::Other(v) => out.push_str(&py_fmt::repr(v)),
        }
        Ok(())
    }

    /// `hash(x)`; `TypeError: unhashable type: '<type>'`.
    pub(crate) fn py_hash(&self) -> Result<i64, PyException> {
        Ok(match self {
            // `_Py_HashPointer` in CPython 3.11: an address (fixed stand-ins here).
            Self::None => 0x7FFA_1E57_0000_0001,
            Self::Ellipsis => 0x7FFA_1E57_0000_0002,
            Self::Bool(b) => i64::from(*b),
            Self::Int(i) => i.0.py_hash(),
            Self::Float(f) => hash_double(**f),
            Self::Complex(c) => {
                let h = hash_double(c.0).cast_unsigned().wrapping_add(1_000_003u64.wrapping_mul(hash_double(c.1).cast_unsigned()));
                let h = h.cast_signed();
                if h == -1 { -2 } else { h }
            }
            Self::Str(s) => hash_str(s),
            Self::Bytes(b) => hash_bytes(b),
            Self::Tuple(items) => {
                const P1: u64 = 11_400_714_785_074_694_791;
                const P2: u64 = 14_029_467_366_897_019_727;
                const P5: u64 = 2_870_177_450_012_600_261;
                let mut acc = P5;
                for item in items.iter() {
                    let lane = item.py_hash()?.cast_unsigned();
                    acc = acc.wrapping_add(lane.wrapping_mul(P2));
                    acc = acc.rotate_left(31);
                    acc = acc.wrapping_mul(P1);
                }
                let len = u64::try_from(items.len()).unwrap_or(0);
                acc = acc.wrapping_add(len ^ (P5 ^ 3_527_539));
                if acc == u64::MAX { 1_546_275_796 } else { acc.cast_signed() }
            }
            Self::Other(v) => {
                // datetime hashes depend on the process hash secret; never iterated here.
                i64::try_from(py_fmt::repr(v).len()).unwrap_or(0)
            }
            Self::List(_) | Self::Set(_) | Self::Dict(_) => {
                return Err(type_error(format!("unhashable type: '{}'", self.type_name())));
            }
        })
    }
}

fn cached_str(s: &str) -> bool {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (None, _) => true,
        (Some(c), None) => u32::from(c) < 256,
        // CATCH-ALL: longer strings are not cached.
        _ => false,
    }
}

fn write_items<'a>(out: &mut String, items: impl Iterator<Item = &'a Value>) -> Result<(), PyException> {
    for (i, item) in items.enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        item.write_repr(out)?;
    }
    Ok(())
}

/// `str(int)` with CPython 3.11's 4300-digit limit.
pub(crate) fn int_str(i: &BigInt) -> Result<String, PyException> {
    let text = i.to_decimal();
    let digits = text.strip_prefix('-').unwrap_or(&text).len();
    if digits > MAX_STR_DIGITS {
        return Err(PyException::builtin(
            "ValueError",
            format!(
                "Exceeds the limit ({MAX_STR_DIGITS} digits) for integer string conversion; use \
                 sys.set_int_max_str_digits() to increase the limit"
            ),
        ));
    }
    Ok(text)
}

/// `PyOS_double_to_string(x, 'r', 0, flags, NULL)` without `Py_DTSF_ADD_DOT_0`.
fn repr_no_dot0(x: f64) -> String {
    let r = py_fmt::float_repr(x);
    match r.strip_suffix(".0") {
        Some(stripped) => stripped.to_owned(),
        None => r,
    }
}

/// `complex.__repr__`.
fn complex_repr(real: f64, imag: f64) -> String {
    if real == 0.0 && real.is_sign_positive() {
        return format!("{}j", repr_no_dot0(imag));
    }
    let im = repr_no_dot0(imag);
    let im = if im.starts_with('-') || im.starts_with('+') { im } else { format!("+{im}") };
    format!("({}{im}j)", repr_no_dot0(real))
}

/// `bytes.__repr__`.
fn bytes_repr(b: &[u8]) -> String {
    let quote = if b.contains(&b'\'') && !b.contains(&b'"') { '"' } else { '\'' };
    let mut out = String::with_capacity(b.len().saturating_add(3));
    out.push('b');
    out.push(quote);
    for &c in b {
        match c {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            c if char::from(c) == quote => {
                out.push('\\');
                out.push(quote);
            }
            c if !(0x20..0x7f).contains(&c) => {
                let _ = write!(out, "\\x{c:02x}");
            }
            c => out.push(char::from(c)),
        }
    }
    out.push(quote);
    out
}

/// `_Py_HashDouble` (finite values and infinities; NaN uses a fixed stand-in).
fn hash_double(v: f64) -> i64 {
    const INF: i64 = 314_159;
    if v.is_infinite() {
        return if v > 0.0 { INF } else { -INF };
    }
    if v.is_nan() {
        return 0x7FFA_1E57_0000_0003;
    }
    // frexp: v = m * 2^e with 0.5 <= |m| < 1.
    if v == 0.0 {
        return 0;
    }
    let (neg, mant, exp2) = f64_parts(v);
    let bits = 64u32.saturating_sub(mant.leading_zeros());
    let mut e: i64 = exp2.saturating_add(i64::from(bits));
    let mut m = super::bigint::ldexp(u64_to_f64(mant), i64::from(bits).saturating_neg());
    let mut x: u64 = 0;
    while m != 0.0 {
        x = ((x << 28) & HASH_MODULUS) | (x >> (61 - 28));
        m *= 268_435_456.0;
        e = e.saturating_sub(28);
        let y = m.trunc();
        m -= y;
        x = x.wrapping_add(f64_to_u64(y));
        if x >= HASH_MODULUS {
            x = x.wrapping_sub(HASH_MODULUS);
        }
    }
    let e = if e >= 0 { e.rem_euclid(61) } else { 60i64.saturating_sub((-1i64).saturating_sub(e).rem_euclid(61)) };
    let e = u32::try_from(e).unwrap_or(0);
    x = ((x << e) & HASH_MODULUS) | x.checked_shr(61u32.saturating_sub(e)).unwrap_or(0);
    let mut h = x.cast_signed();
    if neg {
        h = h.wrapping_neg();
    }
    if h == -1 { -2 } else { h }
}

#[expect(clippy::cast_precision_loss, reason = "a 53-bit mantissa converts exactly")]
fn u64_to_f64(u: u64) -> f64 {
    u as f64
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "y is an integral value in [0, 2^28)")]
fn f64_to_u64(y: f64) -> u64 {
    y as u64
}

fn siphash13(src: &[u8]) -> u64 {
    // k0 = k1 = 0 (PYTHONHASHSEED=0).
    let mut v0: u64 = 0x736f_6d65_7073_6575;
    let mut v1: u64 = 0x646f_7261_6e64_6f6d;
    let mut v2: u64 = 0x6c79_6765_6e65_7261;
    let mut v3: u64 = 0x7465_6462_7974_6573;
    let round = |v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64| {
        *v0 = v0.wrapping_add(*v1);
        *v2 = v2.wrapping_add(*v3);
        *v1 = v1.rotate_left(13) ^ *v0;
        *v3 = v3.rotate_left(16) ^ *v2;
        *v0 = v0.rotate_left(32);
        *v2 = v2.wrapping_add(*v1);
        *v0 = v0.wrapping_add(*v3);
        *v1 = v1.rotate_left(17) ^ *v2;
        *v3 = v3.rotate_left(21) ^ *v0;
        *v2 = v2.rotate_left(32);
    };
    let len = u64::try_from(src.len()).unwrap_or(0);
    let (chunks, remainder) = src.as_chunks::<8>();
    for chunk in chunks {
        let mi = u64::from_le_bytes(*chunk);
        v3 ^= mi;
        round(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= mi;
    }
    let mut t = [0u8; 8];
    for (slot, &b) in t.iter_mut().zip(remainder) {
        *slot = b;
    }
    let b = (len << 56) | u64::from_le_bytes(t);
    v3 ^= b;
    round(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= b;
    v2 ^= 0xff;
    round(&mut v0, &mut v1, &mut v2, &mut v3);
    round(&mut v0, &mut v1, &mut v2, &mut v3);
    round(&mut v0, &mut v1, &mut v2, &mut v3);
    (v0 ^ v1) ^ (v2 ^ v3)
}

/// `_Py_HashBytes`.
fn hash_bytes(b: &[u8]) -> i64 {
    if b.is_empty() {
        return 0;
    }
    let h = siphash13(b).cast_signed();
    if h == -1 { -2 } else { h }
}

/// `unicode_hash`: the hash of the string's PEP 393 representation (1, 2 or 4 bytes per
/// code point).
fn hash_str(s: &str) -> i64 {
    let max = s.chars().map(u32::from).max().unwrap_or(0);
    let mut data = Vec::new();
    for c in s.chars() {
        let cp = u32::from(c);
        if max < 256 {
            data.push(u8::try_from(cp).unwrap_or(0));
        } else if max < 0x1_0000 {
            data.extend_from_slice(&u16::try_from(cp).unwrap_or(0).to_le_bytes());
        } else {
            data.extend_from_slice(&cp.to_le_bytes());
        }
    }
    hash_bytes(&data)
}

// ------------------------------------------------------------------------------ sets

const PERTURB_SHIFT: u32 = 5;
const LINEAR_PROBES: usize = 9;
const SET_MINSIZE: usize = 8;

impl SetObj {
    /// `set(items)` (`set_update_internal` / `set_add_entry`), in order.
    pub(crate) fn from_items(items: &[Value], cmp: &mut dyn FnMut(&Value, &Value) -> Result<bool, PyException>) -> Result<Self, PyException> {
        let mut s = Self { table: vec![None; SET_MINSIZE], used: 0 };
        for item in items {
            let h = item.py_hash()?;
            s.add(item.clone(), h, cmp)?;
        }
        Ok(s)
    }

    fn mask(&self) -> u64 {
        u64::try_from(self.table.len().saturating_sub(1)).unwrap_or(0)
    }

    fn slot_is_free(&self, i: u64) -> bool {
        usize::try_from(i).ok().is_some_and(|i| matches!(self.table.get(i), Some(None)))
    }

    fn put(&mut self, i: u64, hash: i64, key: Value) {
        if let Some(slot) = usize::try_from(i).ok().and_then(|i| self.table.get_mut(i)) {
            *slot = Some((hash, key));
        }
    }

    fn add(&mut self, key: Value, hash: i64, cmp: &mut dyn FnMut(&Value, &Value) -> Result<bool, PyException>) -> Result<(), PyException> {
        let mask = self.mask();
        let mut i = hash.cast_unsigned() & mask;
        let mut perturb = hash.cast_unsigned();
        loop {
            let probes = if i.saturating_add(9) <= mask { LINEAR_PROBES } else { 0 };
            for j in 0..=probes {
                let idx = i.saturating_add(u64::try_from(j).unwrap_or(0));
                if self.slot_is_free(idx) {
                    self.put(idx, hash, key);
                    self.used = self.used.saturating_add(1);
                    let fill = u64::try_from(self.used).unwrap_or(u64::MAX);
                    if fill.saturating_mul(5) >= mask.saturating_mul(3) {
                        let minused = if self.used > 50_000 { self.used.saturating_mul(2) } else { self.used.saturating_mul(4) };
                        self.resize(minused);
                    }
                    return Ok(());
                }
                let existing = usize::try_from(idx).ok().and_then(|k| self.table.get(k)).and_then(Option::as_ref);
                if let Some((h, existing)) = existing
                    && *h == hash
                    && (existing.is(&key) || cmp(existing, &key)?)
                {
                    return Ok(());
                }
            }
            perturb >>= PERTURB_SHIFT;
            i = i.wrapping_mul(5).wrapping_add(1).wrapping_add(perturb) & mask;
        }
    }

    fn resize(&mut self, minused: usize) {
        let mut newsize = SET_MINSIZE;
        while newsize <= minused {
            newsize = newsize.saturating_mul(2);
        }
        let old = std::mem::replace(&mut self.table, vec![None; newsize]);
        let mask = self.mask();
        for (hash, key) in old.into_iter().flatten() {
            let mut perturb = hash.cast_unsigned();
            let mut i = hash.cast_unsigned() & mask;
            'probe: loop {
                if self.slot_is_free(i) {
                    self.put(i, hash, key);
                    break 'probe;
                }
                if i.saturating_add(9) <= mask {
                    for j in 1..=9u64 {
                        if self.slot_is_free(i.saturating_add(j)) {
                            self.put(i.saturating_add(j), hash, key);
                            break 'probe;
                        }
                    }
                }
                perturb >>= PERTURB_SHIFT;
                i = i.wrapping_mul(5).wrapping_add(1).wrapping_add(perturb) & mask;
            }
        }
    }

    /// Iteration order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Value> {
        self.table.iter().flatten().map(|(_, v)| v)
    }

    pub(crate) fn iter_hashed(&self) -> impl Iterator<Item = (i64, &Value)> {
        self.table.iter().flatten().map(|(h, v)| (*h, v))
    }

    pub(crate) fn len(&self) -> usize {
        self.used
    }
}

// ------------------------------------------------------------------------------ conversion

impl From<&PyValue> for Value {
    fn from(v: &PyValue) -> Self {
        match v {
            PyValue::None => Self::None,
            PyValue::Bool(b) => Self::Bool(*b),
            PyValue::Int(i) => Self::int_i64(*i),
            PyValue::BigInt(s) => Self::int(BigInt::parse_decimal_signed(s)),
            PyValue::Float(f) => Self::float(*f),
            PyValue::Str(s) => Self::str(s.clone()),
            PyValue::List(items) => Self::List(Arc::new(items.iter().map(Self::from).collect())),
            PyValue::Tuple(items) => Self::Tuple(Arc::new(items.iter().map(Self::from).collect())),
            PyValue::Dict(d) => Self::from(d),
            PyValue::Date(_) | PyValue::DateTime(_) => Self::Other(Arc::new(v.clone())),
        }
    }
}

impl From<&PyDict> for Value {
    fn from(d: &PyDict) -> Self {
        Self::Dict(Arc::new(d.iter().map(|(k, v)| (Self::from(&k.0), Self::from(v))).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_cpython() {
        // Oracle (PYTHONHASHSEED=0).
        assert_eq!(hash_str("a"), 4_644_417_185_603_328_019);
        assert_eq!(hash_str("abc"), -4_594_863_902_769_663_758);
        assert_eq!(hash_str("\u{20ac}"), -5_529_981_157_763_016_009);
        assert_eq!(hash_str("\u{1f600}x"), -8_926_728_262_118_538_918);
        assert_eq!(hash_bytes(b"xy"), 3_581_425_560_630_879_266);
        assert_eq!(hash_double(1.5), 1_152_921_504_606_846_977);
        assert_eq!(hash_double(-2.25), -576_460_752_303_423_490);
        assert_eq!(hash_double(1e300), 1_224_995_262_755_759_164);
        assert_eq!(hash_double(1e-300), 482_449_582_752_280_463);
        assert_eq!(hash_double(0.1), 230_584_300_921_369_408);
        let t = Value::Tuple(Arc::new(vec![Value::int_i64(1), Value::int_i64(2)]));
        assert_eq!(t.py_hash().unwrap(), -3_550_055_125_485_641_917);
        assert_eq!(Value::Tuple(Arc::new(vec![])).py_hash().unwrap(), 5_740_354_900_026_072_187);
        assert_eq!(Value::Complex(Arc::new((0.0, 1.0))).py_hash().unwrap(), 1_000_003);
        assert_eq!(BigInt::parse_decimal_signed("1180591620717411303424").py_hash(), 512);
        assert_eq!(BigInt::parse_decimal_signed("-18446744073709551613").py_hash(), -5);
    }

    #[test]
    fn set_order_matches_cpython() {
        let mut eq = |a: &Value, b: &Value| Ok(a.py_repr()? == b.py_repr()?);
        let ints: Vec<Value> = [3, 11, 19, 27].into_iter().map(Value::int_i64).collect();
        let s = Value::Set(Arc::new(SetObj::from_items(&ints, &mut eq).unwrap()));
        assert_eq!(s.py_repr().unwrap(), "{11, 19, 3, 27}");
        let items = vec![
            Value::float(1.5),
            Value::float(2.5),
            Value::float(-3.25),
            Value::int_i64(100),
            Value::int(BigInt::parse_decimal_signed("1180591620717411303424")),
            Value::Tuple(Arc::new(vec![Value::int_i64(1), Value::int_i64(2)])),
            Value::str("x"),
            Value::Bytes(Arc::new(b"y".to_vec())),
        ];
        let s = Value::Set(Arc::new(SetObj::from_items(&items, &mut eq).unwrap()));
        assert_eq!(s.py_repr().unwrap(), "{1180591620717411303424, 1.5, 2.5, (1, 2), 100, 'x', b'y', -3.25}");
        let letters: Vec<Value> = "abcdefghi".chars().map(|c| Value::str(c.to_string())).collect();
        let s = Value::Set(Arc::new(SetObj::from_items(&letters, &mut eq).unwrap()));
        assert_eq!(s.py_repr().unwrap(), "{'d', 'f', 'g', 'h', 'b', 'i', 'c', 'a', 'e'}");
    }

    #[test]
    fn reprs() {
        assert_eq!(complex_repr(0.0, 1.0), "1j");
        assert_eq!(complex_repr(0.0, 1e16), "1e+16j");
        assert_eq!(complex_repr(-0.0, -1.0), "(-0-1j)");
        assert_eq!(complex_repr(1.0, f64::NAN), "(1+nanj)");
        assert_eq!(bytes_repr(b"a'b\x00\xff"), "b\"a'b\\x00\\xff\"");
        assert_eq!(bytes_repr(b"a'\"b"), "b'a\\'\"b'");
    }
}
