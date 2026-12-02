// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Confinement of file paths that come from recipes (scenario_path,
//! log_analysis_path, expected_output_path, map_file).
//!
//! Python reference: `cpact/utils/path_guard.py`.
//!
//! A recipe path is accepted only if, after resolving `..` and symlinks, it lies inside
//! one of the allowed roots: the roots configured by the CLI (working directory,
//! `--workspace`, `--test_dir`, the run's log directory and every `--allowed_path`),
//! extra roots from `CPACT_ALLOWED_PATHS` (`os.pathsep`-separated), and the folder of the
//! recipe that references the path. When nothing has been configured (library use), the
//! working directory is the only default root.

use std::collections::HashSet;
use std::sync::Mutex;

use cpact_pyshim::py_fmt;
use cpact_pyshim::py_index::py_str_slice;
use cpact_pyshim::py_str;
use cpact_pyshim::value::PyValue;

use cpact_pyshim::py_env::{EnvSource, OsEnv};
use cpact_pyshim::py_exception::{PyException, ToPyException};
use cpact_pyshim::py_os_path;

/// Python reference: `cpact/utils/path_guard.py:33`.
pub const ENV_ALLOWED_PATHS: &str = "CPACT_ALLOWED_PATHS";

static CONFIGURED_ROOTS: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// Errors of this module.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathGuardError {
    /// `cpact.utils.path_guard.PathNotAllowedError(ValueError)`.
    #[error("{0}")]
    NotAllowed(String),
    /// An `OSError` from `os.getcwd()`/`os.path.realpath`.
    #[error("{0}")]
    Os(PyException),
}

impl ToPyException for PathGuardError {
    fn to_py_exception(&self) -> PyException {
        match self {
            Self::NotAllowed(m) => PyException::new("cpact.utils.path_guard", "PathNotAllowedError", m.clone()),
            Self::Os(e) => e.clone(),
        }
    }
}

fn lock_roots() -> std::sync::MutexGuard<'static, Option<Vec<String>>> {
    match CONFIGURED_ROOTS.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// `_normalize_root(path)`: `realpath(abspath(expanduser(str(path))))`.
fn normalize_root(path: &str, env: &dyn EnvSource) -> Result<String, PathGuardError> {
    let expanded = py_os_path::expanduser_with(path, env);
    let abs = py_os_path::abspath(&expanded).map_err(PathGuardError::Os)?;
    py_os_path::realpath(&abs).map_err(PathGuardError::Os)
}

/// `_env_roots()`.
fn env_roots(env: &dyn EnvSource) -> Result<Vec<String>, PathGuardError> {
    let raw = env.get(ENV_ALLOWED_PATHS).unwrap_or_default();
    raw.split(py_os_path::PATHSEP)
        .filter(|p| !py_str::strip(p).is_empty())
        .map(|p| normalize_root(p, env))
        .collect()
}

/// `_dedupe(paths)`: first occurrence wins, compared with `os.path.normcase`.
fn dedupe(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for path in paths {
        if seen.insert(py_os_path::normcase(&path)) {
            result.push(path);
        }
    }
    result
}

/// `configure_allowed_roots(roots)`: set the run-wide allowed roots (empty/`None`
/// entries are ignored); returns them.
///
/// # Errors
/// `OSError` from normalising a root (the roots are then left unchanged).
pub fn configure_allowed_roots(roots: &[Option<&str>]) -> Result<Vec<String>, PathGuardError> {
    configure_allowed_roots_with(roots, &OsEnv)
}

/// [`configure_allowed_roots`] against `env`.
///
/// # Errors
/// See [`configure_allowed_roots`].
pub fn configure_allowed_roots_with(
    roots: &[Option<&str>],
    env: &dyn EnvSource,
) -> Result<Vec<String>, PathGuardError> {
    let normalized: Vec<String> = roots
        .iter()
        .filter_map(|r| r.filter(|s| !s.is_empty()))
        .map(|r| normalize_root(r, env))
        .collect::<Result<_, _>>()?;
    let normalized = dedupe(normalized);
    *lock_roots() = Some(normalized.clone());
    Ok(normalized)
}

/// `reset_allowed_roots()`: forget configured roots (falls back to the working directory).
pub fn reset_allowed_roots() {
    *lock_roots() = None;
}

/// `allowed_roots(recipe_path)`: the effective allowed roots, including the recipe's own
/// folder (`recipe_path` is used when truthy).
///
/// # Errors
/// `OSError` from `os.getcwd()`/`realpath`.
pub fn allowed_roots(recipe_path: Option<&str>) -> Result<Vec<String>, PathGuardError> {
    allowed_roots_with(recipe_path, &OsEnv)
}

