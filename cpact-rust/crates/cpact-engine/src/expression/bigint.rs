// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Arbitrary-precision `int` arithmetic for the expression evaluator: what CPython 3.11's
//! `Objects/longobject.c` computes for `+ - * // %`, `int / int` (`long_true_divide`,
//! correctly rounded), `float(int)` (`PyLong_AsDouble`, round-half-even), exact
//! `int`/`float` comparison (`float_richcompare`), `hash(int)` (`long_hash`) and `str(int)`.
//!
//! Representation: sign and little-endian base-2^32 magnitude without leading zero limbs
//! (zero is an empty magnitude and never negative).

use std::cmp::Ordering;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BigInt {
    neg: bool,
    mag: Vec<u32>,
}

const MASK32: u64 = 0xFFFF_FFFF;

fn lo32(x: u64) -> u32 {
    u32::try_from(x & MASK32).unwrap_or(0)
}

fn hi32(x: u64) -> u32 {
    u32::try_from(x >> 32).unwrap_or(0)
}

fn trim(mut v: Vec<u32>) -> Vec<u32> {
    while v.last() == Some(&0) {
        v.pop();
    }
    v
}

fn mag_of_u64(u: u64) -> Vec<u32> {
    trim(vec![lo32(u), hi32(u)])
}

fn mag_cmp(a: &[u32], b: &[u32]) -> Ordering {
    match a.len().cmp(&b.len()) {
        Ordering::Equal => {
            for (x, y) in a.iter().rev().zip(b.iter().rev()) {
                match x.cmp(y) {
                    Ordering::Equal => {}
                    other => return other,
                }
            }
            Ordering::Equal
        }
        other => other,
    }
}

fn mag_add(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let mut out = Vec::with_capacity(long.len().saturating_add(1));
    let mut carry: u64 = 0;
    let mut it = short.iter();
    for &x in long {
        let y = it.next().copied().unwrap_or(0);
        let s = u64::from(x).wrapping_add(u64::from(y)).wrapping_add(carry);
        out.push(lo32(s));
        carry = s >> 32;
    }
    if carry != 0 {
        out.push(lo32(carry));
    }
    trim(out)
}

/// In-place `a -= b` for `a >= b`.
fn mag_sub_assign(a: &mut [u32], b: &[u32]) {
    let mut borrow: u64 = 0;
    let mut it = b.iter();
    for x in a.iter_mut() {
        let y = u64::from(it.next().copied().unwrap_or(0)).wrapping_add(borrow);
        let xv = u64::from(*x);
        if xv >= y {
            *x = lo32(xv.wrapping_sub(y));
            borrow = 0;
        } else {
            *x = lo32(xv.wrapping_add(1 << 32).wrapping_sub(y));
            borrow = 1;
        }
    }
}

/// `a - b` for `a >= b`.
fn mag_sub(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = a.to_vec();
    mag_sub_assign(&mut out, b);
    trim(out)
}

fn mag_mul(a: &[u32], b: &[u32]) -> Vec<u32> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0u32; a.len().saturating_add(b.len())];
    for (i, &x) in a.iter().enumerate() {
        let mut carry: u64 = 0;
        let mut slots = out.iter_mut().skip(i);
        for &y in b {
            if let Some(slot) = slots.next() {
                let t = u64::from(x).wrapping_mul(u64::from(y)).wrapping_add(u64::from(*slot)).wrapping_add(carry);
                *slot = lo32(t);
                carry = t >> 32;
            }
        }
        for slot in slots {
            if carry == 0 {
                break;
            }
            let t = u64::from(*slot).wrapping_add(carry);
            *slot = lo32(t);
            carry = t >> 32;
        }
    }
    trim(out)
}

/// `a * m + add` for small `m`, `add`.
fn mag_mul_small_add(a: &[u32], m: u32, add: u32) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().saturating_add(1));
    let mut carry = u64::from(add);
    for &x in a {
        let t = u64::from(x).wrapping_mul(u64::from(m)).wrapping_add(carry);
        out.push(lo32(t));
        carry = t >> 32;
    }
    if carry != 0 {
        out.push(lo32(carry));
    }
    trim(out)
}

/// `(a / d, a % d)` for a single-limb divisor `d > 0`.
fn mag_divrem_small(a: &[u32], d: u32) -> (Vec<u32>, u32) {
    let mut q = vec![0u32; a.len()];
    let mut rem: u64 = 0;
    let dd = u64::from(d.max(1));
    for (slot, &x) in q.iter_mut().zip(a.iter()).rev() {
        let cur = (rem << 32) | u64::from(x);
        *slot = lo32(cur.checked_div(dd).unwrap_or(0));
        rem = cur.checked_rem(dd).unwrap_or(0);
    }
    (trim(q), lo32(rem))
}

