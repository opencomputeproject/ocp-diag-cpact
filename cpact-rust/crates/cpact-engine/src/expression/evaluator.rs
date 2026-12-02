// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python reference: `cpact/expression/evaluator.py` (`UnsafeExpressionError`,
//! `_MAX_EXPRESSION_LENGTH`, `_COMPARE_OPS`, `_BIN_OPS`, `_UNARY_OPS`, `safe_eval`,
//! `_eval_node`, `_require_number`, `ExpressionEvaluator`).
//!
//! `ast.parse(expression.strip(), mode="eval")` is the CPython 3.11.9 tokenizer and PEG
//! parser ported in this module's siblings (every `SyntaxError` text, line and class);
//! `_eval_node` runs over that AST with CPython's object semantics (`value.rs`).
//!
//! Python's recursion limit (1000) bounds `_eval_node`: the frames below the first
//! `_eval_node` call are the `safe_eval` frame's depth, passed in by the caller
//! ([`safe_eval_at`], [`ExpressionEvaluator::evaluate_at`]) and defaulting to the depth
//! measured on `main.py`'s run path for a top-level step ([`STEP_SAFE_EVAL_FRAME`]; each
//! `invoke_scenario` level adds [`INVOKE_SCENARIO_FRAMES`]). Every recursive entry
//! CPython counts on the way (`_eval_node`/`_require_number`/lambda/list comprehension
//! frames, `isinstance(x, (..))`, rich comparisons, exception class calls) is counted
//! here, so the same input fails with the same `RecursionError` text.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_ops::{dict_get, py_iter};
use cpact_pyshim::py_warnings::{WarningLocation, format_warning};
use cpact_pyshim::{py_fmt as fmt, py_str, py_sys};
use cpact_pyshim::value::{PyDict, PyKey, PyValue};
use cpact_utils::custom_exception_handler::CustomExceptionHandler;
use cpact_utils::logger_utils::TestLogger;

use super::ast::{BoolOpKind, CmpOp, E, ExprKind, Operator, UnaryOpKind};
use super::bigint::BigInt;
use super::parser::Parser;
use super::rules::eval;
use super::tokenizer::{FILENAME, PyErr, Tok};
use super::value::{SetObj, Value, type_error};

/// `_MAX_EXPRESSION_LENGTH`.
// Python reference: cpact/expression/evaluator.py:46
pub const MAX_EXPRESSION_LENGTH: usize = 2000;

/// `sys.getrecursionlimit()` (default).
const RECURSION_LIMIT: i64 = 1000;

/// Python frame depth of `StepExecutor.run` for a step of a recipe `main.py` runs:
/// `<module>` (main.py) → `cpact.main.main` → `run_test` → `Orchestrator.run` →
/// `Orchestrator._run_steps` → `StepExecutor.run`. Measured on the oracle's real run path
/// (`main.py --run_all_scenarios`, a probe in `safe_eval`): `safe_eval` is at depth 9, and
/// `"-" * 989 + "1"` is the deepest unary chain that still evaluates there.
// Python reference: cpact/core/orchestrator.py:182, cpact/core/step_executor.py:76
pub const STEP_RUN_FRAME: i64 = 6;

/// Frames one `invoke_scenario` level adds between a step's `StepExecutor.run` and the
/// invoked recipe's `StepExecutor.run`: `StepExecutor._execute_step` →
/// `ScenarioInvoker.execute` → `ScenarioRunner.run` → `ScenarioRunner._run` →
/// `StepExecutor.run`. Measured: a step of an invoked recipe evaluates at depth 14 (deepest
/// unary chain 984).
// Python reference: cpact/core/step_executor.py:121, cpact/executor/scenario_invoker.py:134,
// cpact/core/scenario_runner.py:84,130
pub const INVOKE_SCENARIO_FRAMES: i64 = 5;

/// Python frame depth of `StepExecutor.run(validate_continue=True)` when
/// `Orchestrator.finalize_all_continued_steps` (called from `_run_steps`) re-runs a
/// continued step: one frame deeper than [`STEP_RUN_FRAME`]. Measured: `safe_eval` at
/// depth 10, deepest unary chain 988.
// Python reference: cpact/core/orchestrator.py:231,344
pub const CONTINUED_STEP_RUN_FRAME: i64 = STEP_RUN_FRAME + 1;

/// Frames from the caller of `ExpressionEvaluator.evaluate` to `safe_eval`: `evaluate`,
/// `_evaluate_single`, `safe_eval`.
pub const EVALUATE_TO_SAFE_EVAL_FRAMES: i64 = 3;

/// The recursion depth (frames and C-level recursive entries) of the `safe_eval` frame
/// for a top-level step (the first `_eval_node` frame is entry `STEP_SAFE_EVAL_FRAME +
/// 1`): [`STEP_RUN_FRAME`] + [`EVALUATE_TO_SAFE_EVAL_FRAMES`] = 9.
pub const STEP_SAFE_EVAL_FRAME: i64 = STEP_RUN_FRAME + EVALUATE_TO_SAFE_EVAL_FRAMES;

