// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python reference: `cpact/expression/evaluator.py` (the entry-criteria evaluator) and
//! the parts of CPython 3.11.9 it relies on: `ast.parse(..., mode="eval")` (tokenizer,
//! PEG parser, string literals; every `SyntaxError`), and the object semantics of the
//! values an expression can produce.

mod ast;
mod bigint;
mod evaluator;
mod parser;
mod rules;
mod rules_invalid;
mod rules_more;
mod strings;
mod tokenizer;
mod value;

pub use evaluator::{
    CONTINUED_STEP_RUN_FRAME, EVALUATE_TO_SAFE_EVAL_FRAMES, EvalFailure, ExpressionEvaluator, INVOKE_SCENARIO_FRAMES,
    MAX_EXPRESSION_LENGTH, STEP_RUN_FRAME, STEP_SAFE_EVAL_FRAME, safe_eval, safe_eval_at, safe_eval_detailed,
    unsafe_expression_error,
};
pub use value::Value;