fn bit_len(a: &[u32]) -> u64 {
    match a.last() {
        None => 0,
        Some(&top) => {
            let limbs = u64::try_from(a.len().saturating_sub(1)).unwrap_or(u64::MAX);
            limbs.saturating_mul(32).saturating_add(u64::from(32u32.saturating_sub(top.leading_zeros())))
        }
    }
}

fn bit_at(a: &[u32], i: u64) -> bool {
    let limb = usize::try_from(i / 32).unwrap_or(usize::MAX);
    a.get(limb).is_some_and(|&x| (x >> (i % 32)) & 1 == 1)
}

fn mag_shl(a: &[u32], bits: u64) -> Vec<u32> {
    if a.is_empty() {
        return Vec::new();
    }
    let limbs = usize::try_from(bits / 32).unwrap_or(0);
    let s = u32::try_from(bits % 32).unwrap_or(0);
    let mut out = vec![0u32; limbs];
    if s == 0 {
        out.extend_from_slice(a);
    } else {
        let mut carry = 0u32;
        for &x in a {
            out.push((x << s) | carry);
            carry = x >> (32u32.saturating_sub(s));
        }
        if carry != 0 {
            out.push(carry);
        }
    }
    trim(out)
}

/// `(a >> bits, whether any shifted-out bit was set)`.
fn mag_shr(a: &[u32], bits: u64) -> (Vec<u32>, bool) {
    let limbs = usize::try_from(bits / 32).unwrap_or(usize::MAX).min(a.len());
    let s = u32::try_from(bits % 32).unwrap_or(0);
    let mut inexact = a.iter().take(limbs).any(|&x| x != 0);
    let rest: Vec<u32> = a.iter().skip(limbs).copied().collect();
    if s == 0 {
        return (trim(rest), inexact);
    }
    if rest.first().is_some_and(|&x| x & ((1u32 << s).wrapping_sub(1)) != 0) {
        inexact = true;
    }
    let mut out = Vec::with_capacity(rest.len());
    let mut it = rest.iter().peekable();
    while let Some(&x) = it.next() {
        let next = it.peek().map_or(0, |&&n| n);
        out.push((x >> s) | (next << (32u32.saturating_sub(s))));
    }
    (trim(out), inexact)
}

/// In-place `a = (a << 1) | bit`.
fn mag_shl1_or(a: &mut Vec<u32>, bit: bool) {
    let mut carry = u32::from(bit);
    for x in a.iter_mut() {
        let next = *x >> 31;
        *x = (*x << 1) | carry;
        carry = next;
    }
    if carry != 0 {
        a.push(carry);
    }
}

/// Truncating `(a / b, a % b)` of magnitudes, `b` non-zero.
fn mag_divrem(a: &[u32], b: &[u32]) -> (Vec<u32>, Vec<u32>) {
    if mag_cmp(a, b) == Ordering::Less {
        return (Vec::new(), a.to_vec());
    }
    if let [d] = b {
        let (q, r) = mag_divrem_small(a, *d);
        return (q, trim(vec![r]));
    }
    let n = bit_len(a);
    let mut q = vec![0u32; a.len()];
    let mut r: Vec<u32> = Vec::with_capacity(b.len().saturating_add(1));
    let mut i = n;
    while i > 0 {
        i = i.saturating_sub(1);
        mag_shl1_or(&mut r, bit_at(a, i));
        if mag_cmp(&r, b) != Ordering::Less {
            mag_sub_assign(&mut r, b);
            r = trim(r);
            let limb = usize::try_from(i / 32).unwrap_or(usize::MAX);
            if let Some(slot) = q.get_mut(limb) {
                *slot |= 1u32 << (i % 32);
            }
        }
    }
    (trim(q), trim(r))
}

/// `2^e` as an `f64` for `-1074 <= e <= 1023` (exact).
fn pow2(e: i64) -> f64 {
    if e >= -1022 {
        let biased = u64::try_from(e.saturating_add(1023)).unwrap_or(0).min(2046);
        f64::from_bits(biased << 52)
    } else {
        let sub = u32::try_from(e.saturating_add(1074)).unwrap_or(0).min(51);
        f64::from_bits(1u64 << sub)
    }
}

