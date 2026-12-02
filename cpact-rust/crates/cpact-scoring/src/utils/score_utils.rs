// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of `cpact/scoring/utils/score_utils.py`: ANSI color helpers for the scoring
//! console reports.

use cpact_pyshim::py_fmt::format_fixed;

/// `class ReportColor`: ANSI color formatting helpers for CPACT console reports.
// Python reference: cpact/scoring/utils/score_utils.py:23
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportColor;

impl ReportColor {
    // Python reference: cpact/scoring/utils/score_utils.py:26
    pub const RESET: &'static str = "\x1b[0m";

    pub const RED: &'static str = "\x1b[91m";
    pub const GREEN: &'static str = "\x1b[92m";
    pub const YELLOW: &'static str = "\x1b[93m";
    pub const BLUE: &'static str = "\x1b[94m";
    pub const CYAN: &'static str = "\x1b[96m";

    /// `_STATUS_COLORS`, in dict order.
    // Python reference: cpact/scoring/utils/score_utils.py:34
    pub const STATUS_COLORS: [(&'static str, &'static str); 3] =
        [("PASS", Self::GREEN), ("FAIL", Self::RED), ("PARTIAL", Self::YELLOW)];

    /// `ReportColor.status(status)`: the upper-cased status, colored when it is
    /// `PASS`/`FAIL`/`PARTIAL`.
    #[must_use]
    pub fn status(status: &str) -> String {
        // Python reference: cpact/scoring/utils/score_utils.py:41
        // `str.upper()`:         Unicode 14 full case mapping (`ß` → `SS`).
                let normalized = cpact_pyshim::py_str::upper(status);
        match Self::STATUS_COLORS.iter().find(|(name, _)| *name == normalized) {
            None => normalized,
            Some((_, color)) => format!("{color}{normalized}{}", Self::RESET),
        }
    }

    /// `ReportColor.score(score)`: `f"{color}{score:.2f}{RESET}"`, green from 90,
    /// yellow from 70, red below (NaN is red).
    #[must_use]
    pub fn score(score: f64) -> String {
        // Python reference: cpact/scoring/utils/score_utils.py:60
        let color = if score >= 90.0 {
            Self::GREEN
        } else if score >= 70.0 {
            Self::YELLOW
        } else {
            Self::RED
        };
        format!("{color}{}{}", format_fixed(score, 2), Self::RESET)
    }

    /// `ReportColor.heading(text)`: cyan.
    #[must_use]
    pub fn heading(text: &str) -> String {
        // Python reference: cpact/scoring/utils/score_utils.py:84
        format!("{}{text}{}", Self::CYAN, Self::RESET)
    }

    /// `ReportColor.title(text)`: blue.
    #[must_use]
    pub fn title(text: &str) -> String {
        // Python reference: cpact/scoring/utils/score_utils.py:89
        format!("{}{text}{}", Self::BLUE, Self::RESET)
    }
}
