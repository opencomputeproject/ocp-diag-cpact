// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Expression rules of `Grammar/python.gram` (CPython 3.11.9), from `eval` down to
//! `atom`, as generated in `Parser/parser.c`.

use std::sync::Arc;

use super::ast::{BoolOpKind, CmpOp, E, ExprKind, Operator, UnaryOpKind};
use super::parser::{Memo, Parser, alt, inv, left_rec, loop0, loop1, memo_rule, rule, tmp};
use super::rules_invalid as invalid;
use super::rules_more::{
    arguments, dict, dictcomp, genexp, lambdef, list, listcomp, set, setcomp, starred_expression, strings, tuple,
};
use super::tokenizer::{
    AMPER, AT, AWAIT, CIRCUMFLEX, COLON, COLONEQUAL, COMMA, DOT, DOUBLESLASH, DOUBLESTAR, ELLIPSIS, ENDMARKER, EQEQUAL,
    GREATER, GREATEREQUAL, KW_AND, KW_ELSE, KW_FALSE, KW_IF, KW_IN, KW_IS, KW_NONE, KW_NOT, KW_OR, KW_TRUE, KW_YIELD,
    KW_FROM, LBRACE, LEFTSHIFT, LESS, LESSEQUAL, LPAR, LSQB, MINUS, NAME, NEWLINE, NOTEQUAL, NUMBER, PERCENT, PLUS,
    RIGHTSHIFT, RPAR, RSQB, SLASH, STAR, STRING, TILDE, VBAR,
};
use super::value::Value;

// ------------------------------------------------------------------------ tokens

/// `_PyPegen_new_identifier`: a non-ASCII identifier is NFKC-normalised (PEP 3131), so
/// `ｅｒｒ` names `err`.
pub(crate) fn new_identifier(bytes: &[u8]) -> String {
    let id = String::from_utf8_lossy(bytes);
    if id.is_ascii() { id.into_owned() } else { cpact_pyshim::py_unicodedata::normalize_nfkc(&id) }
}

/// `_PyPegen_name_token`.
pub(crate) fn name_token(p: &mut Parser) -> Option<E> {
    let t = p.expect(NAME)?;
    let id = new_identifier(p.token_bytes(t));
    Some(p.node_at(ExprKind::Name { id }, t))
}

/// `_PyPegen_number_token` (`parsenumber`).
pub(crate) fn number_token(p: &mut Parser) -> Option<E> {
    let t = p.expect(NUMBER)?;
    let raw = String::from_utf8_lossy(p.token_bytes(t)).into_owned();
    let value = parse_number(&raw);
    Some(p.node_at(ExprKind::Constant { value }, t))
}

/// `parsenumber`: `int` (any base), `float` or imaginary `complex`.
pub(crate) fn parse_number(raw: &str) -> Value {
    use super::bigint::BigInt;
    let s: String = raw.chars().filter(|&c| c != '_').collect();
    let lower = s.to_ascii_lowercase();
    if let Some(digits) = lower.strip_prefix("0x") {
        return Value::int(BigInt::parse_radix(digits, 16));
    }
    if let Some(digits) = lower.strip_prefix("0o") {
        return Value::int(BigInt::parse_radix(digits, 8));
    }
    if let Some(digits) = lower.strip_prefix("0b") {
        return Value::int(BigInt::parse_radix(digits, 2));
    }
    if lower.bytes().all(|b| b.is_ascii_digit()) {
        return Value::int(BigInt::parse_radix(&lower, 10));
    }
    if let Some(imag) = lower.strip_suffix('j') {
        let f = imag.parse::<f64>().unwrap_or(f64::NAN);
        return Value::Complex(Arc::new((0.0, f)));
    }
    Value::float(lower.parse::<f64>().unwrap_or(f64::NAN))
}

/// `_PyPegen_string_token`.
pub(crate) fn string_token(p: &mut Parser) -> Option<usize> {
    p.expect(STRING)
}

/// `_PyPegen_soft_keyword_token`: `strncmp(keyword, token, len(token)) == 0`, i.e. the
/// token is a prefix of `_`, `case` or `match` (CPython 3.11).
pub(crate) fn soft_keyword_token(p: &mut Parser) -> Option<E> {
    let t = p.expect(NAME)?;
    let text = p.token_bytes(t).to_vec();
    for kw in [&b"_"[..], b"case", b"match"] {
        if kw.starts_with(&text) {
            let id = String::from_utf8_lossy(&text).into_owned();
            return Some(p.node_at(ExprKind::Name { id }, t));
        }
    }
    None
}

