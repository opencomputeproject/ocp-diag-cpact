// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python's `time` and `datetime` clocks for CPACT: `time.time()`, `time.gmtime`,
//! `time.localtime`, `time.strftime`, `datetime.now()`, `datetime.fromtimestamp(ts)` and
//! naive `datetime.strftime`, in the host's local time zone (via `chrono::Local`).
//!
//! Call sites (CPACT 3.11 sources, `scenario_recipe_creator` excluded):
//! `time.time()` (timings everywhere); `datetime.now().strftime("%Y%m%d_%H%M%S")`
//! (`utils/logger_utils.py:121`); `datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S")`
//! (`utils/custom_exception_handler.py:13`); `datetime.fromtimestamp(t).strftime(
//! "%Y-%m-%d %H:%M:%S")` (`core/orchestrator.py:278`, `executor/scenario_invoker.py:140`,
//! `executor/log_analyzer.py:299`); `str(datetime.fromtimestamp(t))`
//! (`scoring/score_result.py:492`); `time.strftime("%H:%M:%S", time.gmtime(d))`
//! (`core/orchestrator.py:284`, `executor/scenario_invoker.py:146`); and
//! `logging.Formatter.formatTime` (`time.localtime` + `"%Y-%m-%d %H:%M:%S"`,
//! `utils/logger_utils.py:160`). `ocptv` formats its own UTC timestamps.
//!
//! [`strftime`] implements the C-locale directives `%a %A %b %B %c %d %H %I %j %m %M %p
//! %S %U %w %W %x %X %y %Y %%` (`%c` is `%a %b %e %H:%M:%S %Y` in both the UCRT and glibc
//! C locales); any other directive raises `ValueError: Invalid format string` on Windows
//! (as the UCRT's `wcsftime` does) and is copied unchanged elsewhere. `%z`/`%Z` are not
//! implemented (no CPACT use).
//!
//! Local time: CPython calls the C runtime (`localtime_s` on Windows, `localtime_r`
//! elsewhere); this port asks `chrono::Local` (Windows time-zone API with per-year
//! rules; `TZ`/zoneinfo on Unix). They agree for the current rules of the zone; the
//! MSVC CRT applies this year's DST rules to every year and honours a `TZ` variable,
//! which chrono does not (UNVERIFIED for historical dates and `TZ` overrides).
//! Differential test: `tests/py_datetime_cases.rs` (`tools/oracle/capture_time_cases.py`).
//!
//! Python reference: CPython v3.11.9 `Modules/timemodule.c` (`time_time`, `time_localtime`,
//! `time_gmtime`, `time_strftime`), `Python/pytime.c` (`_PyTime_AsSecondsDouble`,
//! `_PyTime_ObjectToTime_t`, `_PyTime_localtime`, `_PyTime_gmtime`),
//! `Modules/_datetimemodule.c` (`datetime_best_possible`, `datetime_from_timet_and_us`,
//! `wrap_strftime`).

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike as _, Local, Offset as _, Timelike as _, Utc};

use crate::py_exception::{OsErrorArgs, PyException};
use crate::value::{PyDate, PyDateTime};

/// `time.struct_time` (with `tm_gmtoff`; `tm_zone` is not kept).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructTime {
    pub tm_year: i64,
    /// 1..=12
    pub tm_mon: u32,
    /// 1..=31
    pub tm_mday: u32,
    pub tm_hour: u32,
    pub tm_min: u32,
    pub tm_sec: u32,
    /// Monday = 0
    pub tm_wday: u32,
    /// 1..=366
    pub tm_yday: u32,
    /// 1 in daylight saving time, 0 if not, -1 unknown (`datetime.timetuple()` of a
    /// naive value).
    pub tm_isdst: i32,
    /// Seconds east of UTC.
    pub tm_gmtoff: i64,
}

/// `time.time()`: `_PyTime_AsSecondsDouble` of the system clock in nanoseconds.
#[must_use]
pub fn time_time() -> f64 {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    ns_to_seconds(ns)
}

/// `_PyTime_AsSecondsDouble(ns)`: an exact integer division when possible, otherwise
/// `(double)ns / 1e9`, rounding exactly as CPython's `(double)` casts do.
#[expect(clippy::cast_precision_loss, reason = "CPython converts the nanosecond count to double the same way")]
fn ns_to_seconds(ns: u128) -> f64 {
    if ns.is_multiple_of(1_000_000_000) { (ns / 1_000_000_000) as f64 } else { ns as f64 / 1e9 }
}

