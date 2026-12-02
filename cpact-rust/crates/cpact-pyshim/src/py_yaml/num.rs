// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python `int(s, base)` / `float(s)` and the arbitrary-precision arithmetic the
//! YAML constructors need (`sign * int(...)`, sexagesimal sums).
//!
//! Python reference: CPython 3.11 `Objects/longobject.c` (`PyLong_FromUnicodeObject`)
//! and `Objects/floatobject.c` (`float_from_string`).

use super::error::{R, Raw, YamlErrorKind};
use crate::py_fmt::str_repr;
use crate::value::PyValue;

/// CPython 3.11 `sys.get_int_max_str_digits()` default.
const INT_MAX_STR_DIGITS: usize = 4300;

/// Non-negative big integer, base 10^9 limbs, little-endian.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BigUint(Vec<u32>);

const LIMB: u64 = 1_000_000_000;

impl BigUint {
    pub fn from_u64(v: u64) -> Self {
        let mut limbs = Vec::new();
        let mut v = v;
        while v > 0 {
            limbs.push(u32::try_from(v % LIMB).unwrap_or(0));
            v /= LIMB;
        }
        Self(limbs)
    }

    pub fn is_zero(&self) -> bool {
        self.0.iter().all(|l| *l == 0)
    }

    pub fn mul_add_small(&mut self, mul: u32, add: u32) {
        let mut carry = u64::from(add);
        for limb in &mut self.0 {
            let v = u64::from(*limb).saturating_mul(u64::from(mul)).saturating_add(carry);
            *limb = u32::try_from(v % LIMB).unwrap_or(0);
            carry = v / LIMB;
        }
        while carry > 0 {
            self.0.push(u32::try_from(carry % LIMB).unwrap_or(0));
            carry /= LIMB;
        }
    }

    pub fn add(&mut self, other: &Self) {
        let mut carry = 0u64;
        let n = self.0.len().max(other.0.len());
        for i in 0..n {
            let a = u64::from(self.0.get(i).copied().unwrap_or(0));
            let b = u64::from(other.0.get(i).copied().unwrap_or(0));
            let v = a.saturating_add(b).saturating_add(carry);
            let limb = u32::try_from(v % LIMB).unwrap_or(0);
            carry = v / LIMB;
            match self.0.get_mut(i) {
                Some(slot) => *slot = limb,
                None => self.0.push(limb),
            }
        }
        if carry > 0 {
            self.0.push(u32::try_from(carry).unwrap_or(0));
        }
    }

    pub fn mul(&self, other: &Self) -> Self {
        let mut out = vec![0u64; self.0.len().saturating_add(other.0.len()).saturating_add(1)];
        for (i, a) in self.0.iter().enumerate() {
            let mut carry = 0u64;
            for (j, b) in other.0.iter().enumerate() {
                let k = i.saturating_add(j);
                if let Some(slot) = out.get_mut(k) {
                    let v = slot.saturating_add(u64::from(*a).saturating_mul(u64::from(*b))).saturating_add(carry);
                    *slot = v % LIMB;
                    carry = v / LIMB;
                }
            }
            let mut k = i.saturating_add(other.0.len());
            while carry > 0 {
                if let Some(slot) = out.get_mut(k) {
                    let v = slot.saturating_add(carry);
                    *slot = v % LIMB;
                    carry = v / LIMB;
                } else {
                    break;
                }
                k = k.saturating_add(1);
            }
        }
        Self(out.into_iter().map(|v| u32::try_from(v).unwrap_or(0)).collect())
    }

    pub fn to_decimal(&self) -> String {
        let mut limbs: Vec<u32> = self.0.clone();
        while limbs.last() == Some(&0) {
            limbs.pop();
        }
        let mut it = limbs.iter().rev();
        let Some(first) = it.next() else { return "0".to_owned() };
        let mut s = first.to_string();
        for l in it {
            s.push_str(&format!("{l:09}"));
        }
        s
    }

    pub fn to_f64(&self) -> f64 {
        self.to_decimal().parse().unwrap_or(f64::INFINITY)
    }
}

/// A Python `int`: sign and magnitude.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PyInt {
    pub negative: bool,
    pub mag: BigUint,
}

impl PyInt {
    pub fn zero() -> Self {
        Self { negative: false, mag: BigUint::default() }
    }

    /// `sign * self` for `sign` in {+1, -1}.
    pub fn with_sign(mut self, negative: bool) -> Self {
        if negative {
            self.negative = !self.negative;
        }
        if self.mag.is_zero() {
            self.negative = false;
        }
        self
    }

    pub fn to_value(&self) -> PyValue {
        let digits = self.mag.to_decimal();
        let s = if self.negative && digits != "0" { format!("-{digits}") } else { digits };
        match s.parse::<i64>() {
            Ok(i) => PyValue::Int(i),
            Err(_) => PyValue::BigInt(s),
        }
    }
}

/// Python's `str.isspace()` for the characters `int()`/`float()` strip.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