// ------------------------------------------------------------------------ start rules

/// `eval: expressions NEWLINE* ENDMARKER`.
pub(crate) fn eval(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = expressions(p)?;
            loop0(p, |p| p.expect(NEWLINE))?;
            p.expect(ENDMARKER)?;
            Some(Some(a))
        });
        None
    })
}

/// `fstring: star_expressions`.
pub(crate) fn fstring(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, { Some(Some(star_expressions(p)?)) });
        None
    })
}

fn insert_front(a: E, b: Vec<E>) -> Vec<E> {
    let mut v = Vec::with_capacity(b.len().saturating_add(1));
    v.push(a);
    v.extend(b);
    v
}

/// `expressions`.
pub(crate) fn expressions(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let a = expression(p)?;
            let b = loop1(p, |p| tmp(p, |p| {
                p.expect(COMMA)?;
                Some(Some(expression(p)?))
            }))?;
            p.opt_tok(COMMA)?;
            Some(Some(p.node(ExprKind::Tuple { elts: insert_front(a, b) }, start)))
        });
        alt!(p, mark, {
            let a = expression(p)?;
            p.expect(COMMA)?;
            Some(Some(p.node(ExprKind::Tuple { elts: vec![a] }, start)))
        });
        alt!(p, mark, { Some(Some(expression(p)?)) });
        None
    })
}

/// `expression` (memo).
pub(crate) fn expression(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::Expression, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        inv!(p, mark, invalid::invalid_expression);
        inv!(p, mark, invalid::invalid_legacy_expression);
        alt!(p, mark, {
            let _a = disjunction(p)?;
            p.expect(KW_IF)?;
            let _b = disjunction(p)?;
            p.expect(KW_ELSE)?;
            let _c = expression(p)?;
            Some(Some(p.node(ExprKind::IfExp, start)))
        });
        alt!(p, mark, { Some(Some(disjunction(p)?)) });
        alt!(p, mark, { Some(Some(lambdef(p)?)) });
        None
    })
}

/// `yield_expr`.
pub(crate) fn yield_expr(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(KW_YIELD)?;
            p.expect(KW_FROM)?;
            let _a = expression(p)?;
            Some(Some(p.node(ExprKind::YieldFrom, start)))
        });
        alt!(p, mark, {
            p.expect(KW_YIELD)?;
            let _a = star_expressions(p);
            if p.error_indicator {
                return None;
            }
            Some(Some(p.node(ExprKind::Yield, start)))
        });
        None
    })
}

/// `star_expressions`.
pub(crate) fn star_expressions(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let a = star_expression(p)?;
            let b = loop1(p, |p| tmp(p, |p| {
                p.expect(COMMA)?;
                Some(Some(star_expression(p)?))
            }))?;
            p.opt_tok(COMMA)?;
            Some(Some(p.node(ExprKind::Tuple { elts: insert_front(a, b) }, start)))
        });
        alt!(p, mark, {
            let a = star_expression(p)?;
            p.expect(COMMA)?;
            Some(Some(p.node(ExprKind::Tuple { elts: vec![a] }, start)))
        });
        alt!(p, mark, { Some(Some(star_expression(p)?)) });
        None
    })
}

/// `star_expression` (memo).
pub(crate) fn star_expression(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::StarExpression, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(STAR)?;
            let a = bitwise_or(p)?;
            Some(Some(p.node(ExprKind::Starred { value: a }, start)))
        });
        alt!(p, mark, { Some(Some(expression(p)?)) });
        None
    })
}

/// `star_named_expressions: ','.star_named_expression+ [',']`.
pub(crate) fn star_named_expressions(p: &mut Parser) -> Option<Vec<E>> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = super::parser::gather(p, COMMA, star_named_expression)?;
            p.opt_tok(COMMA)?;
            Some(Some(a))
        });
        None
    })
}

/// `star_named_expression`.
pub(crate) fn star_named_expression(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(STAR)?;
            let a = bitwise_or(p)?;
            Some(Some(p.node(ExprKind::Starred { value: a }, start)))
        });
        alt!(p, mark, { Some(Some(named_expression(p)?)) });
        None
    })
}

/// `assignment_expression: NAME ':=' ~ expression` (a single alternative: the cut
/// changes nothing).
pub(crate) fn assignment_expression(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let _a = name_token(p)?;
            p.expect(COLONEQUAL)?;
            let _b = expression(p)?;
            Some(Some(p.node(ExprKind::NamedExpr, start)))
        });
        None
    })
}

