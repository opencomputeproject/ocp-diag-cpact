// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Limits for regular expressions supplied by recipes (diagnostic/output analysis,
//! expected_output, JSON patterns).
//!
//! Python reference: `cpact/utils/regex_guard.py`.
//!
//! - patterns longer than [`MAX_PATTERN_LENGTH`] are rejected;
//! - patterns with a quantified group that itself contains a quantifier (`(a+)+`) are
//!   logged as a warning;
//! - inputs larger than the analysis limit fail the step instead of being silently
//!   truncated (`CPACT_MAX_ANALYSIS_MB`, default 256);
//! - matches that take longer than [`SLOW_MATCH_SECONDS`] are logged.
//!
//! `compile_recipe_regex` is `functools.lru_cache(maxsize=512)` in Python: a cache hit
//! returns the same compiled pattern without re-running the checks (so the nested
//! quantifier warning is logged once per cached key). Python's cache key distinguishes
//! `compile_recipe_regex(p)` from `compile_recipe_regex(p, 0)`; [`compile_recipe_regex`]
//! takes the flags as `Option` for that reason.
//!
//! `re` compile warnings (`FutureWarning: Possible nested set ...`) are issued through
//! `py_re::compile_at`, attributed to `cpact/utils/regex_guard.py:77` under the default
//! filters (once per message and location; none again for a pattern `re._cache` holds).
//! The file name is `py_warnings::module_file` (D12).

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use indexmap::IndexMap;

use cpact_pyshim::py_builtins::float_from_str;
use cpact_pyshim::py_fmt::{format_fixed, str_repr};
use cpact_pyshim::py_logging::{Level, get_logger};
use cpact_pyshim::py_ops;
use cpact_pyshim::py_re::{self, Flags, ReError, Regex, re_exception};
use cpact_pyshim::py_str;
use cpact_pyshim::py_warnings::{self, WarningLocation};
use cpact_pyshim::value::PyValue;

use cpact_pyshim::py_env::{EnvSource, OsEnv};
use cpact_pyshim::py_exception::{PyException, ToPyException};
use cpact_pyshim::py_os_path;

/// Python reference: `cpact/utils/regex_guard.py:35`.
pub const MAX_PATTERN_LENGTH: usize = 4096;
/// Python reference: `cpact/utils/regex_guard.py:36`.
pub const DEFAULT_MAX_ANALYSIS_MB: i32 = 256;
/// Python reference: `cpact/utils/regex_guard.py:37`.
pub const ENV_MAX_ANALYSIS_MB: &str = "CPACT_MAX_ANALYSIS_MB";
/// Python reference: `cpact/utils/regex_guard.py:38`.
pub const SLOW_MATCH_SECONDS: f64 = 5.0;

/// A group containing + or * that is itself followed by +, * or {n,}.
/// Python reference: `cpact/utils/regex_guard.py:41`.
const NESTED_QUANTIFIER_RE: &str = r"\((?:[^()\\]|\\.)*[+*](?:[^()\\]|\\.)*\)(?:[+*]|\{\d*,\d*\})";

/// Python logger name (`logging.getLogger("test_logger")`).
const LOGGER: &str = "test_logger";

const LRU_MAXSIZE: usize = 512;
const MIB: f64 = 1_048_576.0;

/// Errors of this module. `RegexLimit` is `RegexLimitError(ValueError)`; the others
/// are the Python exceptions that propagate through the same calls.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegexGuardError {
    /// `cpact.utils.regex_guard.RegexLimitError`; `cause` is the `re.error` it was
    /// raised from (`raise ... from exc`).
    #[error("{message}")]
    RegexLimit { message: String, cause: Option<Box<PyException>> },
    /// Any other Python exception (`OverflowError` from `re`, `OSError` from
    /// `os.path.getsize`, `TypeError` for an unhashable pattern, ...).
    #[error("{0}")]
    Other(PyException),
}

impl ToPyException for RegexGuardError {
    fn to_py_exception(&self) -> PyException {
        match self {
            Self::RegexLimit { message, cause } => {
                let e = PyException::new("cpact.utils.regex_guard", "RegexLimitError", message.clone());
                match cause {
                    Some(c) => e.with_cause((**c).clone()),
                    None => e,
                }
            }
            Self::Other(e) => e.clone(),
        }
    }
}

