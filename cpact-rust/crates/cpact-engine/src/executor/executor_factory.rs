// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/executor/executor_factory.py` (`ExecutorFactory`).

use std::sync::Arc;

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::value::PyValue;

use super::base_executor::Executor;
use super::command_executor::CommandExecutor;
use super::log_analyzer::LogAnalyzer;
use super::scenario_invoker::ScenarioInvoker;
use crate::core::context::Context;
use crate::core::thread_pool::ThreadPoolExecutor;
use crate::pyobj::{ScenarioStep, fstr, key_of};

/// The classes of `ExecutorFactory.EXECUTOR_MAP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutorClass {
    /// `"command_execution"`.
    CommandExecutor,
    /// `"log_analysis"`.
    LogAnalyzer,
    /// `"invoke_scenario"`.
    ScenarioInvoker,
}

impl ExecutorClass {
    /// `executor_cls(scenario_step, context, thread_executor, validate_continue=...)`;
    /// `step_run_frame` is the calling `StepExecutor.run`'s Python frame depth (an invoked
    /// recipe's steps run [`crate::expression::INVOKE_SCENARIO_FRAMES`] deeper).
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn instantiate(
        self,
        scenario_step: &ScenarioStep,
        context: &Arc<Context>,
        thread_executor: Option<&Arc<ThreadPoolExecutor>>,
        validate_continue: bool,
        step_run_frame: i64,
    ) -> Result<Box<dyn Executor>, PyException> {
        Ok(match self {
            Self::CommandExecutor => Box::new(CommandExecutor::new(scenario_step, context, thread_executor, validate_continue)?),
            Self::LogAnalyzer => Box::new(LogAnalyzer::new(scenario_step, context, thread_executor, validate_continue)?),
            Self::ScenarioInvoker => Box::new(ScenarioInvoker::new(scenario_step, context, thread_executor, validate_continue).at_frame(step_run_frame)),
        })
    }
}

/// `class ExecutorFactory`. Python reference: cpact/executor/executor_factory.py:39
#[derive(Debug, Clone, Copy, Default)]
pub struct ExecutorFactory;

impl ExecutorFactory {
    /// `ExecutorFactory.EXECUTOR_MAP` (insertion order).
    pub const EXECUTOR_MAP: [(&'static str, ExecutorClass); 3] = [
        ("command_execution", ExecutorClass::CommandExecutor),
        ("log_analysis", ExecutorClass::LogAnalyzer),
        ("invoke_scenario", ExecutorClass::ScenarioInvoker),
    ];

    /// `ExecutorFactory.get_executor(step_type)`.
    /// Python reference: cpact/executor/executor_factory.py:46
    ///
    /// # Errors
    /// `TypeError` for an unhashable step type (`dict.get` hashes it);
    /// `ValueError: No executor found for step type: <step_type>`.
    pub fn get_executor(step_type: &PyValue) -> Result<ExecutorClass, PyException> {
        key_of(step_type)?;
        let found = match step_type {
            PyValue::Str(t) => Self::EXECUTOR_MAP.iter().find(|(name, _)| name == t).map(|(_, cls)| *cls),
            // CATCH-ALL: only str keys can equal the map's keys.
            _ => None,
        };
        // Python reference: cpact/executor/executor_factory.py:59
        found.ok_or_else(|| {
            PyException::builtin("ValueError", format!("No executor found for step type: {}", fstr(step_type)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup() {
        let s = |x: &str| PyValue::Str(x.to_owned());
        assert_eq!(ExecutorFactory::get_executor(&s("log_analysis")).unwrap(), ExecutorClass::LogAnalyzer);
        assert_eq!(
            ExecutorFactory::get_executor(&s("x")).unwrap_err().final_line(),
            "ValueError: No executor found for step type: x"
        );
        assert_eq!(
            ExecutorFactory::get_executor(&PyValue::None).unwrap_err().final_line(),
            "ValueError: No executor found for step type: None"
        );
        assert_eq!(
            ExecutorFactory::get_executor(&PyValue::List(vec![])).unwrap_err().final_line(),
            "TypeError: unhashable type: 'list'"
        );
    }
}
