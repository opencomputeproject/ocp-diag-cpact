// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python operators the validator relies on, over [`PyValue`]: `==`, `<` (with CPython's
//! `TypeError` text), exact int/float comparison, and jsonschema's `_utils.equal` /
//! `_utils.unbool` / `_utils.uniq`.

use cpact_pyshim::py_sort::py_list_sort;
use cpact_pyshim::value::{PyDateTime, PyValue};
use std::cmp::Ordering;

/// A Python number (`bool` counts as `int` here, as in CPython arithmetic).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Num<'a> {
    Int(i64),
    /// Canonical decimal digits of an `int` outside the `i64` range.
    Big(&'a str),
    Float(f64),
}

pub(crate) fn num(v: &PyValue) -> Option<Num<'_>> {
    match v {
        PyValue::Bool(b) => Some(Num::Int(i64::from(*b))),
        PyValue::Int(i) => Some(Num::Int(*i)),
        PyValue::BigInt(s) => Some(Num::Big(s)),
        PyValue::Float(f) => Some(Num::Float(*f)),
        // CATCH-ALL: every other type is not a number.
        _ => None,
    }
}

/// 2**63 as an `f64` (exact).
const TWO_63: f64 = 9_223_372_036_854_775_808.0;

/// `f.trunc()` as an `i64` when `-2**63 <= f < 2**63`.
pub(crate) fn trunc_i64(f: f64) -> Option<i64> {
    let t = f.trunc();
    if t.is_finite() && (-TWO_63..TWO_63).contains(&t) {
        #[expect(clippy::cast_possible_truncation, reason = "range-checked above; integral, so exact")]
        Some(t as i64)
    } else {
        None
    }
}

/// Exact `int` <=> `float` comparison (CPython `float_richcompare`).
fn cmp_int_float(i: i64, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    if f >= TWO_63 {
        return Some(Ordering::Less);
    }
    if f < -TWO_63 {
        return Some(Ordering::Greater);
    }
    let t = trunc_i64(f)?;
    match i.cmp(&t) {
        Ordering::Equal => {
            let tf = f.trunc();
            Some(if f > tf {
                Ordering::Less
            } else if f < tf {
                Ordering::Greater
            } else {
                Ordering::Equal
            })
        }
        other => Some(other),
    }
}

/// Compare two canonical signed decimal integer strings.
fn cmp_dec(a: &str, b: &str) -> Ordering {
    let (an, am) = a.strip_prefix('-').map_or((false, a), |m| (true, m));
    let (bn, bm) = b.strip_prefix('-').map_or((false, b), |m| (true, m));
    let am = am.trim_start_matches('0');
    let bm = bm.trim_start_matches('0');
    let an = an && !am.is_empty();
    let bn = bn && !bm.is_empty();
    match (an, bn) {
        (false, true) => Ordering::Greater,
        (true, false) => Ordering::Less,
        _ => {
            let mag = am.len().cmp(&bm.len()).then_with(|| am.cmp(bm));
            if an { mag.reverse() } else { mag }
        }
    }
}

/// Exact big-int <=> float comparison.
fn cmp_big_float(s: &str, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    if f.is_infinite() {
        return Some(if f > 0.0 { Ordering::Less } else { Ordering::Greater });
    }
    let t = f.trunc();
    // `{:.0}` prints the exact decimal expansion of an integral float.
    let digits = format!("{t:.0}");
    let digits = if digits == "-0" { "0".to_owned() } else { digits };
    match cmp_dec(s, &digits) {
        Ordering::Equal => Some(if f > t {
            Ordering::Less
        } else if f < t {
            Ordering::Greater
        } else {
            Ordering::Equal
        }),
        other => Some(other),
    }
}