/// `ldexp(x, e)` for an `x` whose result needs no rounding (or overflows to infinity).
pub(crate) fn ldexp(mut x: f64, mut e: i64) -> f64 {
    while e > 1000 {
        x *= pow2(1000);
        e = e.saturating_sub(1000);
    }
    while e < -1000 {
        x *= pow2(-1000);
        e = e.saturating_add(1000);
    }
    x * pow2(e)
}

/// `f = (-1)^neg * mantissa * 2^exp` for a finite `f64`.
pub(crate) fn f64_parts(f: f64) -> (bool, u64, i64) {
    let bits = f.to_bits();
    let neg = bits >> 63 == 1;
    let exp_bits = i64::try_from((bits >> 52) & 0x7FF).unwrap_or(0);
    let frac = bits & ((1u64 << 52) - 1);
    if exp_bits == 0 { (neg, frac, -1074) } else { (neg, frac | (1u64 << 52), exp_bits.saturating_sub(1075)) }
}

/// `_PyHASH_MODULUS` (2^61 - 1).
pub(crate) const HASH_MODULUS: u64 = (1u64 << 61) - 1;

impl BigInt {
    pub(crate) fn zero() -> Self {
        Self { neg: false, mag: Vec::new() }
    }

    pub(crate) fn from_i64(i: i64) -> Self {
        Self::from_mag(i < 0, mag_of_u64(i.unsigned_abs()))
    }

    fn from_mag(neg: bool, mag: Vec<u32>) -> Self {
        let mag = trim(mag);
        let neg = neg && !mag.is_empty();
        Self { neg, mag }
    }

    /// The value of digits in `radix` (2, 8, 10 or 16), already validated, no sign.
    pub(crate) fn parse_radix(digits: &str, radix: u32) -> Self {
        let mut mag: Vec<u32> = Vec::new();
        for c in digits.chars() {
            if let Some(d) = c.to_digit(radix) {
                mag = mag_mul_small_add(&mag, radix, d);
            }
        }
        Self::from_mag(false, mag)
    }

