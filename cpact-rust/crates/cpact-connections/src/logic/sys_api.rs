// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The injected effect bundle ([`Boundaries`]) and the Python runtime primitives the
//! connection classes use: `time.time`/`time.monotonic`/`time.sleep`, `uuid.uuid4`
//! ([`SysApi`]), `threading.Event` ([`PyEvent`]), `queue.Queue` ([`PyQueue`]) and
//! `threading.Thread` naming ([`thread_name`]).
//!
//! `time`/`uuid` sit behind [`SysApi`] so the differential tests can script them
//! (virtual clock, sequential ids) exactly as the Python-side fakes do; the real impl is
//! [`RealSys`].

use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use cpact_pyshim::py_datetime;
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::value::PyValue;

use crate::docker::DockerApi;
use crate::docker::real::RealDockerApi;
use crate::http::HttpApi;
use crate::http::real::RealHttpApi;
use crate::libevents::LibrarySink;
use crate::process::ProcessApi;
use crate::process::real::RealProcessApi;
use crate::ssh::SshApi;
use crate::ssh::real::RealSshApi;
use crate::tunnel::TunnelApi;
use crate::tunnel::real::RealTunnelApi;

use super::pylib_output::PyLoggingSink;

/// `lock.acquire()` that survives poisoning (a panicking holder is a bug the `main`
/// backstop reports; the data stays usable as in Python).
pub(crate) fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `time`, `uuid` and `platform` as the connection classes use them.
pub trait SysApi: Send + Sync {
    /// `time.time()`.
    fn time(&self) -> f64;
    /// `time.monotonic()`.
    fn monotonic(&self) -> f64;
    /// `time.sleep(secs)`.
    ///
    /// # Errors
    /// `ValueError` (negative, NaN) / `OverflowError` (too large), as CPython 3.11.
    fn sleep(&self, secs: f64) -> Result<(), PyException>;
    /// `str(uuid.uuid4())`.
    fn uuid4(&self) -> String;
}

/// `_PyTime_t` range check of a seconds value (int64 nanoseconds). Message as the
/// Windows oracle prints it (Linux UNVERIFIED).
fn check_pytime_range(secs: f64) -> Result<(), PyException> {
    if (secs * 1e9).abs() >= 9.223_372_036_854_776e18 {
        return Err(PyException::builtin("OverflowError", "timestamp out of range for platform time_t"));
    }
    Ok(())
}

/// `time.sleep` argument check (CPython 3.11 `_PyTime_FromObject` / `pysleep`), checked
/// against the oracle: NaN → `ValueError`, out of range (including `-inf`) →
/// `OverflowError`, then negative → `ValueError`.
///
/// # Errors
/// As [`SysApi::sleep`].
pub fn check_sleep_secs(secs: f64) -> Result<Duration, PyException> {
    if secs.is_nan() {
        return Err(PyException::builtin("ValueError", "Invalid value NaN (not a number)"));
    }
    check_pytime_range(secs)?;
    if secs < 0.0 {
        return Err(PyException::builtin("ValueError", "sleep length must be non-negative"));
    }
    Ok(Duration::try_from_secs_f64(secs).unwrap_or(Duration::ZERO))
}

/// `time.sleep(secs)` for a Python value: the seconds to hand to [`SysApi::sleep`].
///
/// # Errors
/// What CPython 3.11's `_PyTime_FromObject` raises first (oracle-checked):
/// `TypeError: '<type>' object cannot be interpreted as an integer` for non-numbers,
/// `OverflowError: timestamp too large to convert to C _PyTime_t` for an `int` beyond
/// the nanosecond range.
pub fn sleep_arg(secs: &PyValue) -> Result<f64, PyException> {
    match secs {
        PyValue::Float(f) => Ok(*f),
        PyValue::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        PyValue::Int(i) if i.checked_mul(1_000_000_000).is_some() => Ok(cpact_pyshim::py_builtins::int_to_float(*i)),
        PyValue::Int(_) | PyValue::BigInt(_) => {
            Err(PyException::builtin("OverflowError", "timestamp too large to convert to C _PyTime_t"))
        }
        // CATCH-ALL: not a number.
        other => Err(PyException::builtin(
            "TypeError",
            format!("'{}' object cannot be interpreted as an integer", other.tp_name()),
        )),
    }
}

/// The process clock, `std::thread::sleep` and random version-4 UUIDs.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealSys;

fn monotonic_origin() -> Instant {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    *ORIGIN.get_or_init(Instant::now)
}

impl SysApi for RealSys {
    fn time(&self) -> f64 {
        py_datetime::time_time()
    }