/// `_PyTime_ObjectToTime_t(secs, _PyTime_ROUND_FLOOR)` for a float argument.
fn floor_time_t(secs: f64) -> Result<i64, PyException> {
    if secs.is_nan() {
        return Err(PyException::builtin("ValueError", "Invalid value NaN (not a number)"));
    }
    let f = secs.floor();
    // PY_TIME_T_MIN <= f < PY_TIME_T_MAX (64-bit time_t), compared as doubles.
    #[expect(clippy::cast_precision_loss, reason = "CPython compares against (double)PY_TIME_T_MIN/MAX")]
    let in_range = (i64::MIN as f64) <= f && f < (i64::MAX as f64);
    if !in_range {
        return Err(PyException::builtin("OverflowError", "timestamp out of range for platform time_t"));
    }
    #[expect(clippy::cast_possible_truncation, reason = "integral and range-checked above; exact")]
    Ok(f as i64)
}

/// `OSError(EINVAL)` as the C runtime's `localtime_s`/`gmtime_s` failure surfaces.
fn einval() -> PyException {
    let args = OsErrorArgs { errno: Some(22), strerror: Some("Invalid argument".to_owned()), ..OsErrorArgs::default() };
    PyException::os_error("OSError", args)
}

/// UCRT `gmtime_s` range: `-43200 ..= _MAX__TIME64_T` (3001-01-19 21:59:59 UTC); outside
/// it fails with `EINVAL` (both bounds measured with the oracle).
const MSVC_MAX_TIME64: i64 = 32_536_850_399;
const MSVC_MIN_GMTIME: i64 = -43_200;
/// `localtime_s`'s limits: `0 ..= _MAX__TIME64_T - 14 h`, whatever the zone (measured
/// with the oracle).
const MSVC_MAX_LOCAL_TIME64: i64 = 32_536_799_999;

/// Days since 1970-01-01 → (year, month 1..=12, day 1..=31) in the proleptic Gregorian
/// calendar (Howard Hinnant's `civil_from_days`).
#[must_use]
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days.wrapping_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = doe
        .wrapping_sub(doe.div_euclid(1460))
        .wrapping_add(doe.div_euclid(36_524))
        .wrapping_sub(doe.div_euclid(146_096))
        .div_euclid(365);
    let doy = doe.wrapping_sub(yoe.wrapping_mul(365).wrapping_add(yoe.div_euclid(4)).wrapping_sub(yoe.div_euclid(100)));
    let mp = doy.wrapping_mul(5).wrapping_add(2).div_euclid(153);
    let d = doy.wrapping_sub(mp.wrapping_mul(153).wrapping_add(2).div_euclid(5)).wrapping_add(1);
    let m = if mp < 10 { mp.wrapping_add(3) } else { mp.wrapping_sub(9) };
    let y = yoe.wrapping_add(era.wrapping_mul(400)).wrapping_add(i64::from(m <= 2));
    (y, u32::try_from(m).unwrap_or(1), u32::try_from(d).unwrap_or(1))
}

fn is_leap(y: i64) -> bool {
    (y.rem_euclid(4) == 0 && y.rem_euclid(100) != 0) || y.rem_euclid(400) == 0
}

/// Day of the year (1..=366).
fn yday(y: i64, m: u32, d: u32) -> u32 {
    const CUM: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let month_index = usize::try_from(m.saturating_sub(1)).unwrap_or(0);
    CUM.get(month_index).copied().unwrap_or(0).saturating_add(d).saturating_add(u32::from(is_leap(y) && m > 2))
}

/// Broken-down UTC time for `secs` since the epoch (`tm_isdst` as given, `tm_gmtoff` 0).
#[must_use]
pub fn struct_time_from_epoch(secs: i64, isdst: i32) -> StructTime {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let u = |v: i64| u32::try_from(v).unwrap_or(0);
    StructTime {
        tm_year: y,
        tm_mon: m,
        tm_mday: d,
        tm_hour: u(rem.div_euclid(3600)),
        tm_min: u(rem.rem_euclid(3600).div_euclid(60)),
        tm_sec: u(rem.rem_euclid(60)),
        tm_wday: u(days.wrapping_add(3).rem_euclid(7)),
        tm_yday: yday(y, m, d),
        tm_isdst: isdst,
        tm_gmtoff: 0,
    }
}

