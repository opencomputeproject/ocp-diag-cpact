// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python sources: `cpact/result_builder/result_builder.py`.
//!
//! [`result_builder::ResultCollector`] aggregates step results, diagnostics and
//! per-scenario output and writes the run's result files (`test_results.json`,
//! `scenario_results.json`, `standardized_results.json`, `diagnostics_result_codes.json`,
//! schema report JSON/CSV) byte-identical to Python.

pub mod result_builder;

pub use result_builder::{ResultCollector, SharedResultCollector, is_failed_status};