/// `int(s, base)`; error text matches CPython (`%.200R` of the argument).
pub(crate) fn py_int(s: &str, base: u32) -> R<PyInt> {
    let err = || {
        let r: String = str_repr(s).chars().take(200).collect();
        Raw::plain(YamlErrorKind::ValueError, format!("invalid literal for int() with base {base}: {r}"))
    };
    let t = s.trim_matches(is_py_space);
    let mut cs = t.chars().peekable();
    let mut negative = false;
    if let Some(&c) = cs.peek()
        && (c == '+' || c == '-')
    {
        negative = c == '-';
        cs.next();
    }
    let body: Vec<char> = cs.collect();
    let mut i = 0usize;
    let prefix = match base {
        16 => Some(['x', 'X']),
        8 => Some(['o', 'O']),
        2 => Some(['b', 'B']),
        _ => None, // CATCH-ALL: base 10 has no prefix
    };
    let mut after_prefix = false;
    if let Some(p) = prefix
        && body.first() == Some(&'0')
        && body.get(1).is_some_and(|c| p.contains(c))
    {
        i = 2;
        after_prefix = true;
    }
    let mut mag = BigUint::default();
    let mut ndigits = 0usize;
    let mut prev_underscore = after_prefix; // "0x_1" allowed: underscore right after prefix
    let mut last_was_digit = false;
    let mut first = true;
    while let Some(&c) = body.get(i) {
        i = i.saturating_add(1);
        if c == '_' {
            if !(last_was_digit || (first && after_prefix && prev_underscore)) {
                return Err(err());
            }
            prev_underscore = true;
            last_was_digit = false;
            first = false;
            continue;
        }
        let Some(d) = c.to_digit(base).filter(|_| c.is_ascii()) else { return Err(err()) };
        mag.mul_add_small(base, d);
        ndigits = ndigits.saturating_add(1);
        last_was_digit = true;
        prev_underscore = false;
        first = false;
    }
    if ndigits == 0 || !last_was_digit {
        return Err(err());
    }
    if base == 10 && ndigits > INT_MAX_STR_DIGITS {
        return Err(Raw::plain(
            YamlErrorKind::ValueError,
            format!(
                "Exceeds the limit ({INT_MAX_STR_DIGITS} digits) for integer string conversion: value has {ndigits} digits; use sys.set_int_max_str_digits() to increase the limit"
            ),
        ));
    }
    Ok(PyInt { negative, mag }.with_sign(false))
}

/// `float(s)`; error text matches CPython.
pub(crate) fn py_float(s: &str) -> R<f64> {
    let err = || Raw::plain(YamlErrorKind::ValueError, format!("could not convert string to float: {}", str_repr(s)));
    let t = s.trim_matches(is_py_space);
    let lower = t.to_ascii_lowercase();
    let unsigned = lower.strip_prefix(['+', '-']).unwrap_or(&lower);
    if matches!(unsigned, "inf" | "infinity" | "nan") {
        let v = if unsigned == "nan" { f64::NAN } else { f64::INFINITY };
        return Ok(if lower.starts_with('-') { -v } else { v });
    }
    // Validate the decimal grammar with PEP 515 underscores, then parse without them.
    let cs: Vec<char> = unsigned.chars().collect();
    let mut i = 0usize;
    let digitpart = |i: &mut usize| -> Option<usize> {
        let mut n = 0usize;
        loop {
            match cs.get(*i) {
                Some(c) if c.is_ascii_digit() => {
                    n = n.saturating_add(1);
                    *i = i.saturating_add(1);
                }
                Some('_') if n > 0 && cs.get(i.saturating_add(1)).is_some_and(char::is_ascii_digit) => {
                    *i = i.saturating_add(1);
                }
                _ => return Some(n), // CATCH-ALL: end of digit part
            }
        }
    };
    let int_digits = digitpart(&mut i).unwrap_or(0);
    let mut frac_digits = 0usize;
    if cs.get(i) == Some(&'.') {
        i = i.saturating_add(1);
        frac_digits = digitpart(&mut i).unwrap_or(0);
    }
    if int_digits == 0 && frac_digits == 0 {
        return Err(err());
    }
    if cs.get(i) == Some(&'e') {
        i = i.saturating_add(1);
        if matches!(cs.get(i), Some('+' | '-')) {
            i = i.saturating_add(1);
        }
        if digitpart(&mut i).unwrap_or(0) == 0 {
            return Err(err());
        }
    }
    if i != cs.len() {
        return Err(err());
    }
    let clean: String = t.chars().filter(|c| *c != '_').collect();
    clean.parse::<f64>().map_err(|_| err())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints_match_python() {
        assert_eq!(py_int("0777", 10).unwrap().to_value(), PyValue::Int(777));
        assert_eq!(py_int("0777", 8).unwrap().to_value(), PyValue::Int(511));
        assert_eq!(py_int("0o17", 8).unwrap().to_value(), PyValue::Int(15));
        assert_eq!(py_int("0x_ff", 16).unwrap().to_value(), PyValue::Int(255));
        assert_eq!(
            py_int("123456789012345678901234567890", 10).unwrap().to_value(),
            PyValue::BigInt("123456789012345678901234567890".into())
        );
        assert_eq!(py_int("", 2).unwrap_err().clone_msg(), "invalid literal for int() with base 2: ''");
        assert_eq!(py_int("08", 8).unwrap_err().clone_msg(), "invalid literal for int() with base 8: '08'");
    }

    #[test]
    fn floats_match_python() {
        assert!((py_float("1.5e3").unwrap() - 1500.0).abs() < f64::EPSILON);
        assert!((py_float("1.").unwrap() - 1.0).abs() < f64::EPSILON);
        assert!(py_float(".nan").is_err());
        assert_eq!(py_float(".").unwrap_err().clone_msg(), "could not convert string to float: '.'");
        assert!(py_float("-inf").unwrap().is_infinite());
    }

    impl Raw {
        fn clone_msg(&self) -> String {
            match self {
                Raw::Plain { message, .. } => message.clone(),
                _ => String::new(),
            }
        }
    }
}
