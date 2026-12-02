// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Secret redaction for logs and OCP-TV output.
//!
//! Python reference: `cpact/utils/redaction.py`.
//!
//! Two layers are applied by [`redact`]:
//!
//! 1. Exact values registered at runtime (every password/token in the loaded
//!    connection config, via [`register_secrets_from_config`]).
//! 2. Generic patterns for credentials that commonly appear in commands and their
//!    output (`--password ...`, `"token": "..."`, `Authorization: Basic ...`,
//!    `user:pass@host` URLs, `curl -u user:pass`, `sshpass -p ...`, `ipmitool ... -P ...`).
//!
//! [`RedactingFilter`] is the `logging.Filter` the CPACT logger installs. Its record
//! rewriting is expressed over the [`RedactableRecord`] trait; the logging port
//! implements that trait for its `LogRecord` and calls [`RedactingFilter::filter`] from
//! the logger's filter chain (`TestLogger` attaches it, wave B).
//!
//! The registered-secret order for secrets of equal length follows Python's set
//! iteration order, which depends on string hashing (randomised per process); here
//! ties keep registration order.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use cpact_pyshim::py_re::{Flags, ReError, Regex};
use cpact_pyshim::py_str;
use cpact_pyshim::value::{PyDict, PyValue};

/// Python reference: `cpact/utils/redaction.py:35`.
pub const MASK: &str = "***";

/// Shorter values would mask too many unrelated substrings of normal output.
/// Python reference: `cpact/utils/redaction.py:38`.
const MIN_SECRET_LENGTH: usize = 4;

/// Python reference: `cpact/utils/redaction.py:40`.
const SECRET_KEY_RE: &str =
    r"(password|passwd|passphrase|secret|token|api[_-]?key|access[_-]?key|private[_-]?key)";

/// Python reference: `cpact/utils/redaction.py:49-50` (`_SECRET_WORD`, `_QUOTED_OR_BARE`).
macro_rules! secret_word {
    () => {
        r"(?:password|passwd|passphrase|secret|token|api[_-]?key|access[_-]?key|auth[_-]?key)"
    };
}
macro_rules! quoted_or_bare {
    () => {
        r#"(?:\"(?:[^\"\\]|\\.)*\"|'[^']*'|[^\s\"'&,;]+)"#
    };
}

/// How a pattern's second group is masked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `m.group(1) + _mask_value(m.group(2))`
    Kv,
    /// `m.group(1) + MASK`
    Plain,
}

/// Python reference: `cpact/utils/redaction.py:52-75` (`_PATTERNS`, in order).
const PATTERNS: [(&str, Kind); 7] = [
    // key=value / key: value / "key": "value" for secret-looking keys.
    // [ \t]* (not \s*) so a "Password:" prompt never swallows the next line.
    (
        concat!(
            r#"(?i)([\"']?[\w.-]*"#,
            secret_word!(),
            r#"[\w.-]*[\"']?[ \t]*[:=][ \t]*)("#,
            quoted_or_bare!(),
            ")"
        ),
        Kind::Kv,
    ),
    // --password value / --token=value style CLI flags.
    (concat!(r"(?i)(--?[\w-]*", secret_word!(), r"[\w-]*[ \t]+)(", quoted_or_bare!(), ")"), Kind::Plain),
    // Authorization: Basic xxx / Bearer xxx
    (r"(?i)(\b(?:basic|bearer)[ \t]+)([A-Za-z0-9._~+/=-]{8,})", Kind::Plain),
    // scheme://user:password@host
    (r"(?i)(\b[a-z][a-z0-9+.-]*://[^/\s:@]+:)([^@\s/]+)(?=@)", Kind::Plain),
    // curl -u user:password / --user user:password
    (r"((?:^|\s)(?:-u|--user)[ \t]+[^:\s]+:)(\S+)", Kind::Plain),
    // sshpass -p password
    (r"(\bsshpass[ \t]+-p[ \t]*)(\S+)", Kind::Plain),
    // ipmitool ... -P password
    (r"(\bipmitool\b[^\n]*?[ \t]-P[ \t]*)(\S+)", Kind::Plain),
];

