// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/utils/schema_utils.py`.
//!
//! The schema root is `<root>/spec/schema`, where Python's `<root>` is the directory
//! holding the `cpact` package (`os.path.dirname` of `schema_utils.py` four times). In
//! the port `<root>` is the D13 package root, which the `cpact` launcher always sets
//! with [`set_package_root`] (`cpact_cli::cli::resolve_package_root`: the executable's
//! folder when `spec/` sits next to it, otherwise the working directory). Without a
//! [`set_package_root`] call (library use), the executable's folder is used.

use std::cmp::Ordering;
use std::path::Path;
use std::sync::{PoisonError, RwLock};

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::value::PyValue;
use cpact_pyshim::{py_fmt, py_os, py_os_path, py_str};


/// The package root override; `None` = the executable's directory.
static PACKAGE_ROOT: RwLock<Option<String>> = RwLock::new(None);

/// Sets the directory that plays the role of Python's package root (the folder holding
/// `cpact/` and `spec/`); also the root of the CPACT module file names that warnings
/// show (`cpact_pyshim::py_warnings::module_file`).
pub fn set_package_root(path: &str) {
    *PACKAGE_ROOT.write().unwrap_or_else(PoisonError::into_inner) = Some(path.to_owned());
    cpact_pyshim::py_warnings::set_module_root(path);
}

/// `os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(__file__))))`.
#[must_use]
pub fn package_root() -> String {
    if let Some(root) = PACKAGE_ROOT.read().unwrap_or_else(PoisonError::into_inner).as_ref() {
        return root.clone();
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// One element of `version_key(name)`: `(0, int(part), "")` for a digit part, else
/// `(1, 0, part)`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum VersionPart {
    /// An all-digit part, as its decimal digits without leading zeros (`int(part)`).
    Number(String),
    /// Any other part.
    Text(String),
}

impl VersionPart {
    fn parse(part: &str) -> Self {
        // `part.isdigit()`: ASCII digits only here; CPython also accepts other Unicode
        // digits (and then `int()` converts or rejects them). Version folder names are
        // ASCII in practice.
        if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) {
            let trimmed = part.trim_start_matches('0');
            Self::Number(trimmed.to_owned())
        } else {
            Self::Text(part.to_owned())
        }
    }
}

impl Ord for VersionPart {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            // Equal-length digit strings without leading zeros compare as numbers.
            (Self::Number(a), Self::Number(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
            // `str` comparison: code point order (Rust compares UTF-8 bytes the same way).
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for VersionPart {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// `version_key(name)` (nested in `available_versions`): the tuple of parts.
fn version_key(name: &str) -> Vec<VersionPart> {
    name.split('.').map(VersionPart::parse).collect()
}

/// `SchemaUtils` (static methods only).
#[derive(Debug, Clone, Copy, Default)]
pub struct SchemaUtils;

impl SchemaUtils {
    /// `SchemaUtils.get_schema_dir(schema_version=None)`: the folder of the requested
    /// version, or of the newest one when `schema_version` is `None`/`""`.
    ///
    /// # Errors
    /// `FileNotFoundError` when no version folder exists (or the `OSError` of listing the
    /// schema root); `ValueError` for an unknown version.
    pub fn get_schema_dir(schema_version: &PyValue) -> Result<String, PyException> {
        // Python reference: cpact/schema_checker/utils/schema_utils.py:98
        let root = py_os_path::join(&package_root(), &["spec", "schema"]);

        let versions = Self::available_versions(&root)?;
        let Some(latest) = versions.last() else {
            return Err(PyException::builtin("FileNotFoundError", format!("No schema versions found under {root}")));
        };

        // `schema_version not in (None, "")`
        let unset = matches!(schema_version, PyValue::None) || matches!(schema_version, PyValue::Str(s) if s.is_empty());
        let version = if unset {
            latest.clone()
        } else {
            let version = py_str::strip(&py_fmt::str(schema_version)).to_owned();
            if !versions.contains(&version) {
                // Python reference: cpact/schema_checker/utils/schema_utils.py:113
                return Err(PyException::builtin(
                    "ValueError",
                    format!("Unsupported schema_version '{version}'. Available versions: {}", versions.join(", ")),
                ));
            }
            version
        };

        Ok(py_os_path::join(&root, &[version.as_str()]))
    }

    /// `SchemaUtils.available_versions(root)`: the version folders under `root`, oldest
    /// first (numeric parts compare as numbers).
    ///
    /// # Errors
    /// The `OSError` of `os.listdir(root)`.
    pub fn available_versions(root: &str) -> Result<Vec<String>, PyException> {
        let mut names: Vec<String> =
            py_os::listdir(root)?.into_iter().filter(|name| py_os_path::isdir(&py_os_path::join(root, &[name.as_str()]))).collect();
        // `sorted(..., key=version_key)`: stable, total order.
        names.sort_by_cached_key(|name| version_key(name));
        Ok(names)
    }

    /// `SchemaUtils.get_schema_file(schema_dir, schema_type)`:
    /// `<type>_recipe_schema.json` if it exists, else `<type>_schema.json` if that exists,
    /// else the recipe-schema path.
    #[must_use]
    pub fn get_schema_file(schema_dir: &str, schema_type: &str) -> String {
        // Python reference: cpact/schema_checker/utils/schema_utils.py:168
        let recipe_schema = py_os_path::join(schema_dir, &[format!("{schema_type}_recipe_schema.json").as_str()]);
        if py_os_path::exists(&recipe_schema) {
            return recipe_schema;
        }
        // Some schema types (e.g. config) are published as <type>_schema.json
        let plain_schema = py_os_path::join(schema_dir, &[format!("{schema_type}_schema.json").as_str()]);
        if py_os_path::exists(&plain_schema) { plain_schema } else { recipe_schema }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_order() {
        let mut v = vec!["0.10", "0.9", "1", "1.a", "beta", "01", "0.8.1", "2.-1", "10.0"];
        v.sort_by_cached_key(|n| version_key(n));
        assert_eq!(v, ["0.8.1", "0.9", "0.10", "1", "01", "1.a", "2.-1", "10.0", "beta"]);
    }
}
