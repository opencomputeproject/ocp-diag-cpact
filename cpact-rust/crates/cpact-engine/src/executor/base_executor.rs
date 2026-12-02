// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/executor/base_executor.py` (`BaseExecutor`).
//!
//! The abstract base class becomes the [`Executor`] trait plus the shared
//! [`BaseExecutor`] state. `ScenarioInvoker` does not derive from `BaseExecutor` in
//! Python (no "Initializing ..." log line); it implements [`Executor`] directly.

use std::sync::Arc;

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::value::PyValue;
use cpact_utils::logger_utils::TestLogger;

use crate::core::context::Context;
use crate::core::thread_pool::ThreadPoolExecutor;
use crate::pyobj::ScenarioStep;

/// `(output, status, message)` of `execute()`.
#[derive(Debug, Clone, PartialEq)]
pub struct StepOutcome {
    /// `output` (a `str` for command and log steps; a dict or tuple for continued
    /// steps; `None` from nested scenarios).
    pub output: PyValue,
    /// `status`.
    pub status: bool,
    /// `message`.
    pub message: String,
}

impl StepOutcome {
    /// `(output, status, message)`.
    #[must_use]
    pub fn new(output: PyValue, status: bool, message: impl Into<String>) -> Self {
        Self { output, status, message: message.into() }
    }

    /// `("", status, message)`.
    #[must_use]
    pub fn empty(status: bool, message: impl Into<String>) -> Self {
        Self::new(PyValue::Str(String::new()), status, message)
    }
}

/// `BaseExecutor.execute()` (abstract).
pub trait Executor {
    /// `execute()`.
    ///
    /// # Errors
    /// The exceptions Python lets escape.
    fn execute(&self) -> Result<StepOutcome, PyException>;
}

/// `class BaseExecutor(ABC)`: the attributes every executor has.
/// Python reference: cpact/executor/base_executor.py:40
#[derive(Debug, Clone)]
pub struct BaseExecutor {
    /// `self.logger`.
    pub logger: Logger,
    /// `self.scenario_step`.
    pub scenario_step: ScenarioStep,
    /// `self.step` (`scenario_step.step_details`).
    pub step: PyValue,
    /// `self.context`.
    pub context: Arc<Context>,
    /// `self.thread_executor`.
    pub thread_executor: Option<Arc<ThreadPoolExecutor>>,
    /// `self.validate_continue`.
    pub validate_continue: bool,
}

impl BaseExecutor {
    /// `BaseExecutor.__init__(scenario_step, context, executor=None, validate_continue=False)`
    /// with `class_name = self.__class__.__name__`.
    /// Python reference: cpact/executor/base_executor.py:41
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(
        class_name: &str,
        scenario_step: &ScenarioStep,
        context: &Arc<Context>,
        executor: Option<&Arc<ThreadPoolExecutor>>,
        validate_continue: bool,
    ) -> Result<Self, PyException> {
        let logger = TestLogger::instance()?.get_logger();
        // Python reference: cpact/executor/base_executor.py:58 (decision D4: the step repr)
        logger.info(format!("Initializing {class_name} with step: {}", scenario_step.py_repr()));
        Ok(Self {
            logger,
            scenario_step: scenario_step.clone(),
            step: scenario_step.step_details.clone(),
            context: Arc::clone(context),
            thread_executor: executor.cloned(),
            validate_continue,
        })
    }
}
