// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python sources: `cpact/scoring/*` (score_manager, score_models, score_result, utils/score_utils).
//!
//! Translated: `score_models` ([`score_models`]), `score_manager` ([`score_manager`]),
//! `score_result` ([`score_result`]) and `utils/score_utils` ([`utils::score_utils`]).

pub mod error;
mod py;
pub mod score_manager;
pub mod score_models;
pub mod score_result;
pub mod utils;

pub use error::ScoringError;
pub use score_manager::{ExecutionOutcome, ProfileEngine, SchemaValidationOutcome, ScoreManager};
pub use score_models::{
    CategoryScore, Event, EventType, ScoreContext, ScoreContextState, ScoreResult, ScoringConfig, StepResult,
};
pub use utils::score_utils::ReportColor;