fn secret_key_re() -> Option<&'static Regex> {
    static RE: OnceLock<Result<Regex, ReError>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(SECRET_KEY_RE, Flags::IGNORECASE)).as_ref().ok()
}

fn patterns() -> &'static [(Result<Regex, ReError>, Kind)] {
    static RES: OnceLock<Vec<(Result<Regex, ReError>, Kind)>> = OnceLock::new();
    RES.get_or_init(|| PATTERNS.iter().map(|&(p, k)| (Regex::new(p, Flags::NONE), k)).collect())
}

/// `_SECRET_KEY_RE.search(key)`.
fn is_secret_key(key: &str) -> bool {
    secret_key_re().is_some_and(|re| matches!(re.search(key), Ok(Some(_))))
}

struct Registry {
    registered: HashSet<String>,
    /// Rebound (not mutated) so concurrent `redact()` calls iterate a stable list.
    sorted: Arc<Vec<String>>,
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Registry { registered: HashSet::new(), sorted: Arc::new(Vec::new()) }))
}

fn registered_sorted() -> Arc<Vec<String>> {
    match registry().lock() {
        Ok(r) => Arc::clone(&r.sorted),
        Err(poisoned) => Arc::clone(&poisoned.into_inner().sorted),
    }
}

/// `_mask_value(value)`.
#[must_use]
pub fn mask_value(value: &str) -> String {
    let mut chars = value.chars();
    let (first, last) = (chars.next(), chars.next_back());
    if let (Some(f), Some(l)) = (first, last)
        && f == l
        && (f == '"' || f == '\'')
    {
        return format!("{f}{MASK}{f}");
    }
    MASK.to_owned()
}

/// `register_secret(value)`: mask every future occurrence of `value` in logs.
/// Non-`str` values are ignored (`PyValue` form: [`register_secret_value`]).
pub fn register_secret(value: &str) {
    let value = py_str::strip(value);
    if py_str::len(value) < MIN_SECRET_LENGTH {
        return;
    }
    let mut reg = match registry().lock() {
        Ok(r) => r,
        Err(poisoned) => poisoned.into_inner(),
    };
    if reg.registered.contains(value) {
        return;
    }
    reg.registered.insert(value.to_owned());
    // sorted(_registered, key=len, reverse=True): stable, longest first.
    let mut sorted: Vec<String> = reg.sorted.iter().cloned().collect();
    sorted.push(value.to_owned());
    sorted.sort_by_key(|s| std::cmp::Reverse(py_str::len(s)));
    reg.sorted = Arc::new(sorted);
}

/// `register_secret(value)` for any Python value (`isinstance(value, str)` check).
pub fn register_secret_value(value: &PyValue) {
    if let PyValue::Str(s) = value {
        register_secret(s);
    }
}

/// `register_secrets_from_config(config)`: register the values of all secret-looking
/// keys in a nested config.
pub fn register_secrets_from_config(config: &PyValue) {
    match config {
        PyValue::Dict(d) => {
            for (key, value) in d {
                if let (PyValue::Str(k), PyValue::Str(v)) = (&key.0, value)
                    && is_secret_key(k)
                {
                    register_secret(v);
                } else {
                    register_secrets_from_config(value);
                }
            }
        }
        PyValue::List(items) | PyValue::Tuple(items) => {
            for item in items {
                register_secrets_from_config(item);
            }
        }
        // CATCH-ALL: scalars hold no secret-keyed values.
        _ => {}
    }
}