    fn monotonic(&self) -> f64 {
        monotonic_origin().elapsed().as_secs_f64()
    }

    fn sleep(&self, secs: f64) -> Result<(), PyException> {
        let d = check_sleep_secs(secs)?;
        std::thread::sleep(d);
        Ok(())
    }

    fn uuid4(&self) -> String {
        uuid4_random()
    }
}

/// A random version-4 UUID in `str(uuid.uuid4())` form. Randomness comes from the
/// standard library's per-process random hash keys mixed with a counter and the clock
/// (task ids only need to be unique, as in CPACT).
#[must_use]
pub fn uuid4_random() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let state = std::hash::RandomState::new();
    let mut bytes = [0_u8; 16];
    for (half, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut h = state.build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        h.write_usize(half);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        for (dst, src) in chunk.iter_mut().zip(h.finish().to_le_bytes()) {
            *dst = src;
        }
    }
    if let Some(b) = bytes.get_mut(6) {
        *b = (*b & 0x0f) | 0x40;
    }
    if let Some(b) = bytes.get_mut(8) {
        *b = (*b & 0x3f) | 0x80;
    }
    format_uuid(&bytes)
}

/// `str(uuid.UUID(bytes=b))`.
#[must_use]
pub fn format_uuid(bytes: &[u8; 16]) -> String {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let part = |a: usize, b: usize| hex.get(a..b).unwrap_or_default().to_owned();
    format!("{}-{}-{}-{}-{}", part(0, 8), part(8, 12), part(12, 16), part(16, 20), part(20, 32))
}

/// Every effect the connection classes have, injected. The factory uses
/// [`Boundaries::real`]; tests pass mocks or replays.
#[derive(Clone)]
pub struct Boundaries {
    /// `subprocess` / `os` process groups.
    pub process: Arc<dyn ProcessApi>,
    /// `paramiko`.
    pub ssh: Arc<dyn SshApi>,
    /// `sshtunnel`.
    pub tunnel: Arc<dyn TunnelApi>,
    /// `requests`.
    pub http: Arc<dyn HttpApi>,
    /// `docker` SDK.
    pub docker: Arc<dyn DockerApi>,
    /// `time`, `uuid`.
    pub sys: Arc<dyn SysApi>,
    /// `platform.system().lower() == "windows"` (LocalConnection) and the
    /// `sys.platform`-dependent branches. Defaults to the build target.
    pub is_windows: bool,
}

impl std::fmt::Debug for Boundaries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Boundaries").field("is_windows", &self.is_windows).finish_non_exhaustive()
    }
}

impl Boundaries {
    /// The real impls, with library output routed through `py_logging`
    /// ([`PyLoggingSink`]).
    #[must_use]
    pub fn real() -> Self {
        let sink: Arc<dyn LibrarySink> = PyLoggingSink::shared();
        Self {
            process: Arc::new(RealProcessApi::new()),
            ssh: Arc::new(RealSshApi::with_sink(Arc::clone(&sink))),
            tunnel: Arc::new(RealTunnelApi::with_sink(Arc::clone(&sink))),
            http: Arc::new(RealHttpApi::with_sink(sink)),
            docker: Arc::new(RealDockerApi::new()),
            sys: Arc::new(RealSys),
            is_windows: cfg!(windows),
        }
    }
}

// ---------------------------------------------------------------------------------------
// threading / queue
// ---------------------------------------------------------------------------------------

/// `threading._counter`: the `N` of the next default thread name.
static THREAD_COUNTER: AtomicU64 = AtomicU64::new(0);

/// `threading.Thread(target=f)` default name: `Thread-N (f)` (Python 3.10+). Every Python
/// `Thread()` CPACT creates calls this, in Python's order, so names in
/// `threading.excepthook` output match. Threads created inside third-party libraries
/// (paramiko `Transport`, sshtunnel servers) also advance Python's counter; they do not
/// here (UNVERIFIED for runs that open SSH connections before such a message).
#[must_use]
pub fn thread_name(target: &str) -> String {
    let n = THREAD_COUNTER.fetch_add(1, Ordering::SeqCst).saturating_add(1);
    format!("Thread-{n} ({target})")
}

/// `threading.TIMEOUT_MAX` (Windows: `0xFFFFFFFF` ms; POSIX: `PY_TIMEOUT_MAX` seconds).
pub const TIMEOUT_MAX: f64 = if cfg!(windows) { 4_294_967.0 } else { 9_223_372_036.0 };

// ---------------------------------------------------------------------------------------
// Timeouts as Python values
// ---------------------------------------------------------------------------------------

