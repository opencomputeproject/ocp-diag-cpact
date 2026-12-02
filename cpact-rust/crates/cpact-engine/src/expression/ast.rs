// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The subset of CPython's `ast` node types that `ast.parse(..., mode="eval")` builds for
//! an expression. Nodes the evaluator rejects keep only what the parser's error rules
//! inspect (kind, children used by `_PyPegen_get_invalid_target`, locations).

use std::sync::Arc;

use super::value::Value;

pub(crate) type E = Arc<Expr>;

/// `expr` with its location (`col_offset` in UTF-8 bytes, as CPython stores it).
#[derive(Debug)]
pub(crate) struct Expr {
    pub(crate) kind: ExprKind,
    pub(crate) lineno: i64,
    pub(crate) col_offset: i64,
    pub(crate) end_lineno: i64,
    pub(crate) end_col_offset: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoolOpKind {
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operator {
    Add,
    Sub,
    Mult,
    MatMult,
    Div,
    Mod,
    Pow,
    LShift,
    RShift,
    BitOr,
    BitXor,
    BitAnd,
    FloorDiv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnaryOpKind {
    Invert,
    Not,
    UAdd,
    USub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmpOp {
    Eq,
    NotEq,
    Lt,
    LtE,
    Gt,
    GtE,
    Is,
    IsNot,
    In,
    NotIn,
}

#[derive(Debug)]
pub(crate) struct Comprehension {
    pub(crate) iter: E,
    pub(crate) ifs: Vec<E>,
}

#[derive(Debug)]
pub(crate) struct Keyword {
    /// `None` for `**kwargs`.
    pub(crate) arg: Option<String>,
}

#[derive(Debug)]
pub(crate) enum ExprKind {
    BoolOp { op: BoolOpKind, values: Vec<E> },
    NamedExpr,
    BinOp { left: E, op: Operator, right: E },
    UnaryOp { op: UnaryOpKind, operand: E },
    Lambda,
    IfExp,
    Dict,
    Set { elts: Vec<E> },
    ListComp,
    SetComp,
    DictComp,
    GeneratorExp,
    Await,
    Yield,
    YieldFrom,
    Compare { left: E, ops: Vec<CmpOp>, comparators: Vec<E> },
    Call { args: Vec<E>, keywords: Vec<Keyword> },
    FormattedValue,
    JoinedStr,
    Constant { value: Value },
    Attribute,
    Subscript { value: E, slice: E },
    Starred { value: E },
    Name { id: String },
    List { elts: Vec<E> },
    Tuple { elts: Vec<E> },
    Slice,
}

impl ExprKind {
    /// `type(node).__name__`.
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::BoolOp { .. } => "BoolOp",
            Self::NamedExpr => "NamedExpr",
            Self::BinOp { .. } => "BinOp",
            Self::UnaryOp { .. } => "UnaryOp",
            Self::Lambda => "Lambda",
            Self::IfExp => "IfExp",
            Self::Dict => "Dict",
            Self::Set { .. } => "Set",
            Self::ListComp => "ListComp",
            Self::SetComp => "SetComp",
            Self::DictComp => "DictComp",
            Self::GeneratorExp => "GeneratorExp",
            Self::Await => "Await",
            Self::Yield => "Yield",
            Self::YieldFrom => "YieldFrom",
            Self::Compare { .. } => "Compare",
            Self::Call { .. } => "Call",
            Self::FormattedValue => "FormattedValue",
            Self::JoinedStr => "JoinedStr",
            Self::Constant { .. } => "Constant",
            Self::Attribute => "Attribute",
            Self::Subscript { .. } => "Subscript",
            Self::Starred { .. } => "Starred",
            Self::Name { .. } => "Name",
            Self::List { .. } => "List",
            Self::Tuple { .. } => "Tuple",
            Self::Slice => "Slice",
        }
    }
}

impl Expr {
    /// `_PyPegen_get_expr_name`.
    pub(crate) fn expr_name(&self) -> &'static str {
        match &self.kind {
            ExprKind::Attribute => "attribute",
            ExprKind::Subscript { .. } => "subscript",
            ExprKind::Starred { .. } => "starred",
            ExprKind::Name { .. } => "name",
            ExprKind::List { .. } => "list",
            ExprKind::Tuple { .. } => "tuple",
            ExprKind::Lambda => "lambda",
            ExprKind::Call { .. } => "function call",
            ExprKind::BoolOp { .. } | ExprKind::BinOp { .. } | ExprKind::UnaryOp { .. } => "expression",
            ExprKind::GeneratorExp => "generator expression",
            ExprKind::Yield | ExprKind::YieldFrom => "yield expression",
            ExprKind::Await => "await expression",
            ExprKind::ListComp => "list comprehension",
            ExprKind::SetComp => "set comprehension",
            ExprKind::DictComp => "dict comprehension",
            ExprKind::Dict => "dict literal",
            ExprKind::Set { .. } => "set display",
            ExprKind::JoinedStr | ExprKind::FormattedValue => "f-string expression",
            ExprKind::Constant { value } => match value {
                Value::None => "None",
                Value::Bool(false) => "False",
                Value::Bool(true) => "True",
                Value::Ellipsis => "ellipsis",
                // CATCH-ALL: numbers, strings and bytes.
                _ => "literal",
            },
            ExprKind::Compare { .. } => "comparison",
            ExprKind::IfExp => "conditional expression",
            ExprKind::NamedExpr => "named expression",
            // `_PyPegen_get_expr_name` raises SystemError for Slice; never reached from the
            // expression rules.
            ExprKind::Slice => "slice",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `type_name()` of every node kind against the oracle's `ast.expr` subclasses (in
    /// definition order, as `ast.expr.__subclasses__()` lists them; recorded by
    /// `tests/oracle/expr_cases.py` in `expr.json`). The evaluator only reports the kinds
    /// it rejects; the accepted ones (BoolOp, Compare, Constant, Name, List, Tuple, Set)
    /// and FormattedValue (only inside a rejected JoinedStr) are checked here.
    #[test]
    fn type_names_are_the_oracle_ast_classes() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/engine/expr.json");
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let expected: Vec<&str> =
            doc["ast_expr_classes"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        let leaf = || {
            Arc::new(Expr {
                kind: ExprKind::Name { id: "x".to_owned() },
                lineno: 1,
                col_offset: 0,
                end_lineno: 1,
                end_col_offset: 1,
            })
        };
        let kinds = [
            ExprKind::BoolOp { op: BoolOpKind::And, values: vec![leaf(), leaf()] },
            ExprKind::NamedExpr,
            ExprKind::BinOp { left: leaf(), op: Operator::Add, right: leaf() },
            ExprKind::UnaryOp { op: UnaryOpKind::Not, operand: leaf() },
            ExprKind::Lambda,
            ExprKind::IfExp,
            ExprKind::Dict,
            ExprKind::Set { elts: vec![leaf()] },
            ExprKind::ListComp,
            ExprKind::SetComp,
            ExprKind::DictComp,
            ExprKind::GeneratorExp,
            ExprKind::Await,
            ExprKind::Yield,
            ExprKind::YieldFrom,
            ExprKind::Compare { left: leaf(), ops: vec![CmpOp::Eq], comparators: vec![leaf()] },
            ExprKind::Call { args: vec![], keywords: vec![] },
            ExprKind::FormattedValue,
            ExprKind::JoinedStr,
            ExprKind::Constant { value: Value::None },
            ExprKind::Attribute,
            ExprKind::Subscript { value: leaf(), slice: leaf() },
            ExprKind::Starred { value: leaf() },
            ExprKind::Name { id: "x".to_owned() },
            ExprKind::List { elts: vec![] },
            ExprKind::Tuple { elts: vec![] },
            ExprKind::Slice,
        ];
        let names: Vec<&str> = kinds.iter().map(ExprKind::type_name).collect();
        assert_eq!(names, expected);
    }
}
