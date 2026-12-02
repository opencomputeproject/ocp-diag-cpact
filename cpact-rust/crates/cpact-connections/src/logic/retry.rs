// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/retry.py` (`retry_call`).
//!
//! Port notes:
//! * `exceptions=` and `give_up_on=` (tuples of classes) are predicates over the
//!   callable's error type; an error outside `exceptions` propagates at once, as in
//!   Python.
//! * `time.sleep(delay)` runs between attempts through [`SysApi::sleep`]; its exception
//!   (negative/NaN delay) propagates out of `retry_call` ([`RetryError::Sleep`]).
//! * `success_predicate`: a failing result is kept as `last_result` and returned after
//!   the last attempt (Python returns it when it is not `None`). No CPACT caller passes a
//!   predicate; a callable returning Python `None` with a failing predicate has no Rust
//!   equivalent here.

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;

use super::sys_api::SysApi;

/// Why `retry_call` raised.
#[derive(Debug, Clone, PartialEq)]
pub enum RetryError<E> {
    /// The callable's exception (re-raised: outside `exceptions`, in `give_up_on`, or the
    /// last one after every attempt raised).
    Call(E),
    /// `time.sleep(delay)` raised.
    Sleep(PyException),
}

/// Keyword arguments of `retry_call` other than the callable and the exception classes.
pub struct RetryOptions<'a, T> {
    /// `retries=3`.
    pub retries: i64,
    /// `delay=5.0`.
    pub delay: f64,
    /// `logger=None`.
    pub logger: Option<&'a Logger>,
    /// `description="operation"`.
    pub description: &'a str,
    /// `success_predicate=None`.
    pub success_predicate: Option<&'a dyn Fn(&T) -> bool>,
}

impl<T> Default for RetryOptions<'_, T> {
    fn default() -> Self {
        Self { retries: 3, delay: 5.0, logger: None, description: "operation", success_predicate: None }
    }
}

/// `retry_call(func, *, retries, delay, exceptions, logger, description,
/// success_predicate, give_up_on)`. Python reference: cpact/system_connections/retry.py:20
///
/// `exceptions(e)` is `isinstance(e, exceptions)` (the default `(Exception,)` is
/// `|_| true`); `give_up_on(e)` is `give_up_on and isinstance(e, give_up_on)`.
///
/// # Errors
/// See [`RetryError`].
pub fn retry_call<T, E: std::fmt::Display>(
    mut func: impl FnMut() -> Result<T, E>,
    opts: &RetryOptions<'_, T>,
    exceptions: impl Fn(&E) -> bool,
    give_up_on: impl Fn(&E) -> bool,
    sys: &dyn SysApi,
) -> Result<T, RetryError<E>> {
    let retries = opts.retries;
    let description = opts.description;
    let mut attempt: i64 = 0;
    let mut last_exc: Option<E> = None;
    let mut last_result: Option<T> = None;

    while attempt < retries.max(1) {
        attempt = attempt.saturating_add(1);
        match func() {
            Ok(result) => {
                if opts.success_predicate.is_none_or(|p| p(&result)) {
                    if attempt > 1
                        && let Some(logger) = opts.logger
                    {
                        // Python reference: cpact/system_connections/retry.py:56
                        logger.info(format!("{description} succeeded on attempt {attempt}"));
                    }
                    return Ok(result);
                }
                last_result = Some(result);
                if let Some(logger) = opts.logger {
                    // Python reference: cpact/system_connections/retry.py:60
                    logger.warning(format!("{description} attempt {attempt}/{retries} did not succeed"));
                }
            }
            Err(exc) => {
                if !exceptions(&exc) || give_up_on(&exc) {
                    return Err(RetryError::Call(exc));
                }
                if let Some(logger) = opts.logger {
                    // Python reference: cpact/system_connections/retry.py:68
                    logger.warning(format!("{description} attempt {attempt}/{retries} failed: {exc}"));
                }
                last_exc = Some(exc);
            }
        }

        if attempt < retries {
            sys.sleep(opts.delay).map_err(RetryError::Sleep)?;
        }
    }

    if let Some(result) = last_result {
        return Ok(result);
    }
    match last_exc {
        Some(exc) => Err(RetryError::Call(exc)),
        // Unreachable: every attempt either returned, kept a result or kept an exception.
        None => Err(RetryError::Sleep(PyException::builtin("RuntimeError", "retry_call made no attempt"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeSys {
        sleeps: Mutex<Vec<f64>>,
    }

    impl SysApi for FakeSys {
        fn time(&self) -> f64 {
            0.0
        }
        fn monotonic(&self) -> f64 {
            0.0
        }
        fn sleep(&self, secs: f64) -> Result<(), PyException> {
            super::super::sys_api::check_sleep_secs(secs)?;
            self.sleeps.lock().unwrap().push(secs);
            Ok(())
        }
        fn uuid4(&self) -> String {
            String::new()
        }
    }

    #[test]
    fn retries_then_reraises_last() {
        let sys = FakeSys::default();
        let mut n = 0;
        let r: Result<(), RetryError<String>> = retry_call(
            || {
                n += 1;
                Err(format!("boom{n}"))
            },
            &RetryOptions { retries: 3, delay: 0.5, ..RetryOptions::default() },
            |_| true,
            |_| false,
            &sys,
        );
        assert_eq!(r, Err(RetryError::Call("boom3".to_owned())));
        assert_eq!(*sys.sleeps.lock().unwrap(), vec![0.5, 0.5]);
    }

    #[test]
    fn zero_retries_runs_once_without_sleep() {
        let sys = FakeSys::default();
        let r: Result<i32, RetryError<String>> =
            retry_call(|| Err("x".to_owned()), &RetryOptions { retries: 0, ..RetryOptions::default() }, |_| true, |_| false, &sys);
        assert_eq!(r, Err(RetryError::Call("x".to_owned())));
        assert!(sys.sleeps.lock().unwrap().is_empty());
    }

    #[test]
    fn negative_delay_raises_from_sleep() {
        let sys = FakeSys::default();
        let r: Result<i32, RetryError<String>> =
            retry_call(|| Err("x".to_owned()), &RetryOptions { delay: -1.0, ..RetryOptions::default() }, |_| true, |_| false, &sys);
        assert!(matches!(r, Err(RetryError::Sleep(e)) if e.message == "sleep length must be non-negative"));
    }
}