/// A `timeout` Python value as the float `float + timeout` would use
/// ([`crate::process::timeout_operand`]).
pub use crate::process::timeout_operand;

/// `time.time() + timeout` (Python's deadline arithmetic).
///
/// # Errors
/// As [`timeout_operand`].
pub fn float_add(now: f64, timeout: &PyValue) -> Result<f64, PyException> {
    Ok(now + timeout_operand(timeout)?)
}

/// `timeout > 0` for a `timeout` Python value (`Condition.wait`).
///
/// # Errors
/// `TypeError: '>' not supported between instances of '<type>' and 'int'`.
fn timeout_positive(timeout: &PyValue) -> Result<bool, PyException> {
    match timeout {
        PyValue::Bool(b) => Ok(*b),
        PyValue::Int(i) => Ok(*i > 0),
        PyValue::BigInt(d) => Ok(!d.starts_with('-')),
        PyValue::Float(f) => Ok(*f > 0.0),
        // CATCH-ALL: no ordering between these types and `int`.
        other => Err(PyException::builtin(
            "TypeError",
            format!("'>' not supported between instances of '{}' and 'int'", other.tp_name()),
        )),
    }
}

/// `_PyTime_FromSecondsObject` for a positive `int` timeout (`lock.acquire(True, t)`):
/// the seconds, after CPython's checks (oracle: `10**10` → `timestamp too large to
/// convert to C _PyTime_t`, `4294968` → `timeout value is too large` on Windows).
fn int_lock_timeout(secs: Option<i64>) -> Result<f64, PyException> {
    let Some(secs) = secs.filter(|s| s.checked_mul(1_000_000_000).is_some()) else {
        return Err(PyException::builtin("OverflowError", "timestamp too large to convert to C _PyTime_t"));
    };
    let f = cpact_pyshim::py_builtins::int_to_float(secs);
    if f > TIMEOUT_MAX {
        return Err(PyException::builtin("OverflowError", "timeout value is too large"));
    }
    Ok(f)
}

/// `threading.Event`.
#[derive(Debug, Default)]
pub struct PyEvent {
    flag: Mutex<bool>,
    cond: Condvar,
}

impl PyEvent {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `event.set()`.
    pub fn set(&self) {
        *lock(&self.flag) = true;
        self.cond.notify_all();
    }

    /// `event.is_set()`.
    #[must_use]
    pub fn is_set(&self) -> bool {
        *lock(&self.flag)
    }

    /// `event.wait(timeout)`: the flag on return. `None` waits forever; zero, negative
    /// and NaN timeouts only check the flag.
    ///
    /// # Errors
    /// When the flag is not set yet: `OverflowError` for a timeout outside `_PyTime_t`
    /// (`inf`) or above `threading.TIMEOUT_MAX` (4294967 s on Windows), as the oracle.
    pub fn wait(&self, timeout: Option<f64>) -> Result<bool, PyException> {
        let mut g = lock(&self.flag);
        if *g {
            return Ok(true);
        }
        let Some(t) = timeout else {
            while !*g {
                g = self.cond.wait(g).unwrap_or_else(PoisonError::into_inner);
            }
            return Ok(true);
        };
        if t.is_nan() || t <= 0.0 {
            return Ok(*g);
        }
        check_pytime_range(t)?;
        if t > TIMEOUT_MAX {
            return Err(PyException::builtin("OverflowError", "timeout value is too large"));
        }
        let deadline = Instant::now().checked_add(Duration::try_from_secs_f64(t).unwrap_or(Duration::ZERO));
        while !*g {
            let Some(deadline) = deadline else {
                g = self.cond.wait(g).unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (ng, _) =
                self.cond.wait_timeout(g, deadline.saturating_duration_since(now)).unwrap_or_else(PoisonError::into_inner);
            g = ng;
        }
        Ok(*g)
    }

    /// `event.wait(timeout)` for a `timeout` Python value: a set flag returns `True`
    /// without looking at `timeout` (`Event.wait`); otherwise `Condition.wait` tests
    /// `timeout > 0` and passes a positive one to `lock.acquire(True, timeout)`.
    ///
    /// # Errors
    /// `TypeError` for a non-number; `OverflowError` for a timeout outside `_PyTime_t` /
    /// above `threading.TIMEOUT_MAX` (texts checked against the oracle).
    pub fn wait_py(&self, timeout: &PyValue) -> Result<bool, PyException> {
        if self.is_set() {
            return Ok(true);
        }
        match timeout {
            PyValue::None => self.wait(None),
            PyValue::Float(f) => self.wait(Some(*f)),
            other => {
                if !timeout_positive(other)? {
                    return self.wait(Some(0.0));
                }
                let secs = match other {
                    PyValue::Bool(b) => Some(i64::from(*b)),
                    PyValue::Int(i) => Some(*i),
                    // CATCH-ALL: a positive `BigInt` (beyond `i64`).
                    _ => None,
                };
                self.wait(Some(int_lock_timeout(secs)?))
            }
        }
    }
}

/// `queue.Queue` (unbounded; only `put` and `get_nowait` are used).
#[derive(Debug)]
pub struct PyQueue<T> {
    items: Mutex<VecDeque<T>>,
}

impl<T> Default for PyQueue<T> {
    fn default() -> Self {
        Self { items: Mutex::new(VecDeque::new()) }
    }
}

impl<T> PyQueue<T> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `q.put(item)`.
    pub fn put(&self, item: T) {
        lock(&self.items).push_back(item);
    }