/// `named_expression`.
pub(crate) fn named_expression(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let _start = p.start_pos()?;
        alt!(p, mark, { Some(Some(assignment_expression(p)?)) });
        inv!(p, mark, invalid::invalid_named_expression);
        alt!(p, mark, {
            let a = expression(p)?;
            if !p.la_tok(false, COLONEQUAL) {
                return None;
            }
            Some(Some(a))
        });
        None
    })
}

/// `disjunction` (memo).
pub(crate) fn disjunction(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::Disjunction, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let a = conjunction(p)?;
            let b = loop1(p, |p| tmp(p, |p| {
                p.expect(KW_OR)?;
                Some(Some(conjunction(p)?))
            }))?;
            Some(Some(p.node(ExprKind::BoolOp { op: BoolOpKind::Or, values: insert_front(a, b) }, start)))
        });
        alt!(p, mark, { Some(Some(conjunction(p)?)) });
        None
    })
}

/// `conjunction` (memo).
pub(crate) fn conjunction(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::Conjunction, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let a = inversion(p)?;
            let b = loop1(p, |p| tmp(p, |p| {
                p.expect(KW_AND)?;
                Some(Some(inversion(p)?))
            }))?;
            Some(Some(p.node(ExprKind::BoolOp { op: BoolOpKind::And, values: insert_front(a, b) }, start)))
        });
        alt!(p, mark, { Some(Some(inversion(p)?)) });
        None
    })
}

/// `inversion` (memo).
pub(crate) fn inversion(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::Inversion, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(KW_NOT)?;
            let a = inversion(p)?;
            Some(Some(p.node(ExprKind::UnaryOp { op: UnaryOpKind::Not, operand: a }, start)))
        });
        alt!(p, mark, { Some(Some(comparison(p)?)) });
        None
    })
}

/// `comparison`.
pub(crate) fn comparison(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let a = bitwise_or(p)?;
            let b = loop1(p, compare_op_bitwise_or_pair)?;
            let (ops, comparators): (Vec<CmpOp>, Vec<E>) = b.into_iter().unzip();
            Some(Some(p.node(ExprKind::Compare { left: a, ops, comparators }, start)))
        });
        alt!(p, mark, { Some(Some(bitwise_or(p)?)) });
        None
    })
}

fn cmp_pair(p: &mut Parser, op: CmpOp, toks: &[u16]) -> Option<(CmpOp, E)> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            for &t in toks {
                p.expect(t)?;
            }
            let a = bitwise_or(p)?;
            Some(Some((op, a)))
        });
        None
    })
}

/// `noteq_bitwise_or: (tok='!=' { _PyPegen_check_barry_as_flufl(p, tok) ? NULL : tok }) bitwise_or`.
fn noteq_bitwise_or(p: &mut Parser) -> Option<(CmpOp, E)> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            tmp(p, |p| {
                let t = p.expect(NOTEQUAL)?;
                Some((p.token_bytes(t) == b"!=").then_some(t))
            })?;
            let a = bitwise_or(p)?;
            Some(Some((CmpOp::NotEq, a)))
        });
        None
    })
}

/// `compare_op_bitwise_or_pair`.
fn compare_op_bitwise_or_pair(p: &mut Parser) -> Option<(CmpOp, E)> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, { Some(Some(cmp_pair(p, CmpOp::Eq, &[EQEQUAL])?)) });
        alt!(p, mark, { Some(Some(noteq_bitwise_or(p)?)) });
        alt!(p, mark, { Some(Some(cmp_pair(p, CmpOp::LtE, &[LESSEQUAL])?)) });
        alt!(p, mark, { Some(Some(cmp_pair(p, CmpOp::Lt, &[LESS])?)) });
        alt!(p, mark, { Some(Some(cmp_pair(p, CmpOp::GtE, &[GREATEREQUAL])?)) });
        alt!(p, mark, { Some(Some(cmp_pair(p, CmpOp::Gt, &[GREATER])?)) });
        alt!(p, mark, { Some(Some(cmp_pair(p, CmpOp::NotIn, &[KW_NOT, KW_IN])?)) });
        alt!(p, mark, { Some(Some(cmp_pair(p, CmpOp::In, &[KW_IN])?)) });
        alt!(p, mark, { Some(Some(cmp_pair(p, CmpOp::IsNot, &[KW_IS, KW_NOT])?)) });
        alt!(p, mark, { Some(Some(cmp_pair(p, CmpOp::Is, &[KW_IS])?)) });
        None
    })
}

