// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/schema_service.py`.

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_utils::logger_utils::TestLogger;

use crate::models::validation_request::ValidationRequest;
use crate::models::validation_result::ValidationResult;
use crate::reports::schema_reports::SchemaReporter;
use crate::validators::schema_validator::SchemaValidator;

/// `SchemaService`: validates a request and publishes the report.
///
/// Port addition: `caller_frames`, the Python frame depth of the code that calls
/// `SchemaService.validate` (`len(inspect.stack(0))` there; see
/// [`crate::SCHEMA_CHECK_CALLER_FRAMES`], [`crate::RUN_CALLER_FRAMES`]). Python's
/// `RecursionError` thresholds depend on it.
#[derive(Debug, Clone)]
pub struct SchemaService {
    /// `self.logger`
    pub logger: Logger,
    /// `self.validator`
    pub validator: SchemaValidator,
    /// `self.reporter`
    pub reporter: SchemaReporter,
    caller_frames: usize,
}

impl SchemaService {
    /// `SchemaService(logger=None)`: `logger or TestLogger().get_logger()`, then
    /// `SchemaValidator()` and `SchemaReporter(logger=self.logger)`.
    ///
    /// # Errors
    /// What `TestLogger()` raises on first use.
    pub fn new(logger: Option<Logger>, caller_frames: usize) -> Result<Self, PyException> {
        let logger = match logger {
            Some(l) => l,
            None => TestLogger::instance()?.get_logger(),
        };

        let validator = SchemaValidator;

        let reporter = SchemaReporter::new(Some(logger.clone()))?;

        Ok(Self { logger, validator, reporter, caller_frames })
    }

    /// `validate(request, publish_report=True)`.
    ///
    /// # Errors
    /// What validating or publishing raises (no report is published after a failure).
    pub fn validate(&self, request: &ValidationRequest, publish_report: bool) -> Result<ValidationResult, PyException> {
        // This method's frame is one below the caller; the validator's one more.
        let frame = self.caller_frames.saturating_add(1);
        let result = self.validator.validate(request, frame.saturating_add(1))?;

        if publish_report {
            self.reporter.publish(&result)?;
        }

        Ok(result)
    }
}