/// `redact(text)` for a `str`: registered secrets and credential patterns masked.
///
/// A pattern that exhausts the regex engine's backtracking budget (CPython has none)
/// leaves the text unchanged for that pattern.
#[must_use]
pub fn redact(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut text = text.to_owned();
    for secret in registered_sorted().iter() {
        if text.contains(secret.as_str()) {
            text = text.replace(secret.as_str(), MASK);
        }
    }
    for (pattern, kind) in patterns() {
        let Ok(re) = pattern else { continue };
        let replaced = match kind {
            Kind::Kv => re.sub_with(&text, 0, |m| {
                format!("{}{}", m.group(1).unwrap_or(""), mask_value(m.group(2).unwrap_or("")))
            }),
            Kind::Plain => re.sub_with(&text, 0, |m| format!("{}{MASK}", m.group(1).unwrap_or(""))),
        };
        if let Ok(r) = replaced {
            text = r;
        }
    }
    text
}

/// `redact(text)` for any Python value: non-`str` and empty values are returned as is.
#[must_use]
pub fn redact_value(text: &PyValue) -> PyValue {
    match text {
        PyValue::Str(s) if !s.is_empty() => PyValue::Str(redact(s)),
        // CATCH-ALL: `if not isinstance(text, str) or not text: return text`.
        _ => text.clone(),
    }
}

/// `redact_data(data)`: recursively redact strings in a JSON-like structure, masking
/// secret keys.
#[must_use]
pub fn redact_data(data: &PyValue) -> PyValue {
    match data {
        PyValue::Dict(d) => {
            let mut result = PyDict::with_capacity(d.len());
            for (key, value) in d {
                let masked = matches!((&key.0, value), (PyValue::Str(k), PyValue::Str(v)) if is_secret_key(k) && !v.is_empty());
                let new = if masked { PyValue::Str(MASK.to_owned()) } else { redact_data(value) };
                result.insert(key.clone(), new);
            }
            PyValue::Dict(result)
        }
        PyValue::List(items) => PyValue::List(items.iter().map(redact_data).collect()),
        PyValue::Str(_) => redact_value(data),
        // CATCH-ALL: other values (tuples included, as in Python) are returned unchanged.
        _ => data.clone(),
    }
}

/// What [`RedactingFilter`] needs from a `logging.LogRecord`.
pub trait RedactableRecord {
    /// `record.getMessage()`; `None` when it raises (bad `%` arguments).
    fn get_message(&self) -> Option<String>;
    /// `record.msg = msg; record.args = None`.
    fn set_msg_clear_args(&mut self, msg: String);
    /// `bool(record.exc_info)`.
    fn has_exc_info(&self) -> bool;
    /// `record.exc_text` (`None` or empty = not formatted yet).
    fn exc_text(&self) -> Option<&str>;
    /// `"".join(traceback.format_exception(*record.exc_info))`.
    fn format_exc_info(&self) -> String;
    /// `record.exc_text = text`.
    fn set_exc_text(&mut self, text: String);
}

/// `RedactingFilter(logging.Filter)`: redacts the formatted message and any traceback.
#[derive(Debug, Clone, Copy, Default)]
pub struct RedactingFilter;

impl RedactingFilter {
    /// `RedactingFilter.filter(record)`; always keeps the record (`True`).
    pub fn filter(&self, record: &mut dyn RedactableRecord) -> bool {
        let Some(message) = record.get_message() else {
            return true;
        };
        let redacted = redact(&message);
        if redacted != message {
            record.set_msg_clear_args(redacted);
        }
        if record.has_exc_info() && record.exc_text().is_none_or(str::is_empty) {
            let text = record.format_exc_info();
            record.set_exc_text(redact(text.trim_end_matches('\n')));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_compile() {
        assert!(secret_key_re().is_some());
        for (p, _) in patterns() {
            assert!(p.is_ok(), "{p:?}");
        }
    }

    #[test]
    fn mask_value_quotes() {
        assert_eq!(mask_value("\"abc\""), "\"***\"");
        assert_eq!(mask_value("'x'"), "'***'");
        assert_eq!(mask_value("\""), "***");
        assert_eq!(mask_value("abc"), "***");
    }

    #[test]
    fn generic_patterns() {
        assert_eq!(redact("--password hunter2 rest"), "--password *** rest");
        assert_eq!(redact("\"token\": \"abc\""), "\"token\": \"***\"");
        assert_eq!(redact("https://user:pw@host/x"), "https://user:***@host/x");
    }
}