/// A left-recursive binary-operator rule body: `self op next | ...` then `next`.
fn binop_raw(
    p: &mut Parser,
    this: fn(&mut Parser) -> Option<E>,
    ops: &[(u16, Operator)],
    next: fn(&mut Parser) -> Option<E>,
) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        for &(tok, op) in ops {
            alt!(p, mark, {
                let a = this(p)?;
                p.expect(tok)?;
                let b = next(p)?;
                Some(Some(p.node(ExprKind::BinOp { left: a, op, right: b }, start)))
            });
        }
        alt!(p, mark, { Some(Some(next(p)?)) });
        None
    })
}

pub(crate) fn bitwise_or(p: &mut Parser) -> Option<E> {
    left_rec(p, Memo::BitwiseOr, |p| binop_raw(p, bitwise_or, &[(VBAR, Operator::BitOr)], bitwise_xor))
}

fn bitwise_xor(p: &mut Parser) -> Option<E> {
    left_rec(p, Memo::BitwiseXor, |p| binop_raw(p, bitwise_xor, &[(CIRCUMFLEX, Operator::BitXor)], bitwise_and))
}

fn bitwise_and(p: &mut Parser) -> Option<E> {
    left_rec(p, Memo::BitwiseAnd, |p| binop_raw(p, bitwise_and, &[(AMPER, Operator::BitAnd)], shift_expr))
}

fn shift_expr(p: &mut Parser) -> Option<E> {
    left_rec(p, Memo::ShiftExpr, |p| {
        binop_raw(p, shift_expr, &[(LEFTSHIFT, Operator::LShift), (RIGHTSHIFT, Operator::RShift)], sum)
    })
}

fn sum(p: &mut Parser) -> Option<E> {
    left_rec(p, Memo::Sum, |p| binop_raw(p, sum, &[(PLUS, Operator::Add), (MINUS, Operator::Sub)], term))
}

fn term(p: &mut Parser) -> Option<E> {
    left_rec(p, Memo::Term, |p| {
        binop_raw(
            p,
            term,
            &[
                (STAR, Operator::Mult),
                (SLASH, Operator::Div),
                (DOUBLESLASH, Operator::FloorDiv),
                (PERCENT, Operator::Mod),
                (AT, Operator::MatMult),
            ],
            factor,
        )
    })
}

/// `factor` (memo).
pub(crate) fn factor(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::Factor, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        for (tok, op) in [(PLUS, UnaryOpKind::UAdd), (MINUS, UnaryOpKind::USub), (TILDE, UnaryOpKind::Invert)] {
            alt!(p, mark, {
                p.expect(tok)?;
                let a = factor(p)?;
                Some(Some(p.node(ExprKind::UnaryOp { op, operand: a }, start)))
            });
        }
        alt!(p, mark, { Some(Some(power(p)?)) });
        None
    })
}

/// `power`.
fn power(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let a = await_primary(p)?;
            p.expect(DOUBLESTAR)?;
            let b = factor(p)?;
            Some(Some(p.node(ExprKind::BinOp { left: a, op: Operator::Pow, right: b }, start)))
        });
        alt!(p, mark, { Some(Some(await_primary(p)?)) });
        None
    })
}

/// `await_primary` (memo).
fn await_primary(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::AwaitPrimary, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(AWAIT)?;
            let _a = primary(p)?;
            Some(Some(p.node(ExprKind::Await, start)))
        });
        alt!(p, mark, { Some(Some(primary(p)?)) });
        None
    })
}

/// `primary` (left-recursive).
pub(crate) fn primary(p: &mut Parser) -> Option<E> {
    left_rec(p, Memo::Primary, primary_raw)
}

fn primary_raw(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let _a = primary(p)?;
            p.expect(DOT)?;
            let _b = name_token(p)?;
            Some(Some(p.node(ExprKind::Attribute, start)))
        });
        alt!(p, mark, {
            let _a = primary(p)?;
            let b = genexp(p)?;
            Some(Some(p.node(ExprKind::Call { args: vec![b], keywords: Vec::new() }, start)))
        });
        alt!(p, mark, {
            let _a = primary(p)?;
            p.expect(LPAR)?;
            let b = arguments(p);
            if p.error_indicator {
                return None;
            }
            p.expect(RPAR)?;
            Some(Some(p.node(call_from_arguments(b.as_ref()), start)))
        });
        alt!(p, mark, {
            let a = primary(p)?;
            p.expect(LSQB)?;
            let b = slices(p)?;
            p.expect(RSQB)?;
            Some(Some(p.node(ExprKind::Subscript { value: a, slice: b }, start)))
        });
        alt!(p, mark, { Some(Some(atom(p)?)) });
        None
    })
}