/// `time.gmtime(secs)`.
///
/// # Errors
/// `ValueError` (NaN), `OverflowError` (outside `time_t`), and on Windows `OSError`
/// `[Errno 22] Invalid argument` outside `gmtime_s`'s range (-43200 ..= 3001-01-19).
pub fn gmtime(secs: f64) -> Result<StructTime, PyException> {
    let t = floor_time_t(secs)?;
    if cfg!(windows) && !(MSVC_MIN_GMTIME..=MSVC_MAX_TIME64).contains(&t) {
        return Err(einval());
    }
    let mut st = struct_time_from_epoch(t, 0);
    if cfg!(windows) && t < 0 {
        // The UCRT's gmtime_s derives the weekday from the day count truncated toward
        // zero, so 1969-12-31 (t in -43200..0) reports Thursday; reproduced (oracle).
        st.tm_wday = 3;
    }
    Ok(st)
}

/// The local time of the UTC instant `t` (whole seconds) with its UTC offset.
fn local_of(t: i64, nanos: u32) -> Result<DateTime<Local>, PyException> {
    if cfg!(windows) && !(0..=MSVC_MAX_LOCAL_TIME64).contains(&t) {
        return Err(einval());
    }
    DateTime::<Utc>::from_timestamp(t, nanos)
        .map(|utc| utc.with_timezone(&Local))
        .ok_or_else(|| PyException::builtin("OverflowError", "timestamp out of range for platform time_t"))
}

/// The zone's UTC offset at `secs` (seconds east of UTC), when chrono can map it.
fn offset_at(secs: i64) -> Option<i32> {
    DateTime::<Utc>::from_timestamp(secs, 0).map(|utc| utc.with_timezone(&Local).offset().fix().local_minus_utc())
}

/// `tm_isdst` of a local time: the offset exceeds the zone's standard offset (the smaller
/// of the offsets at 1 January and 1 July of that year, as `time.timezone` is derived).
fn isdst_of(year: i32, offset: i32) -> i32 {
    let probe = |month: u32| {
        chrono::NaiveDate::from_ymd_opt(year, month, 1)
            .and_then(|d| d.and_hms_opt(12, 0, 0))
            .and_then(|ndt| offset_at(ndt.and_utc().timestamp()))
    };
    match (probe(1), probe(7)) {
        (Some(jan), Some(jul)) => i32::from(offset > jan.min(jul)),
        // CATCH-ALL: probes outside chrono's range; no DST information.
        _ => 0,
    }
}

fn struct_time_from_local(dt: &DateTime<Local>) -> StructTime {
    let offset = dt.offset().fix().local_minus_utc();
    StructTime {
        tm_year: i64::from(dt.year()),
        tm_mon: dt.month(),
        tm_mday: dt.day(),
        tm_hour: dt.hour(),
        tm_min: dt.minute(),
        tm_sec: dt.second(),
        tm_wday: dt.weekday().num_days_from_monday(),
        tm_yday: dt.ordinal(),
        tm_isdst: isdst_of(dt.year(), offset),
        tm_gmtoff: i64::from(offset),
    }
}

/// `time.localtime(secs)`; also `logging.Formatter.converter`'s default.
///
/// # Errors
/// As [`gmtime`].
pub fn localtime(secs: f64) -> Result<StructTime, PyException> {
    let t = floor_time_t(secs)?;
    Ok(struct_time_from_local(&local_of(t, 0)?))
}

fn naive_from_local(dt: &DateTime<Local>, microsecond: u32) -> Result<PyDateTime, PyException> {
    let year = dt.year();
    if !(1..=9999).contains(&year) {
        return Err(PyException::builtin("ValueError", format!("year {year} is out of range")));
    }
    let u8_of = |v: u32| u8::try_from(v).unwrap_or(0);
    Ok(PyDateTime {
        date: PyDate { year, month: u8_of(dt.month()), day: u8_of(dt.day()) },
        hour: u8_of(dt.hour()),
        minute: u8_of(dt.minute()),
        second: u8_of(dt.second()),
        microsecond,
        utc_offset_seconds: None,
        ruamel: None,
    })
}

/// `datetime.datetime.now()`: naive local time with microseconds (`_PyTime_ROUND_FLOOR`).
///
/// # Errors
/// As [`localtime`] (unreachable for a sane system clock).
pub fn datetime_now() -> Result<PyDateTime, PyException> {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let secs = i64::try_from(ns / 1_000_000_000).unwrap_or(i64::MAX);
    let us = u32::try_from((ns % 1_000_000_000) / 1000).unwrap_or(0);
    naive_from_local(&local_of(secs, 0)?, us)
}

