// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `warnings.warn` with the default filters, as CPACT meets it (warnings issued inside
//! libraries): the default action shows a warning once per (message, category, module,
//! line) — the `__warningregistry__` of the module the warning is attributed to — and
//! `warnings.showwarning` writes `{filename}:{lineno}: {category}: {message}\n  {line}\n`
//! to `sys.stderr`, swallowing an `OSError` from the write.
//!
//! Moved here from `cpact_schema::pycompat` (consolidation pass 2). Decision D12: the
//! file name of a library module is printed relative to `site-packages` (Python prints
//! the absolute path of the installed module).
//!
//! Python reference: CPython v3.11.9 `Lib/warnings.py` (`warn_explicit`,
//! `_showwarnmsg_impl`, `_formatwarnmsg_impl`).

use std::collections::HashSet;
use std::sync::Mutex;

use crate::py_sys;

/// Where a warning is attributed (`warn_explicit`'s `filename`, `lineno` and the source
/// line `linecache` returns for them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarningLocation<'a> {
    /// `filename` as printed (D12: relative to `site-packages` for library modules).
    pub filename: &'a str,
    /// `lineno`.
    pub lineno: u32,
    /// `linecache.getline(filename, lineno)` (stripped when printed).
    pub line: &'a str,
}

/// The `__warningregistry__` entries already shown: (message, category, filename, lineno).
type Registry = HashSet<(String, String, String, u32)>;

/// The registries of every module a warning was attributed to (one process-wide set
/// keyed by file name).
static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);

/// `warnings._formatwarnmsg_impl` (no `source`, `line` already known).
#[must_use]
pub fn format_warning(category: &str, message: &str, at: &WarningLocation<'_>) -> String {
    let mut s = format!("{}:{}: {category}: {message}\n", at.filename, at.lineno);
    if !at.line.is_empty() {
        s.push_str(&format!("  {}\n", crate::py_str::strip(at.line)));
    }
    s
}

/// `warnings.warn_explicit(message, category, filename, lineno)` under the default
/// filters (action `"default"`): printed through `showwarning` unless the same warning
/// was already shown for that location. Returns whether it was printed.
pub fn warn_default(category: &str, message: &str, at: &WarningLocation<'_>) -> bool {
    let key = (message.to_owned(), category.to_owned(), at.filename.to_owned(), at.lineno);
    {
        let mut guard = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let registry = guard.get_or_insert_with(HashSet::new);
        if !registry.insert(key) {
            return false;
        }
    }
    // `warnings._showwarnmsg_impl`: `except OSError: pass` (the stream is gone).
    let _ = py_sys::stderr().write(&format_warning(category, message, at));
    true
}

/// The folder holding the `cpact` package (Python: `sys.path[0]`, the folder of
/// `main.py`; D13 package root), set by the launcher through
/// `cpact_schema::utils::schema_utils::set_package_root`.
static MODULE_ROOT: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Sets the folder [`module_file`] joins CPACT module paths to.
pub fn set_module_root(root: &str) {
    *MODULE_ROOT.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(root.to_owned());
}

/// `__file__` of a CPACT module, the file name a warning attributed to it shows:
/// `os.path.join(<root>, *parts)` (e.g. `["cpact", "utils", "regex_guard.py"]`); the
/// joined relative path when no root was set. The absolute prefix is the accepted
/// difference of D12 whenever the Rust root differs from Python's.
#[must_use]
pub fn module_file(parts: &[&str]) -> String {
    let root = MODULE_ROOT.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    match (root, parts.split_first()) {
        (Some(root), _) => crate::py_os_path::join(&root, parts),
        (None, Some((first, rest))) => crate::py_os_path::join(first, rest),
        (None, None) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_matches_python() {
        let at = WarningLocation { filename: "m.py", lineno: 3, line: "  x = 1\n" };
        assert_eq!(format_warning("UserWarning", "boom", &at), "m.py:3: UserWarning: boom\n  x = 1\n");
        let at = WarningLocation { filename: "m.py", lineno: 3, line: "" };
        assert_eq!(format_warning("UserWarning", "boom", &at), "m.py:3: UserWarning: boom\n");
    }
}