/// `_PyAST_Call(a, b->args, b->keywords)` for `primary '(' [arguments] ')'`.
pub(crate) fn call_from_arguments(b: Option<&E>) -> ExprKind {
    match b.map(|b| &b.kind) {
        Some(ExprKind::Call { args, keywords }) => ExprKind::Call {
            args: args.clone(),
            keywords: keywords.iter().map(|k| super::ast::Keyword { arg: k.arg.clone() }).collect(),
        },
        // CATCH-ALL: no arguments.
        _ => ExprKind::Call { args: Vec::new(), keywords: Vec::new() },
    }
}

/// `slices`.
pub(crate) fn slices(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let a = slice(p)?;
            if !p.la_tok(false, COMMA) {
                return None;
            }
            Some(Some(a))
        });
        alt!(p, mark, {
            let a = super::parser::gather(p, COMMA, |p| {
                rule(p, |p| {
                    let mark = p.mark;
                    alt!(p, mark, { Some(Some(slice(p)?)) });
                    alt!(p, mark, { Some(Some(starred_expression(p)?)) });
                    None
                })
            })?;
            p.opt_tok(COMMA)?;
            Some(Some(p.node(ExprKind::Tuple { elts: a }, start)))
        });
        None
    })
}

/// `slice`.
fn slice(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let _a = expression(p);
            if p.error_indicator {
                return None;
            }
            p.expect(COLON)?;
            let _b = expression(p);
            if p.error_indicator {
                return None;
            }
            let _c = tmp(p, |p| {
                p.expect(COLON)?;
                let d = expression(p);
                if p.error_indicator {
                    return None;
                }
                Some(d)
            });
            if p.error_indicator {
                return None;
            }
            Some(Some(p.node(ExprKind::Slice, start)))
        });
        alt!(p, mark, { Some(Some(named_expression(p)?)) });
        None
    })
}

/// `atom`.
pub(crate) fn atom(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let _start = p.start_pos()?;
        alt!(p, mark, { Some(Some(name_token(p)?)) });
        for (tok, value) in [(KW_TRUE, Value::Bool(true)), (KW_FALSE, Value::Bool(false)), (KW_NONE, Value::None)] {
            alt!(p, mark, {
                let t = p.expect(tok)?;
                Some(Some(p.node_at(ExprKind::Constant { value }, t)))
            });
        }
        alt!(p, mark, {
            if !p.la(true, string_token) {
                return None;
            }
            Some(Some(strings(p)?))
        });
        alt!(p, mark, { Some(Some(number_token(p)?)) });
        alt!(p, mark, {
            if !p.la_tok(true, LPAR) {
                return None;
            }
            let r = rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(tuple(p)?)) });
                alt!(p, mark, { Some(Some(group(p)?)) });
                alt!(p, mark, { Some(Some(genexp(p)?)) });
                None
            })?;
            Some(Some(r))
        });
        alt!(p, mark, {
            if !p.la_tok(true, LSQB) {
                return None;
            }
            let r = rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(list(p)?)) });
                alt!(p, mark, { Some(Some(listcomp(p)?)) });
                None
            })?;
            Some(Some(r))
        });
        alt!(p, mark, {
            if !p.la_tok(true, LBRACE) {
                return None;
            }
            let r = rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(dict(p)?)) });
                alt!(p, mark, { Some(Some(set(p)?)) });
                alt!(p, mark, { Some(Some(dictcomp(p)?)) });
                alt!(p, mark, { Some(Some(setcomp(p)?)) });
                None
            })?;
            Some(Some(r))
        });
        alt!(p, mark, {
            let t = p.expect(ELLIPSIS)?;
            Some(Some(p.node_at(ExprKind::Constant { value: Value::Ellipsis }, t)))
        });
        None
    })
}

/// `group`.
pub(crate) fn group(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            p.expect(LPAR)?;
            let a = rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(yield_expr(p)?)) });
                alt!(p, mark, { Some(Some(named_expression(p)?)) });
                None
            })?;
            p.expect(RPAR)?;
            Some(Some(a))
        });
        inv!(p, mark, invalid::invalid_group);
        None
    })
}
