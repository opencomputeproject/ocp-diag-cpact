// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The `cpact` command line: `main.py` and `cpact/{main,connection_checks,
//! recipe_validation,test_discovery,versions}.py`.
//!
//! | Python module | Rust module |
//! |---|---|
//! | `main.py` (launcher) | [`launcher`] |
//! | `cpact/main.py` | [`cli`] (`run_test`, `get_final_results`, `main`) and [`parser`] (the `ArgumentParser` definition) |
//! | `cpact/test_discovery.py` | [`test_discovery`] |
//! | `cpact/recipe_validation.py` | [`recipe_validation`] |
//! | `cpact/connection_checks.py` | [`connection_checks`] |
//! | `cpact/versions.py` | [`versions`] |
//! | stdlib `argparse` (the subset CPACT reaches), `shutil.get_terminal_size` | [`argparse`] |

pub mod argparse;
pub mod cli;
pub mod connection_checks;
pub mod launcher;
pub mod parser;
pub mod recipe_validation;
pub mod test_discovery;
pub mod versions;