impl RegexGuardError {
    /// A `RegexLimitError(message)` without a cause.
    #[must_use]
    pub fn limit(message: String) -> Self {
        Self::RegexLimit { message, cause: None }
    }

    /// `isinstance(e, RegexLimitError)`.
    #[must_use]
    pub fn is_regex_limit(&self) -> bool {
        matches!(self, Self::RegexLimit { .. })
    }

    /// A match-time engine error: [`ReError::Limit`] is reported as `RegexLimitError`
    /// (CPython has no backtracking limit; this port needs one).
    #[must_use]
    pub fn from_match_error(e: &ReError) -> Self {
        match e {
            ReError::Limit(m) => Self::limit(format!("regex evaluation limit exceeded: {m}")),
            // CATCH-ALL: other `re` errors keep their Python class.
            _ => Self::Other(re_exception(e)),
        }
    }
}

/// The analysis limit in characters (Python `int`). Held as an integral `f64` because
/// `int(mb * 1024 * 1024)` can exceed any machine integer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnalysisLimit(f64);

impl AnalysisLimit {
    /// `size > limit`.
    #[must_use]
    pub fn exceeded_by(self, size: u64) -> bool {
        // Exact below 2^53; larger inputs cannot exist in memory.
        let hi = u32::try_from(size >> 32).unwrap_or(u32::MAX);
        let lo = u32::try_from(size & 0xFFFF_FFFF).unwrap_or(u32::MAX);
        let size = f64::from(hi) * 4_294_967_296.0 + f64::from(lo);
        size > self.0
    }

    /// `str(limit // (1024 * 1024))`.
    #[must_use]
    pub fn mb_floor(self) -> String {
        let v = (self.0 / MIB).floor() + 0.0;
        format!("{v:.0}")
    }

    /// `str(limit)`.
    #[must_use]
    pub fn as_python_str(self) -> String {
        format!("{:.0}", self.0 + 0.0)
    }
}

/// `max_analysis_chars()`.
///
/// # Errors
/// `OverflowError`/`ValueError` from `int()` of an infinite or NaN `float`.
pub fn max_analysis_chars() -> Result<AnalysisLimit, RegexGuardError> {
    max_analysis_chars_with(&OsEnv)
}

/// [`max_analysis_chars`] against `env`.
///
/// # Errors
/// See [`max_analysis_chars`].
pub fn max_analysis_chars_with(env: &dyn EnvSource) -> Result<AnalysisLimit, RegexGuardError> {
    let raw = env.get(ENV_MAX_ANALYSIS_MB).unwrap_or_default();
    // try: mb = float(raw) if raw.strip() else DEFAULT; except ValueError: mb = DEFAULT
    let default = f64::from(DEFAULT_MAX_ANALYSIS_MB);
    let mb = if py_str::strip(&raw).is_empty() { default } else { float_from_str(&raw).unwrap_or(default) };
    let product = mb * 1024.0 * 1024.0;
    // int(mb * 1024 * 1024): ValueError for NaN, OverflowError for infinity.
    py_ops::int(&PyValue::Float(product)).map_err(RegexGuardError::Other)?;
    Ok(AnalysisLimit(product.trunc()))
}

type CacheKey = (String, Option<u32>);

struct Lru {
    map: IndexMap<CacheKey, Arc<Regex>>,
}

fn cache() -> &'static Mutex<Lru> {
    static CACHE: OnceLock<Mutex<Lru>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Lru { map: IndexMap::new() }))
}

fn nested_quantifier_re() -> Option<&'static Regex> {
    static RE: OnceLock<Result<Regex, ReError>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(NESTED_QUANTIFIER_RE, Flags::NONE)).as_ref().ok()
}