    /// Canonical decimal text with optional leading `-`.
    pub(crate) fn parse_decimal_signed(text: &str) -> Self {
        let (neg, digits) = text.strip_prefix('-').map_or((false, text), |d| (true, d));
        let v = Self::parse_radix(digits, 10);
        Self::from_mag(neg, v.mag)
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    pub(crate) fn to_i64(&self) -> Option<i64> {
        if self.mag.len() > 2 {
            return None;
        }
        let lo = u64::from(self.mag.first().copied().unwrap_or(0));
        let hi = u64::from(self.mag.get(1).copied().unwrap_or(0));
        let u = (hi << 32) | lo;
        if self.neg {
            if u <= 1u64 << 63 { Some(0i64.wrapping_sub_unsigned(u)) } else { None }
        } else {
            i64::try_from(u).ok()
        }
    }

    /// Whether the value is in CPython's small-int cache (`-5..=256`).
    pub(crate) fn is_small(&self) -> bool {
        self.to_i64().is_some_and(|i| (-5..=256).contains(&i))
    }

    pub(crate) fn neg(&self) -> Self {
        Self::from_mag(!self.neg, self.mag.clone())
    }

    pub(crate) fn add(&self, other: &Self) -> Self {
        if self.neg == other.neg {
            return Self::from_mag(self.neg, mag_add(&self.mag, &other.mag));
        }
        match mag_cmp(&self.mag, &other.mag) {
            Ordering::Equal => Self::zero(),
            Ordering::Greater => Self::from_mag(self.neg, mag_sub(&self.mag, &other.mag)),
            Ordering::Less => Self::from_mag(other.neg, mag_sub(&other.mag, &self.mag)),
        }
    }

    pub(crate) fn sub(&self, other: &Self) -> Self {
        self.add(&other.neg())
    }

    pub(crate) fn mul(&self, other: &Self) -> Self {
        Self::from_mag(self.neg != other.neg, mag_mul(&self.mag, &other.mag))
    }

    /// Python's floor `divmod(self, other)`; `None` when `other` is zero.
    pub(crate) fn divmod_floor(&self, other: &Self) -> Option<(Self, Self)> {
        if other.is_zero() {
            return None;
        }
        let (q, r) = mag_divrem(&self.mag, &other.mag);
        if self.neg == other.neg {
            return Some((Self::from_mag(false, q), Self::from_mag(other.neg, r)));
        }
        if r.is_empty() {
            return Some((Self::from_mag(true, q), Self::zero()));
        }
        let q1 = mag_add(&q, &[1]);
        let r1 = mag_sub(&other.mag, &r);
        Some((Self::from_mag(true, q1), Self::from_mag(other.neg, r1)))
    }

    pub(crate) fn cmp_int(&self, other: &Self) -> Ordering {
        match (self.neg, other.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => mag_cmp(&self.mag, &other.mag),
            (true, true) => mag_cmp(&other.mag, &self.mag),
        }
    }

    /// Exact comparison with a float (`float_richcompare`); `None` for NaN.
    pub(crate) fn cmp_f64(&self, f: f64) -> Option<Ordering> {
        if f.is_nan() {
            return None;
        }
        if f.is_infinite() {
            return Some(if f > 0.0 { Ordering::Less } else { Ordering::Greater });
        }
        let (fneg, m, e) = f64_parts(f);
        if e >= 0 {
            let fv = Self::from_mag(fneg, mag_shl(&mag_of_u64(m), e.unsigned_abs()));
            Some(self.cmp_int(&fv))
        } else {
            let lhs = Self::from_mag(self.neg, mag_shl(&self.mag, e.unsigned_abs()));
            let rhs = Self::from_mag(fneg, mag_of_u64(m));
            Some(lhs.cmp_int(&rhs))
        }
    }

    /// `PyLong_AsDouble`: correctly rounded (half-even); `None` on overflow
    /// (`OverflowError: int too large to convert to float`).
    pub(crate) fn to_f64(&self) -> Option<f64> {
        let n = bit_len(&self.mag);
        let sign = if self.neg { -1.0 } else { 1.0 };
        if n <= 53 {
            let lo = u64::from(self.mag.first().copied().unwrap_or(0));
            let hi = u64::from(self.mag.get(1).copied().unwrap_or(0));
            #[expect(clippy::cast_precision_loss, reason = "at most 53 significant bits: exact")]
            let v = ((hi << 32) | lo) as f64;
            return Some(sign * v);
        }
        // Keep 54 bits (53 + a rounding bit) plus a sticky bit.
        let shift = n.saturating_sub(54);
        let (top, sticky) = mag_shr(&self.mag, shift);
        let lo = u64::from(top.first().copied().unwrap_or(0));
        let hi = u64::from(top.get(1).copied().unwrap_or(0));
        let mut m = (hi << 32) | lo;
        if m & 1 == 1 && (sticky || m & 2 == 2) {
            m = m.saturating_add(2);
        }
        m >>= 1;
        let exp = i64::try_from(shift).unwrap_or(i64::MAX).saturating_add(1);
        #[expect(clippy::cast_precision_loss, reason = "at most 54 significant bits after rounding: exact")]
        let mf = m as f64;
        let r = ldexp(mf, exp);
        if r.is_infinite() { None } else { Some(sign * r) }
    }

    /// `int / int` (`long_true_divide`). `Err(true)`: division by zero; `Err(false)`:
    /// `integer division result too large for a float`.
    pub(crate) fn true_div(&self, other: &Self) -> Result<f64, bool> {
        const MANT: i64 = 53;
        const MIN_EXP: i64 = -1021;
        const MAX_EXP: i64 = 1024;
        if other.is_zero() {
            return Err(true);
        }
        let sign = if self.neg == other.neg { 1.0 } else { -1.0 };
        if self.is_zero() {
            return Ok(sign * 0.0);
        }
        let a_bits = i64::try_from(bit_len(&self.mag)).unwrap_or(i64::MAX);
        let b_bits = i64::try_from(bit_len(&other.mag)).unwrap_or(i64::MAX);
        if a_bits <= MANT && b_bits <= MANT {
            let (Some(a), Some(b)) = (self.to_f64(), other.to_f64()) else { return Err(false) };
            return Ok(a / b);
        }
        let diff = a_bits.saturating_sub(b_bits);
        if diff > MAX_EXP {
            return Err(false);
        }
        if diff < MIN_EXP.saturating_sub(MANT).saturating_sub(1) {
            return Ok(sign * 0.0);
        }
        let shift = diff.max(MIN_EXP).saturating_sub(MANT).saturating_sub(2);
        let (x, mut inexact) =
            if shift <= 0 { (mag_shl(&self.mag, shift.unsigned_abs()), false) } else { mag_shr(&self.mag, shift.unsigned_abs()) };
        let (q, r) = mag_divrem(&x, &other.mag);
        if !r.is_empty() {
            inexact = true;
        }
        let x_bits = i64::try_from(bit_len(&q)).unwrap_or(0);
        let extra_bits = x_bits.max(MIN_EXP.saturating_sub(shift)).saturating_sub(MANT);
        let mask = 1u32 << u32::try_from(extra_bits.saturating_sub(1).clamp(0, 30)).unwrap_or(0);
        let mut qv = q;
        if inexact {
            match qv.first_mut() {
                Some(first) => *first |= 1,
                None => qv.push(1),
            }
        }
        let low = qv.first().copied().unwrap_or(0);
        if low & mask != 0 && low & (mask.wrapping_mul(3).wrapping_sub(1)) != 0 {
            qv = mag_add(&qv, &[mask]);
        }
        if let Some(first) = qv.first_mut() {
            *first &= !(mask.wrapping_mul(2).wrapping_sub(1));
        }
        let dx = Self::from_mag(false, qv).to_f64().unwrap_or(f64::INFINITY);
        if shift.saturating_add(x_bits) >= MAX_EXP && (shift.saturating_add(x_bits) > MAX_EXP || dx == ldexp(1.0, x_bits)) {
            return Err(false);
        }
        Ok(sign * ldexp(dx, shift))
    }

    /// `hash(int)` (`long_hash`): `|v| mod (2^61 - 1)` with the sign, `-1` -> `-2`.
    pub(crate) fn py_hash(&self) -> i64 {
        let mut x: u64 = 0;
        for &limb in self.mag.iter().rev() {
            let t = (u128::from(x) << 32) | u128::from(limb);
            x = u64::try_from(t.checked_rem(u128::from(HASH_MODULUS)).unwrap_or(0)).unwrap_or(0);
        }
        let mut h = i64::try_from(x).unwrap_or(0);
        if self.neg {
            h = h.wrapping_neg();
        }
        if h == -1 { -2 } else { h }
    }

    /// Decimal text (no digit limit; see the callers for CPython's 4300-digit check).
    pub(crate) fn to_decimal(&self) -> String {
        if self.mag.is_empty() {
            return "0".to_owned();
        }
        let mut chunks: Vec<u32> = Vec::new();
        let mut cur = self.mag.clone();
        while !cur.is_empty() {
            let (q, r) = mag_divrem_small(&cur, 1_000_000_000);
            chunks.push(r);
            cur = q;
        }
        let mut s = String::new();
        if self.neg {
            s.push('-');
        }
        for (i, c) in chunks.iter().rev().enumerate() {
            if i == 0 {
                s.push_str(&c.to_string());
            } else {
                s.push_str(&format!("{c:09}"));
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn big(s: &str) -> BigInt {
        BigInt::parse_decimal_signed(s)
    }

    #[test]
    fn arithmetic_and_text() {
        let a = big("123456789012345678901234567890");
        let b = big("-987654321098765432109876543210");
        assert_eq!(a.add(&b).to_decimal(), "-864197532086419753208641975320");
        assert_eq!(a.mul(&b).to_decimal(), "-121932631137021795226185032733622923332237463801111263526900");
        let (q, r) = b.divmod_floor(&a).unwrap();
        assert_eq!((q.to_decimal(), r.to_decimal()), ("-9".to_owned(), "123456780012345678001234567800".to_owned()));
        let (q, r) = big("-7").divmod_floor(&big("2")).unwrap();
        assert_eq!((q.to_decimal(), r.to_decimal()), ("-4".to_owned(), "1".to_owned()));
        let (q, r) = big("7").divmod_floor(&big("-3")).unwrap();
        assert_eq!((q.to_decimal(), r.to_decimal()), ("-3".to_owned(), "-2".to_owned()));
        assert_eq!(BigInt::parse_radix("ff", 16).to_decimal(), "255");
        assert_eq!(big("-9223372036854775808").to_i64(), Some(i64::MIN));
        assert_eq!(big("9223372036854775808").to_i64(), None);
    }

    #[test]
    fn float_conversions() {
        assert_eq!(big("9007199254740993").to_f64(), Some(9_007_199_254_740_992.0));
        assert_eq!(big("18014398509481987").to_f64(), Some(18_014_398_509_481_988.0));
        assert_eq!(BigInt::parse_radix(&"f".repeat(256), 16).to_f64(), None);
        assert_eq!(big("1").true_div(&big("3")), Ok(1.0 / 3.0));
        let ten400 = big(&format!("1{}", "0".repeat(400)));
        assert_eq!(big("1").true_div(&ten400), Ok(0.0));
        assert_eq!(ten400.true_div(&big("1")), Err(false));
        assert_eq!(ten400.true_div(&ten400), Ok(1.0));
        assert_eq!(big("10").cmp_f64(10.5), Some(Ordering::Less));
        assert_eq!(big("-1").py_hash(), -2);
        assert_eq!(big("2305843009213693951").py_hash(), 0);
    }
}