    /// `q.get_nowait()`; `None` is `queue.Empty`.
    pub fn get_nowait(&self) -> Option<T> {
        lock(&self.items).pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_shape() {
        let u = uuid4_random();
        assert_eq!(u.len(), 36);
        assert_eq!(u.as_bytes()[14], b'4');
        assert!(matches!(u.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        assert_ne!(u, uuid4_random());
    }

    #[test]
    fn sleep_errors_match_cpython() {
        assert_eq!(check_sleep_secs(-1.0).unwrap_err().final_line(), "ValueError: sleep length must be non-negative");
        assert_eq!(check_sleep_secs(f64::NAN).unwrap_err().final_line(), "ValueError: Invalid value NaN (not a number)");
        assert_eq!(
            check_sleep_secs(f64::NEG_INFINITY).unwrap_err().final_line(),
            "OverflowError: timestamp out of range for platform time_t"
        );
        assert!(check_sleep_secs(0.0).is_ok());
    }

    #[test]
    fn event_wait_python_values() {
        // Texts from the oracle (`threading.Event().wait(t)`, Windows).
        let e = PyEvent::new();
        let err = |t: PyValue| e.wait_py(&t).unwrap_err().final_line();
        assert_eq!(err(PyValue::Str("5".into())), "TypeError: '>' not supported between instances of 'str' and 'int'");
        assert_eq!(err(PyValue::List(vec![])), "TypeError: '>' not supported between instances of 'list' and 'int'");
        assert_eq!(
            err(PyValue::BigInt("1000000000000000000000000000000".into())),
            "OverflowError: timestamp too large to convert to C _PyTime_t"
        );
        assert_eq!(err(PyValue::Int(10_000_000_000)), "OverflowError: timestamp too large to convert to C _PyTime_t");
        if cfg!(windows) {
            assert_eq!(err(PyValue::Int(4_294_968)), "OverflowError: timeout value is too large");
        }
        assert!(!e.wait_py(&PyValue::Bool(false)).unwrap());
        assert!(!e.wait_py(&PyValue::Int(-1)).unwrap());
        assert!(!e.wait_py(&PyValue::BigInt("-1000000000000000000000000000000".into())).unwrap());
        assert!(!e.wait_py(&PyValue::Float(f64::NAN)).unwrap());
        e.set();
        // A set flag never looks at the timeout.
        assert!(e.wait_py(&PyValue::Str("5".into())).unwrap());
    }

    #[test]
    fn sleep_args_match_cpython() {
        let err = |v: PyValue| sleep_arg(&v).unwrap_err().final_line();
        assert_eq!(err(PyValue::None), "TypeError: 'NoneType' object cannot be interpreted as an integer");
        assert_eq!(err(PyValue::Str("5".into())), "TypeError: 'str' object cannot be interpreted as an integer");
        assert_eq!(
            err(PyValue::BigInt("1000000000000000000000000000000".into())),
            "OverflowError: timestamp too large to convert to C _PyTime_t"
        );
        assert_eq!(sleep_arg(&PyValue::Bool(true)).unwrap(), 1.0);
        assert_eq!(sleep_arg(&PyValue::Int(30)).unwrap(), 30.0);
    }

    #[test]
    fn event_wait() {
        let e = PyEvent::new();
        assert!(!e.wait(Some(0.01)).unwrap());
        assert!(!e.wait(Some(-1.0)).unwrap());
        assert!(!e.wait(Some(f64::NAN)).unwrap());
        assert_eq!(e.wait(Some(f64::INFINITY)).unwrap_err().message, "timestamp out of range for platform time_t");
        e.set();
        assert!(e.wait(None).unwrap());
        assert!(e.wait(Some(0.0)).unwrap());
        assert!(e.wait(Some(f64::INFINITY)).unwrap());
    }
}