/// Python's numeric ordering; `None` when a NaN is involved.
pub(crate) fn num_cmp(a: Num<'_>, b: Num<'_>) -> Option<Ordering> {
    match (a, b) {
        (Num::Int(x), Num::Int(y)) => Some(x.cmp(&y)),
        (Num::Float(x), Num::Float(y)) => x.partial_cmp(&y),
        (Num::Int(i), Num::Float(f)) => cmp_int_float(i, f),
        (Num::Float(f), Num::Int(i)) => cmp_int_float(i, f).map(Ordering::reverse),
        // A big int lies outside the i64 range, so its sign decides.
        (Num::Big(s), Num::Int(_)) => Some(if s.starts_with('-') { Ordering::Less } else { Ordering::Greater }),
        (Num::Int(_), Num::Big(s)) => Some(if s.starts_with('-') { Ordering::Greater } else { Ordering::Less }),
        (Num::Big(x), Num::Big(y)) => Some(cmp_dec(x, y)),
        (Num::Big(s), Num::Float(f)) => cmp_big_float(s, f),
        (Num::Float(f), Num::Big(s)) => cmp_big_float(s, f).map(Ordering::reverse),
    }
}

/// Days since 0001-01-01 for a proleptic Gregorian date.
fn ordinal(y: i32, m: u8, d: u8) -> i64 {
    const CUM: [i64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let leap = |yy: i64| (yy % 4 == 0 && yy % 100 != 0) || yy % 400 == 0;
    let year = i64::from(y);
    let y = year.saturating_sub(1);
    let before_month = CUM.get(usize::from(m).saturating_sub(1)).copied().unwrap_or(0);
    let leap_day = i64::from(m > 2 && leap(year));
    y.saturating_mul(365)
        .saturating_add(y / 4)
        .saturating_sub(y / 100)
        .saturating_add(y / 400)
        .saturating_add(before_month)
        .saturating_add(leap_day)
        .saturating_add(i64::from(d))
}

fn dt_key(dt: &PyDateTime) -> (i64, u32) {
    let secs = ordinal(dt.date.year, dt.date.month, dt.date.day)
        .saturating_mul(86_400)
        .saturating_add(i64::from(dt.hour).saturating_mul(3600))
        .saturating_add(i64::from(dt.minute).saturating_mul(60))
        .saturating_add(i64::from(dt.second))
        .saturating_sub(i64::from(dt.utc_offset_seconds.unwrap_or(0)));
    (secs, dt.microsecond)
}

/// `datetime` ordering; `Err` for naive vs aware (only `==` is allowed then).
fn dt_cmp(a: &PyDateTime, b: &PyDateTime) -> Result<Ordering, ()> {
    if a.utc_offset_seconds.is_some() != b.utc_offset_seconds.is_some() {
        return Err(());
    }
    Ok(dt_key(a).cmp(&dt_key(b)))
}

/// Python `a == b`.
pub(crate) fn py_eq(a: &PyValue, b: &PyValue) -> bool {
    if let (Some(x), Some(y)) = (num(a), num(b)) {
        return num_cmp(x, y) == Some(Ordering::Equal);
    }
    match (a, b) {
        (PyValue::None, PyValue::None) => true,
        (PyValue::Str(x), PyValue::Str(y)) => x == y,
        (PyValue::List(x), PyValue::List(y)) | (PyValue::Tuple(x), PyValue::Tuple(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q))
        }
        (PyValue::Dict(x), PyValue::Dict(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w)))
        }
        (PyValue::Date(x), PyValue::Date(y)) => x == y,
        (PyValue::DateTime(x), PyValue::DateTime(y)) => dt_cmp(x, y) == Ok(Ordering::Equal),
        // CATCH-ALL: different types compare unequal in Python.
        _ => false,
    }
}

/// `Py_TYPE(x)->tp_name`, the type name CPython puts in `TypeError` /
/// `AttributeError` messages (`datetime.date`, not `date`).
pub(crate) fn tp_name(v: &PyValue) -> &'static str {
    v.tp_name()
}

/// The `TypeError` text of an unsupported rich comparison.
pub(crate) fn unsupported(op: &str, a: &PyValue, b: &PyValue) -> String {
    format!("'{op}' not supported between instances of '{}' and '{}'", tp_name(a), tp_name(b))
}

