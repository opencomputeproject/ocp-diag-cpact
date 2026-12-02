// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/versions.py` (framework version details).
//!
//! The version is four module-level string constants; nothing is read from git or from
//! package metadata, so the values are carried over verbatim.

/// `__version__`. Python reference: cpact/versions.py:12
pub const VERSION: &str = "0.8";
/// `__build__`. Python reference: cpact/versions.py:13
pub const BUILD: &str = "2025.10.15";
/// `__author__`. Python reference: cpact/versions.py:14
pub const AUTHOR: &str = "Open Compute Project";
/// `__tool_name__`. Python reference: cpact/versions.py:15
pub const TOOL_NAME: &str = "Cloud Processor Accessibility Compliance Tool";

/// `get_version_info()`: `f"{__tool_name__} v{__version__} (Build: {__build__})"`.
/// Python reference: cpact/versions.py:18
#[must_use]
pub fn get_version_info() -> String {
    format!("{TOOL_NAME} v{VERSION} (Build: {BUILD})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_info() {
        assert_eq!(get_version_info(), "Cloud Processor Accessibility Compliance Tool v0.8 (Build: 2025.10.15)");
    }
}
