// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python `repr()` / `str()` / `format()` of [`PyValue`]s (pitfall P31).
//!
//! Rust's `{}` prints `1` for `1.0_f64`, `true` for `True`, `1e16` for `1e+16`, and
//! quotes strings differently; CPACT writes Python's forms into logs and results.

use crate::py_str::is_printable;
use crate::value::{PyDate, PyDateTime, PyValue};
use std::fmt::Write as _;

/// `repr(x)`.
#[must_use]
pub fn repr(v: &PyValue) -> String {
    let mut out = String::new();
    write_repr(&mut out, v);
    out
}

/// `str(x)` (also `f"{x}"` and `format(x, "")`).
#[must_use]
pub fn str(v: &PyValue) -> String {
    match v {
        PyValue::Str(s) => s.clone(),
        PyValue::Date(d) => date_str(d),
        PyValue::DateTime(dt) => datetime_str(dt),
        _ => repr(v),
    }
}

fn write_repr(out: &mut String, v: &PyValue) {
    match v {
        PyValue::None => out.push_str("None"),
        PyValue::Bool(true) => out.push_str("True"),
        PyValue::Bool(false) => out.push_str("False"),
        PyValue::Int(i) => {
            let _ = write!(out, "{i}");
        }
        PyValue::BigInt(digits) => out.push_str(digits),
        PyValue::Float(f) => out.push_str(&float_repr(*f)),
        PyValue::Str(s) => out.push_str(&str_repr(s)),
        PyValue::List(items) => {
            out.push('[');
            write_items(out, items);
            out.push(']');
        }
        PyValue::Tuple(items) => {
            out.push('(');
            write_items(out, items);
            if items.len() == 1 {
                out.push(',');
            }
            out.push(')');
        }
        PyValue::Dict(d) => {
            out.push('{');
            for (i, (k, v)) in d.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_repr(out, &k.0);
                out.push_str(": ");
                write_repr(out, v);
            }
            out.push('}');
        }
        PyValue::Date(d) => {
            let _ = write!(out, "datetime.date({}, {}, {})", d.year, d.month, d.day);
        }
        PyValue::DateTime(dt) => out.push_str(&datetime_repr(dt)),
    }
}

fn write_items(out: &mut String, items: &[PyValue]) {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_repr(out, item);
    }
}

/// `repr(s)` for a `str`: Python's quote choice and escapes.
#[must_use]
pub fn str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len().saturating_add(2));
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c < ' ' || c == '\x7f' => {
                let _ = write!(out, "\\x{:02x}", u32::from(c));
            }
            c if c.is_ascii() || is_printable(c) => out.push(c),
            c => {
                let cp = u32::from(c);
                let _ = if cp <= 0xff {
                    write!(out, "\\x{cp:02x}")
                } else if cp <= 0xffff {
                    write!(out, "\\u{cp:04x}")
                } else {
                    write!(out, "\\U{cp:08x}")
                };
            }
        }
    }
    out.push(quote);
    out
}

/// Shortest round-trip digits and decimal exponent of a finite, non-zero-signed `f64`
/// (`value = 0.d1d2d3... * 10^decpt`), via Rust's shortest `{:e}` formatting.
fn shortest_digits(f: f64) -> (String, i32) {
    let sci = format!("{:e}", f.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exp: i32 = exp.parse().unwrap_or(0);
    (digits, exp.saturating_add(1))
}

/// `repr(float)` / `str(float)`.
#[must_use]
pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".to_owned();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    let sign = if f.is_sign_negative() { "-" } else { "" };
    if f == 0.0 {
        return format!("{sign}0.0");
    }
    let (digits, decpt) = shortest_digits(f);
    let ndigits = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    if decpt <= -4 || decpt > 16 {
        let (first, rest) = digits.split_at_checked(1).unwrap_or((digits.as_str(), ""));
        let exp = decpt.saturating_sub(1);
        let exp_sign = if exp < 0 { '-' } else { '+' };
        let dot = if rest.is_empty() { String::new() } else { format!(".{rest}") };
        format!("{sign}{first}{dot}e{exp_sign}{:02}", exp.unsigned_abs())
    } else if decpt <= 0 {
        let zeros = "0".repeat(usize::try_from(decpt.unsigned_abs()).unwrap_or(0));
        format!("{sign}0.{zeros}{digits}")
    } else if decpt >= ndigits {
        let zeros = "0".repeat(usize::try_from(decpt.saturating_sub(ndigits)).unwrap_or(0));
        format!("{sign}{digits}{zeros}.0")
    } else {
        let at = usize::try_from(decpt).unwrap_or(0);
        let (int, frac) = digits.split_at_checked(at).unwrap_or((digits.as_str(), ""));
        format!("{sign}{int}.{frac}")
    }
}