/// Python `a < b`; `Err` carries the `TypeError` message.
pub(crate) fn py_lt(a: &PyValue, b: &PyValue) -> Result<bool, String> {
    if let (Some(x), Some(y)) = (num(a), num(b)) {
        return Ok(num_cmp(x, y) == Some(Ordering::Less));
    }
    match (a, b) {
        (PyValue::Str(x), PyValue::Str(y)) => Ok(x < y),
        (PyValue::List(x), PyValue::List(y)) | (PyValue::Tuple(x), PyValue::Tuple(y)) => seq_lt(x, y),
        (PyValue::Date(x), PyValue::Date(y)) => Ok(x < y),
        (PyValue::DateTime(x), PyValue::DateTime(y)) => dt_cmp(x, y)
            .map(|o| o == Ordering::Less)
            .map_err(|()| "can't compare offset-naive and offset-aware datetimes".to_owned()),
        (PyValue::Date(_), PyValue::DateTime(_)) | (PyValue::DateTime(_), PyValue::Date(_)) => {
            Err("can't compare datetime.datetime to datetime.date".to_owned())
        }
        // CATCH-ALL: no `__lt__` between these types.
        _ => Err(unsupported("<", a, b)),
    }
}

/// Lexicographic `<` of two sequences (CPython `list_richcompare`).
pub(crate) fn seq_lt(x: &[PyValue], y: &[PyValue]) -> Result<bool, String> {
    for (p, q) in x.iter().zip(y) {
        if !py_eq(p, q) {
            return py_lt(p, q);
        }
    }
    Ok(x.len() < y.len())
}

/// Python rich comparison `a <op> b` for `<`, `<=`, `>`, `>=`.
pub(crate) fn py_compare(a: &PyValue, b: &PyValue, op: &str) -> Result<bool, String> {
    if let (Some(x), Some(y)) = (num(a), num(b)) {
        let o = num_cmp(x, y);
        return Ok(match op {
            "<" => o == Some(Ordering::Less),
            "<=" => matches!(o, Some(Ordering::Less | Ordering::Equal)),
            ">" => o == Some(Ordering::Greater),
            // CATCH-ALL: ">=" (the only other operator callers pass).
            _ => matches!(o, Some(Ordering::Greater | Ordering::Equal)),
        });
    }
    let ord = match (a, b) {
        (PyValue::Str(x), PyValue::Str(y)) => x.cmp(y),
        (PyValue::List(x), PyValue::List(y)) | (PyValue::Tuple(x), PyValue::Tuple(y)) => {
            if seq_lt(x, y)? {
                Ordering::Less
            } else if seq_lt(y, x)? {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
        // CATCH-ALL: schema bounds are numbers; anything else raises like CPython.
        _ => return Err(unsupported(op, a, b)),
    };
    Ok(match op {
        "<" => ord == Ordering::Less,
        "<=" => ord != Ordering::Greater,
        ">" => ord == Ordering::Greater,
        // CATCH-ALL: ">=".
        _ => ord != Ordering::Less,
    })
}

/// jsonschema `_utils.equal`: `==` that keeps `True`/`1` and `False`/`0` apart,
/// recursing into sequences and mappings.
pub(crate) fn js_equal(a: &PyValue, b: &PyValue) -> bool {
    if matches!(a, PyValue::Str(_)) || matches!(b, PyValue::Str(_)) {
        return py_eq(a, b);
    }
    match (a, b) {
        (PyValue::List(x) | PyValue::Tuple(x), PyValue::List(y) | PyValue::Tuple(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| js_equal(p, q))
        }
        (PyValue::Dict(x), PyValue::Dict(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| js_equal(v, w)))
        }
        // `unbool(one) == unbool(two)`: a bool only equals the same bool.
        (PyValue::Bool(x), PyValue::Bool(y)) => x == y,
        (PyValue::Bool(_), _) | (_, PyValue::Bool(_)) => false,
        // CATCH-ALL: plain `==` for everything else.
        _ => py_eq(a, b),
    }
}

/// `_utils.unbool(x)`: `True`/`False` become distinct sentinel objects.
#[derive(Clone, Copy)]
enum Unbooled<'a> {
    True,
    False,
    Value(&'a PyValue),
}

fn unbool(v: &PyValue) -> Unbooled<'_> {
    match v {
        PyValue::Bool(true) => Unbooled::True,
        PyValue::Bool(false) => Unbooled::False,
        // CATCH-ALL: everything else is itself.
        _ => Unbooled::Value(v),
    }
}

