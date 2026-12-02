// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `os.environ` lookups behind a small trait, so the translated functions can be run
//! against a fixed environment in tests (Rust 2024 makes `set_var` `unsafe`, which the
//! workspace forbids). Production code uses [`OsEnv`]; tests use [`MapEnv`].

/// Read access to the process environment (`os.environ`).
pub trait EnvSource {
    /// `os.environ.get(key)`.
    fn get(&self, key: &str) -> Option<String>;

    /// `key in os.environ`.
    fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
}

/// The real process environment. Python's `os.environ` is a snapshot taken at start-up
/// (CPACT never modifies it); this reads the live environment, which is the same.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsEnv;

impl EnvSource for OsEnv {
    fn get(&self, key: &str) -> Option<String> {
        // `std::env::var_os` may panic on these; no such key exists in `os.environ`
        // (Windows' hidden `=C:` entries are the one exception, accepted).
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return None;
        }
        std::env::var_os(key).map(|v| v.to_string_lossy().into_owned())
    }
}

/// A fixed environment (tests). On Windows keys match case-insensitively, as
/// `os.environ` (which upper-cases keys) does.
#[derive(Debug, Clone, Default)]
pub struct MapEnv {
    vars: Vec<(String, String)>,
}

impl MapEnv {
    #[must_use]
    pub fn new(vars: impl IntoIterator<Item = (String, String)>) -> Self {
        Self { vars: vars.into_iter().collect() }
    }
}

fn env_key(key: &str) -> String {
    if cfg!(windows) { crate::py_str::upper(key) } else { key.to_owned() }
}

impl EnvSource for MapEnv {
    fn get(&self, key: &str) -> Option<String> {
        let want = env_key(key);
        self.vars.iter().rev().find(|(k, _)| env_key(k) == want).map(|(_, v)| v.clone())
    }
}