/// Stack reserved (not committed) for the thread that parses and evaluates: the PEG
/// parser recurses up to `MAXSTACK` (6000) rule levels before CPython raises
/// `MemoryError`, and `_eval_node` up to the recursion limit; neither fits the engine's
/// 8 MiB thread in debug builds.
const PARSER_STACK_BYTES: usize = 256 << 20;

/// `UnsafeExpressionError(msg)` (a `ValueError` subclass).
// Python reference: cpact/expression/evaluator.py:42
pub fn unsafe_expression_error(msg: impl Into<String>) -> PyException {
    PyException::new("cpact.expression.evaluator", "UnsafeExpressionError", msg)
}

fn recursion_error(where_: &str) -> PyException {
    PyException::builtin("RecursionError", format!("maximum recursion depth exceeded{where_}"))
}

/// One recursive entry at depth `k` (`_Py_EnterRecursiveCall` / a frame push).
fn enter(k: i64, where_: &str) -> Result<(), PyException> {
    if k > RECURSION_LIMIT { Err(recursion_error(where_)) } else { Ok(()) }
}

const IN_INSTANCECHECK: &str = " in __instancecheck__";
const IN_COMPARISON: &str = " in comparison";
const CALLING: &str = " while calling a Python object";

/// What `ast.parse` + `_eval_node` produced: the result, the `SyntaxWarning`s issued while
/// parsing (message, line), and, when the result is a `KeyError` whose `str()` raises
/// (its key's `repr()` fails: an int over 4300 digits), that exception.
type EvalOutcome = (Result<Value, PyException>, Vec<(String, i64)>, Option<PyException>);

/// `ast.parse(source, mode="eval")` and `_eval_node` (the `safe_eval` frame at depth
/// `frame`) on a thread with room for the parser's recursion (and `_eval_node`'s,
/// bounded by the recursion limit).
fn parse_and_eval(source: &str, names: &PyDict, frame: i64) -> EvalOutcome {
    let run = || {
        let mut p = Parser::new(Tok::new(source, false), false);
        let tree = p.run(eval);
        let warnings = std::mem::take(&mut p.tok.warnings);
        drop(p);
        let mut str_error = None;
        let result = tree.map_err(py_err_to_exception).and_then(|tree| {
            let mut ev = Evaluator { names, cache: HashMap::new(), key_str_error: None };
            let r = ev.eval_node(&tree, frame.saturating_add(1));
            str_error = ev.key_str_error.take();
            r
        });
        // Only the KeyError that ends the evaluation is the one recorded.
        let str_error = match &result {
            Err(e) if e.is("KeyError") && e.message == KEY_STR_FAILED => str_error,
            // CATCH-ALL: any other outcome has a printable str().
            _ => None,
        };
        (result, warnings, str_error)
    };
    std::thread::scope(|s| match std::thread::Builder::new().stack_size(PARSER_STACK_BYTES).spawn_scoped(s, run) {
        Ok(handle) => handle
            .join()
            .unwrap_or_else(|_| (Err(PyException::builtin("SystemError", "expression thread failed")), Vec::new(), None)),
        Err(_) => (Err(PyException::builtin("MemoryError", "")), Vec::new(), None),
    })
}

/// `traceback`'s text for an exception whose `str()` raises (`_safe_string`).
const KEY_STR_FAILED: &str = "<exception str() failed>";

fn py_err_to_exception(err: PyErr) -> PyException {
    match err {
        PyErr::Syntax { class, args } => PyException::syntax_error(class, *args),
        PyErr::NoMemory => PyException::builtin("MemoryError", ""),
        PyErr::Unicode(m) => PyException::builtin("UnicodeDecodeError", m),
        PyErr::Value(m) => PyException::builtin("ValueError", m),
        PyErr::System(m) => PyException::builtin("SystemError", m),
    }
}

/// `safe_eval(expression, names)` called from a top-level recipe step (the `safe_eval`
/// frame at [`STEP_SAFE_EVAL_FRAME`]); see [`safe_eval_at`].
///
/// # Errors
/// What Python raises: `UnsafeExpressionError`, `SyntaxError` (and subclasses),
/// `NameError`, `TypeError`, `KeyError`, `IndexError`, `ZeroDivisionError`,
/// `OverflowError`, `ValueError`, `RecursionError`, `MemoryError`.
// Python reference: cpact/expression/evaluator.py:76
pub fn safe_eval(expression: &PyValue, names: &PyDict) -> Result<Value, PyException> {
    safe_eval_at(expression, names, STEP_SAFE_EVAL_FRAME)
}

/// `safe_eval(expression, names)` with its frame at Python recursion depth `frame` (where
/// `_eval_node`'s `RecursionError` starts depends on it): [`STEP_SAFE_EVAL_FRAME`] for a
/// top-level step; in general the depth of `evaluate`'s caller plus
/// [`EVALUATE_TO_SAFE_EVAL_FRAMES`].
///
/// # Errors
/// As [`safe_eval`].
pub fn safe_eval_at(expression: &PyValue, names: &PyDict, frame: i64) -> Result<Value, PyException> {
    safe_eval_detailed(expression, names, frame).map_err(|f| f.exception)
}