fn unbooled_lt(a: Unbooled<'_>, b: Unbooled<'_>) -> Result<bool, String> {
    match (a, b) {
        (Unbooled::Value(x), Unbooled::Value(y)) => py_lt(x, y),
        // `object()` has no ordering.
        _ => Err("'<' not supported between instances of 'object'".to_owned()),
    }
}

fn unbooled_equal(a: Unbooled<'_>, b: Unbooled<'_>) -> bool {
    match (a, b) {
        (Unbooled::True, Unbooled::True) | (Unbooled::False, Unbooled::False) => true,
        (Unbooled::Value(x), Unbooled::Value(y)) => js_equal(x, y),
        // CATCH-ALL: a sentinel equals only itself.
        _ => false,
    }
}

/// jsonschema `_utils.uniq`: sort and compare neighbours; on `TypeError` fall back to
/// the pairwise scan.
pub(crate) fn uniq(container: &[PyValue]) -> bool {
    let items: Vec<Unbooled<'_>> = container.iter().map(unbool).collect();
    let pick = |i: usize| items.get(i).copied().unwrap_or(Unbooled::False);
    let sorted = py_list_sort(items.len(), &mut |i, j| unbooled_lt(pick(i), pick(j)));
    match sorted {
        Ok(order) => {
            for pair in order.windows(2) {
                if let [i, j] = pair
                    && unbooled_equal(pick(*i), pick(*j))
                {
                    return false;
                }
            }
            true
        }
        Err(_) => {
            let mut seen: Vec<Unbooled<'_>> = Vec::new();
            for &e in &items {
                if seen.iter().any(|&i| unbooled_equal(i, e)) {
                    return false;
                }
                seen.push(e);
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_comparisons_are_exact() {
        assert_eq!(num_cmp(Num::Int(9_007_199_254_740_993), Num::Float(9_007_199_254_740_992.0)), Some(Ordering::Greater));
        assert_eq!(num_cmp(Num::Big("100000000000000000000"), Num::Float(1e20)), Some(Ordering::Equal));
        assert_eq!(num_cmp(Num::Big("-100000000000000000000"), Num::Int(5)), Some(Ordering::Less));
        assert_eq!(num_cmp(Num::Int(1), Num::Float(f64::NAN)), None);
        assert_eq!(num_cmp(Num::Int(1), Num::Float(1.5)), Some(Ordering::Less));
        assert_eq!(num_cmp(Num::Int(-1), Num::Float(-1.5)), Some(Ordering::Greater));
    }

    #[test]
    fn equal_keeps_bools_apart() {
        assert!(!js_equal(&PyValue::Bool(true), &PyValue::Int(1)));
        assert!(js_equal(&PyValue::Int(1), &PyValue::Float(1.0)));
        assert!(js_equal(&PyValue::List(vec![PyValue::Int(1)]), &PyValue::Tuple(vec![PyValue::Float(1.0)])));
        assert!(!js_equal(&PyValue::List(vec![PyValue::Bool(false)]), &PyValue::List(vec![PyValue::Int(0)])));
    }

    #[test]
    fn uniq_matches_python() {
        assert!(!uniq(&[PyValue::Int(1), PyValue::Float(1.0)]));
        assert!(uniq(&[PyValue::Int(1), PyValue::Bool(true)]));
        assert!(!uniq(&[PyValue::Bool(true), PyValue::Bool(true)]));
        assert!(uniq(&[PyValue::Str("a".into()), PyValue::Int(1)]));
    }
}
