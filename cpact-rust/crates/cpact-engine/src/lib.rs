// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python sources: `cpact/core/*`, `cpact/executor/*`, `cpact/analysis/*`, `cpact/expression/*`. One crate because these packages import each other (scenario_runner -> scenario_invoker -> executor_factory -> step_executor -> scenario_runner).
//!
//! | Python module | Rust module |
//! |---|---|
//! | `core/context.py` | [`core::context`] |
//! | `core/orchestrator.py` | [`core::orchestrator`] |
//! | `core/scenario_runner.py` | [`core::scenario_runner`] |
//! | `core/step_executor.py` | [`core::step_executor`] |
//! | `concurrent.futures.ThreadPoolExecutor` (stdlib) | [`core::thread_pool`] |
//! | `executor/base_executor.py` | [`executor::base_executor`] |
//! | `executor/command_executor.py` | [`executor::command_executor`] |
//! | `executor/executor_factory.py` | [`executor::executor_factory`] |
//! | `executor/log_analyzer.py` | [`executor::log_analyzer`] |
//! | `executor/scenario_invoker.py` | [`executor::scenario_invoker`] |
//! | `analysis/analysis_factory.py` | [`analysis::analysis_factory`] |
//! | `analysis/base_analysis.py` | [`analysis::base_analysis`] |
//! | `analysis/diagnostic_analysis.py` | [`analysis::diagnostic_analysis`] |
//! | `analysis/output_analysis.py` | [`analysis::output_analysis`] |
//! | `expression/evaluator.py` | [`expression`] |
//!
//! Shared Python helpers (object reprs, dict access with Python's exceptions, the
//! engine's `time` module) are in [`pyobj`]; scoring adapters in [`adapters`].
//!
//! # Driving the engine (`cpact/main.py`'s `run_test`)
//!
//! ```text
//! let scenario_doc = cpact_utils::scenario_parser::load_yaml_file(file_path)?;
//! let mut scenario_data = pyobj::getitem(&scenario_doc, "test_scenario")?;
//! resolve_paths_in_yaml(&mut scenario_data, None, false)?;   // same-object `paths`
//! let score_manager = ScoreManager::new(Some(score_weights_path))?;
//! let mut orchestrator = Orchestrator::new(ExecutionContext::new(logger, score_manager.clone()))?;
//! score_manager.start_run(test_id, test_name, PyValue::None)?;
//! // schema check: validate_recipe(...) with SchemaService::new(Some(logger),
//! //   cpact_schema::RUN_CALLER_FRAMES + nesting) and
//! //   score_manager.record_schema_validation(id, &adapters::SchemaOutcome(&result.results[0]))
//! orchestrator.run(&scenario_data, Some(file_path))?;         // exceptions reach main
//! score_manager.end_run(&test_id)?;
//! ```
//!
//! `Context` and the `ThreadPoolExecutor` are created inside (`Context::get_instance()`,
//! one pool per `Orchestrator`); `ConnectionFactory::initialize(config)` must run first.
//! `tests/support/cli.rs` is a working test-only replica of `main()`'s run path.
//!
//! Program stack: running scenarios needs the `cpact_pyshim::MIN_STACK_BYTES` thread the
//! CLI provides (the expression evaluator parses on its own larger thread).

pub mod adapters;
pub mod analysis;
pub mod core;
pub mod executor;
pub mod expression;
pub mod pyobj;

pub use crate::core::context::{Context, ExecutionContext};
pub use crate::core::orchestrator::Orchestrator;