/// A `safe_eval` failure: the exception, and, when `str()` of it raises (a `KeyError`
/// whose key is an int over 4300 digits), the exception `str()` raises.
#[derive(Debug, Clone)]
pub struct EvalFailure {
    pub exception: PyException,
    /// What `str(exception)` raises (`ValueError: Exceeds the limit (4300 digits) ...`).
    pub str_error: Option<PyException>,
}

/// [`safe_eval_at`], keeping whether `str()` of the exception raises.
///
/// # Errors
/// As [`safe_eval`].
pub fn safe_eval_detailed(expression: &PyValue, names: &PyDict, frame: i64) -> Result<Value, Box<EvalFailure>> {
    let fail = |exception| Box::new(EvalFailure { exception, str_error: None });
    let PyValue::Str(expression) = expression else {
        return Err(fail(unsafe_expression_error("Expression must be a string")));
    };
    if py_str::len(expression) > MAX_EXPRESSION_LENGTH {
        return Err(fail(unsafe_expression_error(format!(
            "Expression longer than {MAX_EXPRESSION_LENGTH} characters"
        ))));
    }
    let source = py_str::strip(expression);
    if source.contains('\0') {
        let args = cpact_pyshim::py_exception::SyntaxErrorArgs {
            msg: "source code string cannot contain null bytes".to_owned(),
            ..Default::default()
        };
        return Err(fail(PyException::syntax_error("SyntaxError", args)));
    }
    let (result, warnings, str_error) = parse_and_eval(source, names, frame);
    for (msg, lineno) in warnings {
        let at = WarningLocation { filename: FILENAME, lineno: u32::try_from(lineno.max(0)).unwrap_or(0), line: "" };
        // `warnings.showwarning` swallows an OSError from the stream.
        let _ = py_sys::stderr().write(&format_warning("SyntaxWarning", &msg, &at));
    }
    result.map_err(|exception| Box::new(EvalFailure { exception, str_error }))
}

struct Evaluator<'a> {
    names: &'a PyDict,
    /// One object per name (Python returns the same object for every lookup).
    cache: HashMap<String, Value>,
    /// What `str()` of the last `KeyError` raised for an unprintable key raises.
    key_str_error: Option<PyException>,
}

fn op_symbol(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Lt => "<",
        CmpOp::LtE => "<=",
        CmpOp::Gt => ">",
        CmpOp::GtE => ">=",
        CmpOp::Eq => "==",
        CmpOp::NotEq => "!=",
        CmpOp::Is | CmpOp::IsNot | CmpOp::In | CmpOp::NotIn => "in",
    }
}

fn ord_matches(ord: Option<Ordering>, op: CmpOp) -> bool {
    match (ord, op) {
        (None, CmpOp::NotEq) => true,
        (None, _) => false,
        (Some(o), CmpOp::Eq) => o == Ordering::Equal,
        (Some(o), CmpOp::NotEq) => o != Ordering::Equal,
        (Some(o), CmpOp::Lt) => o == Ordering::Less,
        (Some(o), CmpOp::LtE) => o != Ordering::Greater,
        (Some(o), CmpOp::Gt) => o == Ordering::Greater,
        (Some(o), CmpOp::GtE) => o != Ordering::Less,
        (Some(_), CmpOp::Is | CmpOp::IsNot | CmpOp::In | CmpOp::NotIn) => false,
    }
}

/// A real number operand (`int`/`bool` or `float`).
enum Num<'a> {
    Int(&'a BigInt),
    Float(f64),
}

fn as_num(v: &Value) -> Option<Num<'_>> {
    match v {
        Value::Int(i) => Some(Num::Int(&i.0)),
        Value::Float(f) => Some(Num::Float(**f)),
        // CATCH-ALL: bool is handled by the callers (it is an int subclass).
        _ => None,
    }
}

fn num_cmp(a: &Value, b: &Value) -> Option<Option<Ordering>> {
    let bool_int = |v: &Value| match v {
        Value::Bool(x) => Some(BigInt::from_i64(i64::from(*x))),
        // CATCH-ALL: not a bool.
        _ => None,
    };
    let (ba, bb) = (bool_int(a), bool_int(b));
    let na = ba.as_ref().map(Num::Int).or_else(|| as_num(a))?;
    let nb = bb.as_ref().map(Num::Int).or_else(|| as_num(b))?;
    Some(match (na, nb) {
        (Num::Int(x), Num::Int(y)) => Some(x.cmp_int(y)),
        (Num::Int(x), Num::Float(y)) => x.cmp_f64(y),
        (Num::Float(x), Num::Int(y)) => y.cmp_f64(x).map(Ordering::reverse),
        (Num::Float(x), Num::Float(y)) => x.partial_cmp(&y),
    })
}

/// `complex == number` (`complex_richcompare`).
fn complex_eq(c: (f64, f64), other: &Value) -> Option<bool> {
    match other {
        Value::Complex(o) => Some(c.0 == o.0 && c.1 == o.1),
        Value::Int(_) | Value::Bool(_) | Value::Float(_) => {
            if c.1 != 0.0 {
                return Some(false);
            }
            let real = Value::float(c.0);
            Some(num_cmp(&real, other).flatten() == Some(Ordering::Equal))
        }
        // CATCH-ALL: not a number.
        _ => None,
    }
}