/// `f"{x:.{precision}f}"` / `"%.{precision}f" % x`: correctly rounded, ties to even on
/// the exact binary value (Python's behaviour).
#[must_use]
pub fn format_fixed(f: f64, precision: usize) -> String {
    if f.is_nan() {
        return "nan".to_owned();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    // Rust's `{:.N}` is correctly rounded from the exact binary value with ties to even
    // (verified against CPython in the tests below), which is what Python does.
    format!("{f:.precision$}")
}

/// `round(x, ndigits)` for a float and `ndigits >= 0`.
#[must_use]
pub fn round(f: f64, ndigits: usize) -> f64 {
    if !f.is_finite() {
        return f;
    }
    format_fixed(f, ndigits).parse().unwrap_or(f)
}

/// `PyOS_double_to_string(x, code, precision, alt ? Py_DTSF_ALT : 0, NULL)` for the
/// codes `e`/`E`/`f`/`F`/`g`/`G` (`"%.{prec}{code}" % x`, `format(x, ".{prec}{code}")`).
/// Moved here from `py_logging` (consolidation pass 3).
#[must_use]
pub fn double_to_string(x: f64, code: char, prec: usize, alt: bool) -> String {
    let upper = code.is_ascii_uppercase();
    if x.is_nan() {
        return if upper { "NAN" } else { "nan" }.to_owned();
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x.is_infinite() {
        return format!("{sign}{}", if upper { "INF" } else { "inf" });
    }
    let a = x.abs();
    let exp_form = |mantissa_prec: usize, strip: bool| -> String {
        let s = format!("{a:.mantissa_prec$e}");
        let (mant, exp) = s.split_once('e').unwrap_or((s.as_str(), "0"));
        let exp: i32 = exp.parse().unwrap_or(0);
        let mut mant = mant.to_owned();
        if strip && mant.contains('.') {
            mant = mant.trim_end_matches('0').trim_end_matches('.').to_owned();
        }
        if alt && !mant.contains('.') {
            mant.push('.');
        }
        let e = if upper { 'E' } else { 'e' };
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{mant}{e}{esign}{:02}", exp.unsigned_abs())
    };
    let body = match code.to_ascii_lowercase() {
        'e' => exp_form(prec, false),
        'f' => {
            let mut s = format!("{a:.prec$}");
            if alt && prec == 0 {
                s.push('.');
            }
            s
        }
        // CATCH-ALL: 'g'.
        _ => {
            let p = prec.max(1);
            let s = format!("{a:.prec$e}", prec = p.saturating_sub(1));
            let exp: i64 = s.split_once('e').and_then(|(_, e)| e.parse().ok()).unwrap_or(0);
            let decpt = exp.saturating_add(1);
            let p_i = i64::try_from(p).unwrap_or(i64::MAX);
            if decpt <= -4 || decpt > p_i {
                exp_form(p.saturating_sub(1), !alt)
            } else {
                let decimals = usize::try_from(p_i.saturating_sub(decpt)).unwrap_or(0);
                let mut s = format!("{a:.decimals$}");
                if !alt && s.contains('.') {
                    s = s.trim_end_matches('0').trim_end_matches('.').to_owned();
                }
                if alt && !s.contains('.') {
                    s.push('.');
                }
                s
            }
        }
    };
    format!("{sign}{body}")
}

/// `format(x, "g")` (precision 6) of a float.
#[must_use]
pub fn format_g(x: f64) -> String {
    double_to_string(x, 'g', 6, false)
}

fn date_str(d: &PyDate) -> String {
    format!("{:04}-{:02}-{:02}", d.year, d.month, d.day)
}

fn offset_str(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let s = seconds.unsigned_abs();
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if sec == 0 {
        format!("{sign}{h:02}:{m:02}")
    } else {
        format!("{sign}{h:02}:{m:02}:{sec:02}")
    }
}

fn datetime_str(dt: &PyDateTime) -> String {
    // ruamel's TimeStamp.__str__: self.isoformat('T' if self._yaml['t'] else ' ').
    let sep = if dt.ruamel.is_some_and(|r| r.timestamp && r.t) { 'T' } else { ' ' };
    let mut out = format!("{}{sep}{:02}:{:02}:{:02}", date_str(&dt.date), dt.hour, dt.minute, dt.second);
    if dt.microsecond != 0 {
        let _ = write!(out, ".{:06}", dt.microsecond);
    }
    if let Some(off) = dt.utc_offset_seconds {
        out.push_str(&offset_str(off));
    }
    out
}

fn timedelta_repr(seconds: i32) -> String {
    let days = seconds.div_euclid(86_400);
    let secs = seconds.rem_euclid(86_400);
    match (days, secs) {
        (0, 0) => "datetime.timedelta(0)".to_owned(),
        (0, s) => format!("datetime.timedelta(seconds={s})"),
        (d, 0) => format!("datetime.timedelta(days={d})"),
        (d, s) => format!("datetime.timedelta(days={d}, seconds={s})"),
    }
}

fn datetime_repr(dt: &PyDateTime) -> String {
    let mut fields = vec![
        i64::from(dt.date.year),
        i64::from(dt.date.month),
        i64::from(dt.date.day),
        i64::from(dt.hour),
        i64::from(dt.minute),
        i64::from(dt.second),
        i64::from(dt.microsecond),
    ];
    for _ in 0..2 {
        if fields.last() == Some(&0) {
            fields.pop();
        }
    }
    let joined = fields.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
    // `Py_TYPE(self)->tp_name`: ruamel's TimeStamp prints its plain class name.
    let ty = if dt.ruamel.is_some_and(|r| r.timestamp) { "TimeStamp" } else { "datetime.datetime" };
    let tz_name = dt.ruamel.and_then(|r| r.tz_name);
    match (dt.utc_offset_seconds, tz_name) {
        (None, _) => format!("{ty}({joined})"),
        // datetime.timezone(delta, name): repr shows the name.
        (Some(off), Some(name)) => {
            format!("{ty}({joined}, tzinfo=datetime.timezone({}, {}))", timedelta_repr(off), str_repr(&name.text()))
        }
        (Some(0), None) => format!("{ty}({joined}, tzinfo=datetime.timezone.utc)"),
        (Some(off), None) => format!("{ty}({joined}, tzinfo=datetime.timezone({}))", timedelta_repr(off)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{PyDict, PyKey};

    // Expected values are CPython 3.11 output.
    #[test]
    fn float_repr_matches_python() {
        let cases: &[(f64, &str)] = &[
            (1.0, "1.0"),
            (0.1, "0.1"),
            (-0.0, "-0.0"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (1e15, "1000000000000000.0"),
            (123_456_789_012_345_680.0, "1.2345678901234568e+17"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.5e-7, "1.5e-07"),
            (3.07, "3.07"),
            (100.0, "100.0"),
            (1.0 / 3.0, "0.3333333333333333"),
            (2.5e-300, "2.5e-300"),
            (f64::MAX, "1.7976931348623157e+308"),
            (f64::NAN, "nan"),
            (f64::NEG_INFINITY, "-inf"),
        ];
        for (f, want) in cases {
            assert_eq!(float_repr(*f), *want, "repr({f:e})");
        }
    }

    #[test]
    fn fixed_formatting_rounds_like_python() {
        assert_eq!(format_fixed(0.125, 2), "0.12");
        assert_eq!(format_fixed(0.375, 2), "0.38");
        assert_eq!(format_fixed(2.675, 2), "2.67");
        assert_eq!(format_fixed(0.5, 0), "0");
        assert_eq!(format_fixed(1.5, 0), "2");
        assert_eq!(format_fixed(-0.0, 1), "-0.0");
        assert_eq!(format_fixed(3.0649, 2), "3.06");
        assert!((round(2.675, 2) - 2.67).abs() < 1e-12);
    }

    #[test]
    fn str_repr_matches_python() {
        assert_eq!(str_repr("a'b"), "\"a'b\"");
        assert_eq!(str_repr("a'b\""), "'a\\'b\"'");
        assert_eq!(str_repr("C:\\x\n\t\x07\x7f"), "'C:\\\\x\\n\\t\\x07\\x7f'");
        assert_eq!(str_repr("\u{e9}\u{1f4c1}"), "'\u{e9}\u{1f4c1}'");
        assert_eq!(str_repr("\u{a0}\u{200b}\u{10ffff}"), "'\\xa0\\u200b\\U0010ffff'");
    }

    #[test]
    fn container_repr_matches_python() {
        let mut d = PyDict::new();
        d.insert(PyKey::str("a"), PyValue::List(vec![PyValue::Int(1), PyValue::Float(2.0), PyValue::None]));
        d.insert(PyKey(PyValue::Bool(true)), PyValue::Tuple(vec![PyValue::Str("x".into())]));
        assert_eq!(repr(&PyValue::Dict(d)), "{'a': [1, 2.0, None], True: ('x',)}");
        assert_eq!(repr(&PyValue::Tuple(vec![])), "()");
        assert_eq!(str(&PyValue::Str("x".into())), "x");
    }

    #[test]
    fn datetime_forms_match_python() {
        let date = PyDate { year: 2024, month: 1, day: 2 };
        let dt = |s, us, off| PyDateTime { date, hour: 3, minute: 4, second: s, microsecond: us, utc_offset_seconds: off, ruamel: None };
        assert_eq!(repr(&PyValue::Date(date)), "datetime.date(2024, 1, 2)");
        assert_eq!(str(&PyValue::Date(date)), "2024-01-02");
        assert_eq!(repr(&PyValue::DateTime(dt(0, 0, None))), "datetime.datetime(2024, 1, 2, 3, 4)");
        assert_eq!(repr(&PyValue::DateTime(dt(0, 5, Some(0)))), "datetime.datetime(2024, 1, 2, 3, 4, 0, 5, tzinfo=datetime.timezone.utc)");
        assert_eq!(
            repr(&PyValue::DateTime(dt(9, 0, Some(-18_000)))),
            "datetime.datetime(2024, 1, 2, 3, 4, 9, tzinfo=datetime.timezone(datetime.timedelta(days=-1, seconds=68400)))"
        );
        assert_eq!(str(&PyValue::DateTime(dt(9, 120, Some(19_800)))), "2024-01-02 03:04:09.000120+05:30");
    }

    #[test]
    fn general_format_matches_python() {
        // Moved from cpact_pylibs::tabulate::pynum (CPython 3.11 `format(x, "g")`).
        for (f, want) in [
            (1.0, "1"),
            (95.0, "95"),
            (0.1, "0.1"),
            (1e-5, "1e-05"),
            (123_456.0, "123456"),
            (1_234_567.0, "1.23457e+06"),
            (999_999.5, "1e+06"),
            (0.0001, "0.0001"),
            (2.5e-5, "2.5e-05"),
            (-0.0, "-0"),
            (1e100, "1e+100"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
        ] {
            assert_eq!(format_g(f), want, "{f}");
        }
    }
}