/// `_PyTime_RoundHalfEven`.
#[must_use]
pub fn round_half_even(x: f64) -> f64 {
    let rounded = x.round();
    if (x - rounded).abs() == 0.5 { 2.0 * (x / 2.0).round() } else { rounded }
}

/// `datetime.datetime.fromtimestamp(ts)`: naive local time; microseconds rounded
/// half-even (`_PyTime_ObjectToTimeval(..., _PyTime_ROUND_HALF_EVEN)`).
///
/// # Errors
/// `ValueError` (NaN, year out of range), `OverflowError` (outside `time_t`), `OSError`
/// (Windows: negative timestamps and years after 3000).
pub fn datetime_fromtimestamp(ts: f64) -> Result<PyDateTime, PyException> {
    if ts.is_nan() {
        return Err(PyException::builtin("ValueError", "Invalid value NaN (not a number)"));
    }
    // `_PyTime_DoubleToDenominator(d, &sec, &us, 1e6, HALF_EVEN)`: modf + round + carry.
    let mut intpart = ts.trunc();
    let mut frac = round_half_even((ts - intpart) * 1e6);
    if frac >= 1e6 {
        frac -= 1e6;
        intpart += 1.0;
    } else if frac < 0.0 {
        frac += 1e6;
        intpart -= 1.0;
    }
    let secs = floor_time_t(intpart)?;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "integral in [0, 1e6) after the carry above; exact")]
    let us = frac as u32;
    naive_from_local(&local_of(secs, 0)?, us)
}

/// `datetime.timetuple()` of a naive value (`tm_isdst` = -1).
#[must_use]
pub fn timetuple(dt: &PyDateTime) -> StructTime {
    let y = i64::from(dt.date.year);
    let (m, d) = (u32::from(dt.date.month), u32::from(dt.date.day));
    // Days since the epoch of the civil date, to get the weekday.
    let days = days_from_civil(y, m, d);
    StructTime {
        tm_year: y,
        tm_mon: m,
        tm_mday: d,
        tm_hour: u32::from(dt.hour),
        tm_min: u32::from(dt.minute),
        tm_sec: u32::from(dt.second),
        tm_wday: u32::try_from(days.wrapping_add(3).rem_euclid(7)).unwrap_or(0),
        tm_yday: yday(y, m, d),
        tm_isdst: -1,
        tm_gmtoff: 0,
    }
}

/// (year, month, day) → days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y.wrapping_sub(1) } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { i64::from(m).wrapping_sub(3) } else { i64::from(m).wrapping_add(9) };
    let doy = mp.wrapping_mul(153).wrapping_add(2).div_euclid(5).wrapping_add(i64::from(d)).wrapping_sub(1);
    let doe = yoe.wrapping_mul(365).wrapping_add(yoe.div_euclid(4)).wrapping_sub(yoe.div_euclid(100)).wrapping_add(doy);
    era.wrapping_mul(146_097).wrapping_add(doe).wrapping_sub(719_468)
}

/// `dt.strftime(fmt)` for a naive `datetime` (`wrap_strftime`): `%f` is the microsecond,
/// `%z`/`%Z` are empty, the rest goes to [`strftime`] with `dt.timetuple()`.
///
/// # Errors
/// As [`strftime`].
pub fn datetime_strftime(dt: &PyDateTime, fmt: &str) -> Result<String, PyException> {
    let mut newfmt = String::with_capacity(fmt.len());
    let mut it = fmt.chars();
    while let Some(c) = it.next() {
        if c != '%' {
            newfmt.push(c);
            continue;
        }
        match it.next() {
            Some('f') => {
                let _ = write!(newfmt, "{:06}", dt.microsecond);
            }
            Some('z' | 'Z') => {}
            Some(other) => {
                newfmt.push('%');
                newfmt.push(other);
            }
            None => newfmt.push('%'),
        }
    }
    strftime(&newfmt, &timetuple(dt))
}