fn date_cmp(a: &PyValue, b: &PyValue) -> Option<Ordering> {
    match (a, b) {
        (PyValue::Date(x), PyValue::Date(y)) => Some(x.cmp(y)),
        (PyValue::DateTime(x), PyValue::DateTime(y)) if x.utc_offset_seconds.is_none() && y.utc_offset_seconds.is_none() => {
            Some((x.date, x.hour, x.minute, x.second, x.microsecond).cmp(&(y.date, y.hour, y.minute, y.second, y.microsecond)))
        }
        // CATCH-ALL: other date/datetime pairs are not ordered here.
        _ => None,
    }
}

impl Evaluator<'_> {
    /// `_eval_node(node, names)` at recursion depth `k`.
    // Python reference: cpact/expression/evaluator.py:93
    fn eval_node(&mut self, node: &E, k: i64) -> Result<Value, PyException> {
        enter(k, "")?;
        let k1 = k.saturating_add(1);
        match &node.kind {
            ExprKind::Constant { value } => return Ok(value.clone()),
            ExprKind::Name { id } => return self.lookup(id, k),
            ExprKind::BoolOp { op, values } => {
                let is_and = *op == BoolOpKind::And;
                let mut value = Value::None;
                for operand in values {
                    value = self.eval_node(operand, k1)?;
                    if is_and && !value.is_truthy() {
                        return Ok(value);
                    }
                    if !is_and && value.is_truthy() {
                        return Ok(value);
                    }
                }
                return Ok(value);
            }
            ExprKind::UnaryOp { op, operand } if *op != UnaryOpKind::Invert => {
                let operand = self.eval_node(operand, k1)?;
                if *op != UnaryOpKind::Not {
                    require_number(&operand, k1)?;
                }
                return Ok(match op {
                    UnaryOpKind::Not => Value::Bool(!operand.is_truthy()),
                    UnaryOpKind::USub => match &operand {
                        Value::Int(i) => Value::int(i.0.neg()),
                        Value::Float(f) => Value::float(-**f),
                        // CATCH-ALL: `_require_number` admitted only int/float.
                        _ => operand,
                    },
                    // `+x` returns the same int/float object.
                    UnaryOpKind::UAdd | UnaryOpKind::Invert => operand,
                });
            }
            ExprKind::Compare { left, ops, comparators } => {
                let mut left = self.eval_node(left, k1)?;
                for (op, comparator) in ops.iter().zip(comparators) {
                    let right = self.eval_node(comparator, k1)?;
                    if !self.compare(*op, &left, &right, k1)? {
                        return Ok(Value::Bool(false));
                    }
                    left = right;
                }
                return Ok(Value::Bool(true));
            }
            ExprKind::BinOp { left, op, right }
                if matches!(op, Operator::Add | Operator::Sub | Operator::Mult | Operator::Div | Operator::FloorDiv | Operator::Mod) =>
            {
                let left = self.eval_node(left, k1)?;
                let right = self.eval_node(right, k1)?;
                require_number(&left, k1)?;
                require_number(&right, k1)?;
                return binop(*op, &left, &right);
            }
            // CATCH-ALL: the remaining node types are handled below.
            _ => {}
        }
        // isinstance(node, (ast.List, ast.Tuple, ast.Set))
        enter(k1, IN_INSTANCECHECK)?;
        match &node.kind {
            ExprKind::List { elts } | ExprKind::Tuple { elts } | ExprKind::Set { elts } => {
                // [_eval_node(elt, names) for elt in node.elts]
                enter(k1, "")?;
                let mut items = Vec::with_capacity(elts.len());
                for elt in elts {
                    items.push(self.eval_node(elt, k.saturating_add(2))?);
                }
                return match &node.kind {
                    ExprKind::Tuple { .. } => Ok(Value::Tuple(Arc::new(items))),
                    ExprKind::Set { .. } => {
                        let mut cmp = |a: &Value, b: &Value| -> Result<bool, PyException> {
                            if let (Value::Str(x), Value::Str(y)) = (a, b) {
                                return Ok(x == y);
                            }
                            self.rich_bool(CmpOp::Eq, a, b, k1)
                        };
                        Ok(Value::Set(Arc::new(SetObj::from_items(&items, &mut cmp)?)))
                    }
                    // CATCH-ALL: List.
                    _ => Ok(Value::List(Arc::new(items))),
                };
            }
            ExprKind::Subscript { value, slice } if !matches!(slice.kind, ExprKind::Slice) => {
                let container = self.eval_node(value, k1)?;
                enter(k1, IN_INSTANCECHECK)?;
                if !matches!(container, Value::Dict(_) | Value::List(_) | Value::Tuple(_) | Value::Str(_)) {
                    enter(k1, CALLING)?;
                    return Err(unsafe_expression_error(format!("Indexing is not supported on {}", container.type_name())));
                }
                let index = self.eval_node(slice, k1)?;
                return self.subscript(&container, &index, k1);
            }
            // CATCH-ALL: every other node type is rejected.
            _ => {}
        }
        enter(k1, CALLING)?;
        Err(unsafe_expression_error(format!("Unsupported syntax in expression: {}", node.kind.type_name())))
    }

    fn lookup(&mut self, id: &str, k: i64) -> Result<Value, PyException> {
        if let Some(v) = self.cache.get(id) {
            return Ok(v.clone());
        }
        match self.names.get(&PyKey::str(id)) {
            Some(v) => {
                let value = Value::from(v);
                self.cache.insert(id.to_owned(), value.clone());
                Ok(value)
            }
            None => {
                enter(k.saturating_add(1), CALLING)?;
                Err(PyException::builtin("NameError", format!("name '{id}' is not defined")))
            }
        }
    }

    /// `_COMPARE_OPS[type(op)](left, right)` (truthiness of the result), called from the
    /// frame at depth `k - 1`.
    fn compare(&mut self, op: CmpOp, a: &Value, b: &Value, k: i64) -> Result<bool, PyException> {
        match op {
            CmpOp::Is => Ok(a.is(b)),
            CmpOp::IsNot => Ok(!a.is(b)),
            CmpOp::In | CmpOp::NotIn => {
                // lambda a, b: a in b
                enter(k, "")?;
                let r = self.contains(b, a, k.saturating_add(1))?;
                Ok(if op == CmpOp::In { r } else { !r })
            }
            // CATCH-ALL: operator.eq/ne/lt/le/gt/ge.
            _ => self.rich(op, a, b, k),
        }
    }

    /// `PyObject_RichCompareBool(a, b, op)`: identity shortcut for `==`/`!=`.
    fn rich_bool(&mut self, op: CmpOp, a: &Value, b: &Value, k: i64) -> Result<bool, PyException> {
        if a.is(b) {
            if op == CmpOp::Eq {
                return Ok(true);
            }
            if op == CmpOp::NotEq {
                return Ok(false);
            }
        }
        self.rich(op, a, b, k)
    }

    /// `PyObject_RichCompare(a, b, op)` (truthiness of the result) at depth `k`.
    fn rich(&mut self, op: CmpOp, a: &Value, b: &Value, k: i64) -> Result<bool, PyException> {
        enter(k, IN_COMPARISON)?;
        let k1 = k.saturating_add(1);
        if let Some(ord) = num_cmp(a, b) {
            return Ok(ord_matches(ord, op));
        }
        let eq_op = matches!(op, CmpOp::Eq | CmpOp::NotEq);
        let unsupported = || {
            type_error(format!("'{}' not supported between instances of '{}' and '{}'", op_symbol(op), a.tp_name(), b.tp_name()))
        };
        match (a, b) {
            (Value::Complex(c), other) | (other, Value::Complex(c)) => {
                if let (true, Some(eq)) = (eq_op, complex_eq(**c, other)) {
                    return Ok(if op == CmpOp::Eq { eq } else { !eq });
                }
            }
            (Value::Str(x), Value::Str(y)) => return Ok(ord_matches(Some(x.as_str().cmp(y.as_str())), op)),
            (Value::Bytes(x), Value::Bytes(y)) => return Ok(ord_matches(Some(x.as_slice().cmp(y.as_slice())), op)),
            (Value::List(x), Value::List(y)) | (Value::Tuple(x), Value::Tuple(y)) => {
                if x.len() != y.len() && eq_op {
                    return Ok(op == CmpOp::NotEq);
                }
                let mut differ = None;
                for (i, (p, q)) in x.iter().zip(y.iter()).enumerate() {
                    if p.is(q) {
                        continue;
                    }
                    if !self.rich_bool(CmpOp::Eq, p, q, k1)? {
                        differ = Some(i);
                        break;
                    }
                }
                let Some(i) = differ else {
                    return Ok(ord_matches(Some(x.len().cmp(&y.len())), op));
                };
                if op == CmpOp::Eq {
                    return Ok(false);
                }
                if op == CmpOp::NotEq {
                    return Ok(true);
                }
                let (Some(p), Some(q)) = (x.get(i), y.get(i)) else { return Ok(false) };
                return self.rich(op, p, q, k1);
            }
            (Value::Set(x), Value::Set(y)) => {
                let subset = |me: &mut Self, s: &SetObj, t: &SetObj| -> Result<bool, PyException> {
                    if s.len() > t.len() {
                        return Ok(false);
                    }
                    for (h, v) in s.iter_hashed() {
                        if !me.set_contains(t, v, h, k1)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                };
                return Ok(match op {
                    CmpOp::Eq => x.len() == y.len() && subset(self, x, y)?,
                    CmpOp::NotEq => !(x.len() == y.len() && subset(self, x, y)?),
                    CmpOp::LtE => subset(self, x, y)?,
                    CmpOp::Lt => x.len() < y.len() && subset(self, x, y)?,
                    CmpOp::GtE => subset(self, y, x)?,
                    CmpOp::Gt => y.len() < x.len() && subset(self, y, x)?,
                    CmpOp::Is | CmpOp::IsNot | CmpOp::In | CmpOp::NotIn => false,
                });
            }
            (Value::Dict(x), Value::Dict(y)) if eq_op => {
                let mut equal = x.len() == y.len();
                if equal {
                    for (key, aval) in x.iter() {
                        let h = key.py_hash()?;
                        match self.dict_lookup(y, key, h, k1)? {
                            Some(bval) => {
                                if !self.rich_bool(CmpOp::Eq, aval, &bval, k1)? {
                                    equal = false;
                                    break;
                                }
                            }
                            None => {
                                equal = false;
                                break;
                            }
                        }
                    }
                }
                return Ok(if op == CmpOp::Eq { equal } else { !equal });
            }
            (Value::Other(x), Value::Other(y)) => {
                if eq_op {
                    let eq = **x == **y;
                    return Ok(if op == CmpOp::Eq { eq } else { !eq });
                }
                if let Some(ord) = date_cmp(x, y) {
                    return Ok(ord_matches(Some(ord), op));
                }
            }
            // CATCH-ALL: no rich comparison between these types.
            _ => {}
        }
        if eq_op {
            // object.__eq__: identity.
            let same = a.is(b);
            return Ok(if op == CmpOp::Eq { same } else { !same });
        }
        Err(unsupported())
    }

    /// `x in container` (`PySequence_Contains`), comparisons at depth `k`.
    fn contains(&mut self, container: &Value, x: &Value, k: i64) -> Result<bool, PyException> {
        match container {
            Value::Str(s) => match x {
                Value::Str(needle) => Ok(s.contains(needle.as_str())),
                // CATCH-ALL: only str is searched in str.
                _ => Err(type_error(format!("'in <string>' requires string as left operand, not {}", x.tp_name()))),
            },
            Value::Bytes(b) => match x {
                Value::Int(_) | Value::Bool(_) => {
                    let v = match x {
                        Value::Bool(t) => i64::from(*t),
                        Value::Int(i) => i.0.to_i64().unwrap_or(if i.0.cmp_int(&BigInt::zero()) == Ordering::Less { i64::MIN } else { i64::MAX }),
                        // CATCH-ALL: matched above.
                        _ => 0,
                    };
                    if !(0..256).contains(&v) {
                        return Err(PyException::builtin("ValueError", "byte must be in range(0, 256)"));
                    }
                    Ok(b.iter().any(|&c| i64::from(c) == v))
                }
                Value::Bytes(needle) => {
                    Ok(needle.is_empty() || b.windows(needle.len()).any(|w| w == needle.as_slice()))
                }
                // CATCH-ALL: not bytes-like.
                _ => Err(type_error(format!("a bytes-like object is required, not '{}'", x.tp_name()))),
            },
            Value::List(items) | Value::Tuple(items) => {
                for item in items.iter() {
                    if self.rich_bool(CmpOp::Eq, item, x, k)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Value::Dict(d) => {
                let h = x.py_hash()?;
                Ok(self.dict_lookup(d, x, h, k)?.is_some())
            }
            Value::Set(s) => {
                let h = x.py_hash()?;
                self.set_contains(s, x, h, k)
            }
            // CATCH-ALL: not a container.
            _ => Err(type_error(format!("argument of type '{}' is not iterable", container.tp_name()))),
        }
    }

    fn set_contains(&mut self, s: &SetObj, x: &Value, h: i64, k: i64) -> Result<bool, PyException> {
        for (eh, v) in s.iter_hashed() {
            if eh != h {
                continue;
            }
            if v.is(x) {
                return Ok(true);
            }
            if let (Value::Str(a), Value::Str(b)) = (v, x) {
                if a == b {
                    return Ok(true);
                }
                continue;
            }
            if self.rich(CmpOp::Eq, v, x, k)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A dict lookup (`dict[key]`): the stored value.
    fn dict_lookup(&mut self, d: &[(Value, Value)], key: &Value, h: i64, k: i64) -> Result<Option<Value>, PyException> {
        for (ek, ev) in d {
            if ek.py_hash()? != h {
                continue;
            }
            if ek.is(key) {
                return Ok(Some(ev.clone()));
            }
            if let (Value::Str(a), Value::Str(b)) = (ek, key) {
                if a == b {
                    return Ok(Some(ev.clone()));
                }
                continue;
            }
            if self.rich(CmpOp::Eq, ek, key, k)? {
                return Ok(Some(ev.clone()));
            }
        }
        Ok(None)
    }

    /// `container[index]` for dict, list, tuple and str.
    fn subscript(&mut self, container: &Value, index: &Value, k: i64) -> Result<Value, PyException> {
        let as_index = |v: &Value| -> Option<Option<i64>> {
            match v {
                Value::Bool(b) => Some(Some(i64::from(*b))),
                Value::Int(i) => Some(i.0.to_i64()),
                // CATCH-ALL: not an index.
                _ => None,
            }
        };
        let seq_get = |len: usize, what: &str, idx: Option<i64>| -> Result<usize, PyException> {
            // PyNumber_AsSsize_t(item, PyExc_IndexError)
            let Some(i) = idx else {
                return Err(PyException::builtin("IndexError", "cannot fit 'int' into an index-sized integer"));
            };
            let n = i64::try_from(len).unwrap_or(i64::MAX);
            let j = if i < 0 { i.saturating_add(n) } else { i };
            if j < 0 || j >= n {
                return Err(PyException::builtin("IndexError", format!("{what} index out of range")));
            }
            Ok(usize::try_from(j).unwrap_or(0))
        };
        match container {
            Value::Dict(d) => {
                let h = index.py_hash()?;
                match self.dict_lookup(d, index, h, k)? {
                    Some(v) => Ok(v),
                    None => {
                        let text = match index.py_repr() {
                            Ok(text) => text,
                            Err(e) => {
                                // str(KeyError(key)) raises what repr(key) raises.
                                self.key_str_error = Some(e);
                                KEY_STR_FAILED.to_owned()
                            }
                        };
                        Err(PyException::builtin("KeyError", text))
                    }
                }
            }
            Value::List(items) | Value::Tuple(items) => {
                let what = if matches!(container, Value::List(_)) { "list" } else { "tuple" };
                let Some(idx) = as_index(index) else {
                    return Err(type_error(format!("{what} indices must be integers or slices, not {}", index.tp_name())));
                };
                let j = seq_get(items.len(), what, idx)?;
                Ok(items.get(j).cloned().unwrap_or(Value::None))
            }
            Value::Str(s) => {
                let Some(idx) = as_index(index) else {
                    return Err(type_error(format!("string indices must be integers, not '{}'", index.tp_name())));
                };
                let len = s.chars().count();
                let j = seq_get(len, "string", idx)?;
                Ok(Value::str(s.chars().nth(j).map(String::from).unwrap_or_default()))
            }
            // CATCH-ALL: the caller admitted only dict/list/tuple/str.
            _ => Ok(Value::None),
        }
    }
}


/// `_require_number(value)` (its frame at depth `k`).
// Python reference: cpact/expression/evaluator.py:157
fn require_number(value: &Value, k: i64) -> Result<(), PyException> {
    enter(k, "")?;
    let k1 = k.saturating_add(1);
    if !matches!(value, Value::Bool(_)) {
        enter(k1, IN_INSTANCECHECK)?;
        if matches!(value, Value::Int(_) | Value::Float(_)) {
            return Ok(());
        }
    }
    enter(k1, CALLING)?;
    Err(unsafe_expression_error(format!("Arithmetic is only supported on numbers, got {}", value.type_name())))
}

fn to_float(v: &Value) -> Result<f64, PyException> {
    match v {
        Value::Int(i) => i.0.to_f64().ok_or_else(|| PyException::builtin("OverflowError", "int too large to convert to float")),
        Value::Float(f) => Ok(**f),
        // CATCH-ALL: `_require_number` admitted only int/float.
        _ => Ok(0.0),
    }
}

fn zero_division(msg: &str) -> PyException {
    PyException::builtin("ZeroDivisionError", msg)
}

/// `_BIN_OPS[type(node.op)](left, right)` on two numbers.
fn binop(op: Operator, a: &Value, b: &Value) -> Result<Value, PyException> {
    if let (Value::Int(x), Value::Int(y)) = (a, b) {
        let (x, y) = (&x.0, &y.0);
        return Ok(match op {
            Operator::Add => Value::int(x.add(y)),
            Operator::Sub => Value::int(x.sub(y)),
            Operator::Mult => Value::int(x.mul(y)),
            Operator::Div => match x.true_div(y) {
                Ok(f) => Value::float(f),
                Err(true) => return Err(zero_division("division by zero")),
                Err(false) => {
                    return Err(PyException::builtin("OverflowError", "integer division result too large for a float"));
                }
            },
            Operator::FloorDiv => match x.divmod_floor(y) {
                Some((q, _)) => Value::int(q),
                None => return Err(zero_division("integer division or modulo by zero")),
            },
            Operator::Mod => match x.divmod_floor(y) {
                Some((_, r)) => Value::int(r),
                None => return Err(zero_division("integer modulo by zero")),
            },
            // CATCH-ALL: only the six `_BIN_OPS` reach here.
            _ => Value::None,
        });
    }
    let x = to_float(a)?;
    let y = to_float(b)?;
    Ok(Value::float(match op {
        Operator::Add => x + y,
        Operator::Sub => x - y,
        Operator::Mult => x * y,
        Operator::Div => {
            if y == 0.0 {
                return Err(zero_division("float division by zero"));
            }
            x / y
        }
        Operator::FloorDiv => {
            if y == 0.0 {
                return Err(zero_division("float floor division by zero"));
            }
            float_div_mod(x, y).0
        }
        Operator::Mod => {
            if y == 0.0 {
                return Err(zero_division("float modulo"));
            }
            let mut m = x % y;
            if m != 0.0 {
                if (y < 0.0) != (m < 0.0) {
                    m += y;
                }
            } else {
                m = 0.0_f64.copysign(y);
            }
            m
        }
        // CATCH-ALL: only the six `_BIN_OPS` reach here.
        _ => 0.0,
    }))
}

/// `_float_div_mod`: `(floordiv, mod)`.
fn float_div_mod(vx: f64, wx: f64) -> (f64, f64) {
    let mut m = vx % wx;
    let mut div = (vx - m) / wx;
    if m != 0.0 {
        if (wx < 0.0) != (m < 0.0) {
            m += wx;
            div -= 1.0;
        }
    } else {
        m = 0.0_f64.copysign(wx);
    }
    let floordiv = if div != 0.0 {
        let mut f = div.floor();
        if div - f > 0.5 {
            f += 1.0;
        }
        f
    } else {
        0.0_f64.copysign(vx / wx)
    };
    (floordiv, m)
}

/// `ExpressionEvaluator`.
///
/// Python's `__init__(self, context)` also stores `self.context` and an `operators`
/// table that nothing reads; the engine passes nothing for them.
// Python reference: cpact/expression/evaluator.py:168
pub struct ExpressionEvaluator {
    logger: Logger,
}

impl ExpressionEvaluator {
    /// `ExpressionEvaluator(context)`: `self.logger = TestLogger().get_logger()`.
    ///
    /// # Errors
    /// What `TestLogger()` raises.
    pub fn new() -> Result<Self, PyException> {
        // Python reference: cpact/expression/evaluator.py:177
        Ok(Self { logger: TestLogger::instance()?.get_logger() })
    }

    /// `evaluate(entry_criteria, diagnostic_keys)` called from a top-level recipe step
    /// (`StepExecutor.run` at [`STEP_RUN_FRAME`]); see [`Self::evaluate_at`].
    ///
    /// # Errors
    /// `TypeError` when `entry_criteria` is not iterable, `AttributeError` for a criterion
    /// that is not a dict, what printing an evaluation error to `sys.stderr` raises, and
    /// the `ValueError` `str()` raises for a `KeyError` on an int key over 4300 digits
    /// (Python's `print_exception` fails inside the `except` block; the `KeyError` is its
    /// `__context__`).
    // Python reference: cpact/expression/evaluator.py:191
    pub fn evaluate(&self, entry_criteria: &PyValue, diagnostic_keys: &PyDict) -> Result<bool, PyException> {
        self.evaluate_at(entry_criteria, diagnostic_keys, STEP_RUN_FRAME)
    }

    /// `evaluate(entry_criteria, diagnostic_keys)` called from a Python frame at recursion
    /// depth `caller_frame` (`safe_eval` then runs at `caller_frame` +
    /// [`EVALUATE_TO_SAFE_EVAL_FRAMES`]): [`STEP_RUN_FRAME`] for a step of the recipe
    /// `main.py` runs, plus [`INVOKE_SCENARIO_FRAMES`] per `invoke_scenario` level above
    /// the step, [`CONTINUED_STEP_RUN_FRAME`] for `finalize_all_continued_steps`.
    ///
    /// # Errors
    /// As [`Self::evaluate`].
    pub fn evaluate_at(&self, entry_criteria: &PyValue, diagnostic_keys: &PyDict, caller_frame: i64) -> Result<bool, PyException> {
        let frame = caller_frame.saturating_add(EVALUATE_TO_SAFE_EVAL_FRAMES);
        let mut results: Vec<bool> = Vec::new();
        for criteria in py_iter(entry_criteria)? {
            if !self.evaluate_single(&criteria, diagnostic_keys, frame)? {
                // Python reference: cpact/expression/evaluator.py:204
                self.logger.info(format!("Entry criteria '{}' not met. Skipping step.", fmt::str(&criteria)));
                results.push(false);
            }
            results.push(true);
        }
        if let [only] = results.as_slice() {
            return Ok(*only);
        }
        Ok(results.iter().all(|r| *r))
    }

    /// `_evaluate_single` (the truthiness of its result), with `safe_eval` at depth `frame`.
    // Python reference: cpact/expression/evaluator.py:212
    fn evaluate_single(&self, entry_criteria: &PyValue, diagnostic_keys: &PyDict, frame: i64) -> Result<bool, PyException> {
        let expression = dict_get(entry_criteria, "expression")?.cloned().unwrap_or(PyValue::None);
        if !expression.is_truthy() {
            // Python reference: cpact/expression/evaluator.py:226
            self.logger.warning("No expression provided for evaluation.");
            return Ok(false);
        }
        let outcome = safe_eval_detailed(&expression, diagnostic_keys, frame).and_then(|result| {
            // Python reference: cpact/expression/evaluator.py:230
            let text = result.py_str().map_err(|exception| Box::new(EvalFailure { exception, str_error: None }))?;
            self.logger.info(format!("[Expression] '{}' => {text}", fmt::str(&expression)));
            Ok(result.is_truthy())
        });
        match outcome.map_err(|f| *f) {
            Ok(met) => Ok(met),
            Err(EvalFailure { exception, str_error: Some(mut raised) }) => {
                // Python reference: cpact/expression/evaluator.py:233 — print_exception(e)
                // calls str(e) (format_exception: `exc_msg = str(exc)`) before printing
                // anything; what that raises leaves the except block with e as __context__.
                raised.context = Some(Box::new(exception));
                Err(raised)
            }
            Err(EvalFailure { exception: e, str_error: None }) => {
                // Python reference: cpact/expression/evaluator.py:233
                CustomExceptionHandler::print_exception(&e)?;
                self.logger.error(format!("Failed to evaluate expression '{}': {e}", fmt::str(&expression)));
                Ok(false)
            }
        }
    }
}