/// [`allowed_roots`] against `env`.
///
/// # Errors
/// See [`allowed_roots`].
pub fn allowed_roots_with(recipe_path: Option<&str>, env: &dyn EnvSource) -> Result<Vec<String>, PathGuardError> {
    let configured = lock_roots().clone();
    let base = match configured {
        Some(roots) => roots,
        None => vec![normalize_root(&py_os_path::getcwd().map_err(PathGuardError::Os)?, env)?],
    };
    let mut roots = base;
    roots.extend(env_roots(env)?);
    if let Some(recipe) = recipe_path.filter(|r| !r.is_empty()) {
        let abs = py_os_path::abspath(recipe).map_err(PathGuardError::Os)?;
        roots.push(normalize_root(&py_os_path::dirname(&abs), env)?);
    }
    Ok(dedupe(roots))
}

/// `is_within(path, root)`: `path` equals `root` or is inside it (case-insensitive on
/// Windows).
#[must_use]
pub fn is_within(path: &str, root: &str) -> bool {
    let (path_n, root_n) = (py_os_path::normcase(path), py_os_path::normcase(root));
    // except ValueError: different drives on Windows
    py_os_path::commonpath(&[&path_n, &root_n]).is_ok_and(|c| c == root_n)
}

/// `resolve_allowed_path(path, purpose=..., recipe_path=..., base_dir=...)`.
///
/// Relative paths are resolved against `base_dir` (default: the working directory).
/// Returns the resolved real path.
///
/// # Errors
/// `PathNotAllowedError` for empty/non-`str` paths and paths outside every allowed
/// root; `OSError` from `os.getcwd()`/`realpath`.
pub fn resolve_allowed_path(
    path: &PyValue,
    purpose: &str,
    recipe_path: Option<&str>,
    base_dir: Option<&str>,
) -> Result<String, PathGuardError> {
    resolve_allowed_path_with(path, purpose, recipe_path, base_dir, &OsEnv)
}

/// [`resolve_allowed_path`] against `env`.
///
/// # Errors
/// See [`resolve_allowed_path`].
pub fn resolve_allowed_path_with(
    path: &PyValue,
    purpose: &str,
    recipe_path: Option<&str>,
    base_dir: Option<&str>,
    env: &dyn EnvSource,
) -> Result<String, PathGuardError> {
    let path = match path {
        PyValue::Str(s) if !s.is_empty() => s.as_str(),
        // CATCH-ALL: `if not path or not isinstance(path, (str, os.PathLike))`.
        other => {
            return Err(PathGuardError::NotAllowed(format!(
                "{purpose}: empty or invalid path {}",
                py_fmt::repr(other)
            )));
        }
    };
    let candidate = if py_os_path::isabs(path) {
        path.to_owned()
    } else {
        let base = match base_dir.filter(|b| !b.is_empty()) {
            Some(b) => b.to_owned(),
            None => py_os_path::getcwd().map_err(PathGuardError::Os)?,
        };
        py_os_path::join(&base, &[path])
    };
    let real = py_os_path::realpath(&candidate).map_err(PathGuardError::Os)?;
    let roots = allowed_roots_with(recipe_path, env)?;
    if roots.iter().any(|root| is_within(&real, root)) {
        return Ok(real);
    }
    // Python reference: cpact/utils/path_guard.py:117
    Err(PathGuardError::NotAllowed(format!(
        "{purpose} '{path}' resolves to '{real}', which is outside the allowed locations ({}). Add its folder \
         with --allowed_path or the {ENV_ALLOWED_PATHS} environment variable.",
        roots.join("; ")
    )))
}

/// `safe_filename`'s defaults (`default="unnamed"`, `max_length=100`).
pub const SAFE_FILENAME_DEFAULT: &str = "unnamed";
/// See [`SAFE_FILENAME_DEFAULT`].
pub const SAFE_FILENAME_MAX_LENGTH: i64 = 100;

/// `safe_filename(text, default="unnamed", max_length=100)`: arbitrary text (e.g. a
/// test name) as a single safe file-name component.
#[must_use]
pub fn safe_filename(text: &PyValue, default: &str, max_length: i64) -> String {
    let s = match text {
        PyValue::None => String::new(),
        other => py_fmt::str(other),
    };
    // _UNSAFE_FILENAME_CHARS.sub("_", ...): every run of characters outside
    // [A-Za-z0-9._-] becomes one "_".
    let mut cleaned = String::with_capacity(s.len());
    let mut in_run = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            cleaned.push(c);
            in_run = false;
        } else if !in_run {
            cleaned.push('_');
            in_run = true;
        }
    }
    let cleaned = py_str::strip_chars(&cleaned, "._");
    let chosen = if cleaned.is_empty() { default } else { cleaned };
    py_str_slice(chosen, None, Some(max_length)).to_owned()
}