/// `time.strftime(fmt, t)` for the C-locale directives (see the module notes).
///
/// # Errors
/// `ValueError: Invalid format string` for a directive the Windows CRT rejects
/// (including a trailing `%`); glibc (POSIX builds) copies unknown directives and a
/// trailing `%` instead.
pub fn strftime(fmt: &str, t: &StructTime) -> Result<String, PyException> {
    const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November",
        "December",
    ];
    let day = DAYS.get(usize::try_from(t.tm_wday).unwrap_or(0)).copied().unwrap_or("");
    let month = MONTHS.get(usize::try_from(t.tm_mon.saturating_sub(1)).unwrap_or(0)).copied().unwrap_or("");
    let abbr = |s: &'static str| s.get(..3).unwrap_or(s);
    let hour12 = match t.tm_hour.rem_euclid(12) {
        0 => 12,
        h => h,
    };
    // 0-based day of the year; weekday with Sunday = 0 and with Monday = 0.
    let yday0 = t.tm_yday.saturating_sub(1);
    let wday_sun = t.tm_wday.wrapping_add(1).rem_euclid(7);
    let week_sun = yday0.saturating_add(7).saturating_sub(wday_sun) / 7;
    let week_mon = yday0.saturating_add(7).saturating_sub(t.tm_wday) / 7;
    let yy = t.tm_year.rem_euclid(100);
    let mut out = String::new();
    let mut it = fmt.chars();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let _ = match it.next() {
            Some('Y') => write!(out, "{}", t.tm_year),
            Some('y') => write!(out, "{yy:02}"),
            Some('m') => write!(out, "{:02}", t.tm_mon),
            Some('d') => write!(out, "{:02}", t.tm_mday),
            Some('H') => write!(out, "{:02}", t.tm_hour),
            Some('I') => write!(out, "{hour12:02}"),
            Some('M') => write!(out, "{:02}", t.tm_min),
            Some('S') => write!(out, "{:02}", t.tm_sec),
            Some('j') => write!(out, "{:03}", t.tm_yday),
            Some('w') => write!(out, "{wday_sun}"),
            Some('U') => write!(out, "{week_sun:02}"),
            Some('W') => write!(out, "{week_mon:02}"),
            Some('p') => write!(out, "{}", if t.tm_hour < 12 { "AM" } else { "PM" }),
            Some('a') => write!(out, "{}", abbr(day)),
            Some('A') => write!(out, "{day}"),
            Some('b') => write!(out, "{}", abbr(month)),
            Some('B') => write!(out, "{month}"),
            Some('x') => write!(out, "{:02}/{:02}/{yy:02}", t.tm_mon, t.tm_mday),
            Some('X') => write!(out, "{:02}:{:02}:{:02}", t.tm_hour, t.tm_min, t.tm_sec),
            Some('c') => write!(
                out,
                "{} {} {:>2} {:02}:{:02}:{:02} {}",
                abbr(day),
                abbr(month),
                t.tm_mday,
                t.tm_hour,
                t.tm_min,
                t.tm_sec,
                t.tm_year
            ),
            Some('%') => write!(out, "%"),
            Some(other) if !cfg!(windows) => write!(out, "%{other}"),
            // glibc copies a trailing '%' (Linux oracle: `time.strftime("abc%")` == "abc%").
            None if !cfg!(windows) => write!(out, "%"),
            // CATCH-ALL: the Windows CRT rejects other directives and a trailing '%'.
            _ => return Err(PyException::builtin("ValueError", "Invalid format string")),
        };
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gmtime_civil() {
        let t = gmtime(951_782_400.5).unwrap(); // 2000-02-29 00:00:00 UTC
        assert_eq!((t.tm_year, t.tm_mon, t.tm_mday, t.tm_wday, t.tm_yday), (2000, 2, 29, 1, 60));
        assert_eq!(strftime("%Y-%m-%d %H:%M:%S", &gmtime(0.0).unwrap()).unwrap(), "1970-01-01 00:00:00");
        assert_eq!(days_from_civil(2000, 2, 29), 11_016);
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn time_time_is_exact_for_whole_seconds() {
        assert_eq!(ns_to_seconds(1_700_000_000_000_000_000), 1_700_000_000.0);
        assert!(time_time() > 1_700_000_000.0);
    }

    #[test]
    fn datetime_strftime_handles_f_and_z() {
        let dt = PyDateTime {
            date: PyDate { year: 2026, month: 11, day: 3 },
            hour: 8,
            minute: 9,
            second: 10,
            microsecond: 42,
            utc_offset_seconds: None,
            ruamel: None,
        };
        assert_eq!(datetime_strftime(&dt, "%Y%m%d_%H%M%S.%f%z%Z").unwrap(), "20261103_080910.000042");
        assert_eq!(strftime("%a %j %U %W", &timetuple(&dt)).unwrap(), "Tue 307 44 44");
    }
}