/// `compile_recipe_regex(pattern[, flags])`: compile a recipe-supplied regex after
/// applying the length/shape checks. `flags: None` is the one-argument call.
///
/// # Errors
/// `RegexLimitError` (too long, invalid); `OverflowError`/`ValueError` from `re` pass
/// through as in Python.
pub fn compile_recipe_regex(pattern: &str, flags: Option<Flags>) -> Result<Arc<Regex>, RegexGuardError> {
    let key: CacheKey = (pattern.to_owned(), flags.map(Flags::bits));
    {
        let mut lru = match cache().lock() {
            Ok(l) => l,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(idx) = lru.map.get_index_of(&key) {
            let last = lru.map.len().saturating_sub(1);
            lru.map.move_index(idx, last);
            if let Some((_, re)) = lru.map.get_index(last) {
                return Ok(Arc::clone(re));
            }
        }
    }
    let compiled = Arc::new(compile_uncached(pattern, flags.unwrap_or(Flags::NONE))?);
    let mut lru = match cache().lock() {
        Ok(l) => l,
        Err(poisoned) => poisoned.into_inner(),
    };
    lru.map.insert(key, Arc::clone(&compiled));
    if lru.map.len() > LRU_MAXSIZE {
        lru.map.shift_remove_index(0);
    }
    Ok(compiled)
}

/// `compile_recipe_regex(pattern, ...)` for any Python value: the `lru_cache` wrapper
/// raises `TypeError` for unhashable arguments before the function runs.
///
/// # Errors
/// See [`compile_recipe_regex`]; `RegexLimitError` for non-`str` hashable values.
pub fn compile_recipe_regex_value(pattern: &PyValue, flags: Option<Flags>) -> Result<Arc<Regex>, RegexGuardError> {
    match pattern {
        PyValue::Str(s) => compile_recipe_regex(s, flags),
        p if !p.is_hashable() => Err(RegexGuardError::Other(PyException::builtin(
            "TypeError",
            format!("unhashable type: '{}'", p.type_name()),
        ))),
        p => Err(RegexGuardError::limit(format!("Regex must be a string, got {}", p.type_name()))),
    }
}

fn compile_uncached(pattern: &str, flags: Flags) -> Result<Regex, RegexGuardError> {
    let len = py_str::len(pattern);
    if len > MAX_PATTERN_LENGTH {
        return Err(RegexGuardError::limit(format!(
            "Regex is {len} characters long; the limit is {MAX_PATTERN_LENGTH}"
        )));
    }
    let head = str_repr(py_str::prefix(pattern, 200));
    if nested_quantifier_re().is_some_and(|re| matches!(re.search(pattern), Ok(Some(_)))) {
        // Python reference: cpact/utils/regex_guard.py:71
        get_logger(LOGGER).log(
            Level::Warning,
            &format!(
                "Regex {head} has a nested quantifier and may backtrack catastrophically on large inputs; \
                 consider making it more specific."
            ),
        );
    }
    // Python reference: cpact/utils/regex_guard.py:77 (`re.compile` issues the parser's
    // FutureWarnings attributed to this line, and checks `re._cache` first).
    let filename = py_warnings::module_file(&["cpact", "utils", "regex_guard.py"]);
    let at = WarningLocation { filename: &filename, lineno: 77, line: "        return re.compile(pattern, flags)" };
    match py_re::compile_at(pattern, flags, &at) {
        Ok(re) => Ok(re),
        // except re.error as exc: raise RegexLimitError(...) from exc
        Err(e @ ReError::Error { .. }) => Err(RegexGuardError::RegexLimit {
            message: format!("Invalid regex {head}: {e}"),
            cause: Some(Box::new(PyException::new("re", "error", e.to_string()))),
        }),
        // Accepted pattern the engine cannot run: treated like an invalid regex so callers
        // take their literal fallback (CPython would compile it).
        Err(e @ ReError::Unsupported(_)) => Err(RegexGuardError::limit(format!("Invalid regex {head}: {e}"))),
        Err(e) => Err(RegexGuardError::Other(re_exception(&e))),
    }
}

/// `check_input_size(text, what)` for a `str`.
///
/// # Errors
/// `RegexLimitError` above the limit; the limit's own errors.
pub fn check_input_size(text: &str, what: &str) -> Result<(), RegexGuardError> {
    check_size(u64::try_from(py_str::len(text)).unwrap_or(u64::MAX), what, &OsEnv)
}

/// `check_input_size(text, what)` for any value (`len()` only for `str`; else 0).
///
/// # Errors
/// See [`check_input_size`].
pub fn check_input_size_value(text: &PyValue, what: &str) -> Result<(), RegexGuardError> {
    match text {
        PyValue::Str(s) => check_input_size(s, what),
        // CATCH-ALL: `len(text) if isinstance(text, (str, bytes)) else 0`.
        _ => check_size(0, what, &OsEnv),
    }
}

fn check_size(size: u64, what: &str, env: &dyn EnvSource) -> Result<(), RegexGuardError> {
    let limit = max_analysis_chars_with(env)?;
    if limit.exceeded_by(size) {
        return Err(RegexGuardError::limit(format!(
            "{what} is {size} characters, above the {} MB analysis limit; set {ENV_MAX_ANALYSIS_MB} to analyse \
             larger inputs",
            limit.mb_floor()
        )));
    }
    Ok(())
}

/// [`check_input_size`] with a size and environment (tests).
///
/// # Errors
/// See [`check_input_size`].
#[doc(hidden)]
pub fn check_input_size_with(size: u64, what: &str, env: &dyn EnvSource) -> Result<(), RegexGuardError> {
    check_size(size, what, env)
}

/// `check_file_size(path, what)`: like [`check_input_size`], before reading a file.
///
/// # Errors
/// `OSError` from `os.path.getsize`; `RegexLimitError` above the limit.
pub fn check_file_size(path: &str, what: &str) -> Result<(), RegexGuardError> {
    check_file_size_with(path, what, &OsEnv)
}

/// [`check_file_size`] against `env`.
///
/// # Errors
/// See [`check_file_size`].
pub fn check_file_size_with(path: &str, what: &str, env: &dyn EnvSource) -> Result<(), RegexGuardError> {
    let size = py_os_path::getsize(path).map_err(RegexGuardError::Other)?;
    let limit = max_analysis_chars_with(env)?;
    if limit.exceeded_by(size) {
        return Err(RegexGuardError::limit(format!(
            "{what} '{path}' is {size} bytes, above the {} MB analysis limit; set {ENV_MAX_ANALYSIS_MB} to analyse \
             larger files",
            limit.mb_floor()
        )));
    }
    Ok(())
}

/// `with timed_match(description): f()`: logs a warning when the evaluation took longer
/// than [`SLOW_MATCH_SECONDS`] (also when `f` fails, as the `finally` does).
pub fn timed_match<T>(description: &str, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let out = f();
    let elapsed = start.elapsed().as_secs_f64();
    if elapsed > SLOW_MATCH_SECONDS {
        // Python reference: cpact/utils/regex_guard.py:113
        get_logger(LOGGER).log(
            Level::Warning,
            &format!("Slow regex evaluation ({}s): {}", format_fixed(elapsed, 1), py_str::prefix(description, 200)),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpact_pyshim::py_env::MapEnv;

    fn env(v: &str) -> MapEnv {
        MapEnv::new([(ENV_MAX_ANALYSIS_MB.to_owned(), v.to_owned())])
    }

    #[test]
    fn analysis_limit_parsing() {
        let lim = |v: &str| max_analysis_chars_with(&env(v)).map(AnalysisLimit::as_python_str);
        assert_eq!(lim("").unwrap(), "268435456");
        assert_eq!(lim("  ").unwrap(), "268435456");
        assert_eq!(lim("abc").unwrap(), "268435456");
        assert_eq!(lim("1_0").unwrap(), "10485760");
        assert_eq!(lim("1__0").unwrap(), "268435456");
        assert_eq!(lim(" 0.5 ").unwrap(), "524288");
        assert_eq!(lim("-1").unwrap(), "-1048576");
        assert!(lim("inf").is_err());
        assert!(lim("nan").is_err());
        assert_eq!(max_analysis_chars_with(&env("-1")).unwrap().mb_floor(), "-1");
        assert_eq!(max_analysis_chars_with(&env("-1e-9")).unwrap().mb_floor(), "0");
    }

    #[test]
    fn nested_quantifier_pattern_compiles() {
        assert!(nested_quantifier_re().is_some());
    }
}
