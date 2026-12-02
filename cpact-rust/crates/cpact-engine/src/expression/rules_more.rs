// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Lambda, literal-display, comprehension, call-argument and assignment-target rules of
//! `Grammar/python.gram` (CPython 3.11.9), as generated in `Parser/parser.c`.

use super::ast::{Comprehension, E, ExprKind, Keyword};
use super::parser::{Memo, Parser, alt, gather, inv, left_rec, loop0, loop1, memo_rule, rule, tmp};
use super::rules::{
    assignment_expression, atom, bitwise_or, call_from_arguments, disjunction, expression, name_token,
    named_expression, slices, star_named_expression, star_named_expressions, string_token,
};
use super::rules_invalid as invalid;
use super::tokenizer::{
    ASYNC, COLON, COLONEQUAL, COMMA, DOT, DOUBLESTAR, EQUAL, KW_FOR, KW_IF, KW_IN, KW_LAMBDA, LBRACE, LPAR, LSQB, NAME,
    RBRACE, RPAR, RSQB, SLASH, STAR,
};

// ------------------------------------------------------------------------ lambda

/// `lambdef: 'lambda' [lambda_params] ':' expression`.
pub(crate) fn lambdef(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(KW_LAMBDA)?;
            let _a = lambda_params(p);
            if p.error_indicator {
                return None;
            }
            p.expect(COLON)?;
            let _b = expression(p)?;
            Some(Some(p.node(ExprKind::Lambda, start)))
        });
        None
    })
}

fn lambda_params(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        inv!(p, mark, invalid::invalid_lambda_parameters);
        alt!(p, mark, { Some(Some(lambda_parameters(p)?)) });
        None
    })
}

fn opt<T>(p: &mut Parser, r: Option<T>) -> Option<Option<T>> {
    if p.error_indicator { None } else { Some(r) }
}

fn lambda_parameters(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            lambda_slash_no_default(p)?;
            loop0(p, lambda_param_no_default)?;
            loop0(p, lambda_param_with_default)?;
            let r = lambda_star_etc(p);
            opt(p, r)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            lambda_slash_with_default(p)?;
            loop0(p, lambda_param_with_default)?;
            let r = lambda_star_etc(p);
            opt(p, r)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            loop1(p, lambda_param_no_default)?;
            loop0(p, lambda_param_with_default)?;
            let r = lambda_star_etc(p);
            opt(p, r)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            loop1(p, lambda_param_with_default)?;
            let r = lambda_star_etc(p);
            opt(p, r)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            lambda_star_etc(p)?;
            Some(Some(()))
        });
        None
    })
}

pub(crate) fn lambda_slash_no_default(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            loop1(p, lambda_param_no_default)?;
            p.expect(SLASH)?;
            p.expect(COMMA)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            loop1(p, lambda_param_no_default)?;
            p.expect(SLASH)?;
            if !p.la_tok(true, COLON) {
                return None;
            }
            Some(Some(()))
        });
        None
    })
}

pub(crate) fn lambda_slash_with_default(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            loop0(p, lambda_param_no_default)?;
            loop1(p, lambda_param_with_default)?;
            p.expect(SLASH)?;
            p.expect(COMMA)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            loop0(p, lambda_param_no_default)?;
            loop1(p, lambda_param_with_default)?;
            p.expect(SLASH)?;
            if !p.la_tok(true, COLON) {
                return None;
            }
            Some(Some(()))
        });
        None
    })
}

fn lambda_star_etc(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        inv!(p, mark, invalid::invalid_lambda_star_etc);
        alt!(p, mark, {
            p.expect(STAR)?;
            lambda_param_no_default(p)?;
            loop0(p, lambda_param_maybe_default)?;
            let r = lambda_kwds(p);
            opt(p, r)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            p.expect(STAR)?;
            p.expect(COMMA)?;
            loop1(p, lambda_param_maybe_default)?;
            let r = lambda_kwds(p);
            opt(p, r)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            lambda_kwds(p)?;
            Some(Some(()))
        });
        None
    })
}

fn lambda_kwds(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        inv!(p, mark, invalid::invalid_lambda_kwds);
        alt!(p, mark, {
            p.expect(DOUBLESTAR)?;
            lambda_param_no_default(p)?;
            Some(Some(()))
        });
        None
    })
}

/// `lambda_param_no_default` (the NAME token index stands for the `arg` node).
pub(crate) fn lambda_param_no_default(p: &mut Parser) -> Option<usize> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = lambda_param(p)?;
            p.expect(COMMA)?;
            Some(Some(a))
        });
        alt!(p, mark, {
            let a = lambda_param(p)?;
            if !p.la_tok(true, COLON) {
                return None;
            }
            Some(Some(a))
        });
        None
    })
}

pub(crate) fn lambda_param_with_default(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            lambda_param(p)?;
            default(p)?;
            p.expect(COMMA)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            lambda_param(p)?;
            default(p)?;
            if !p.la_tok(true, COLON) {
                return None;
            }
            Some(Some(()))
        });
        None
    })
}

pub(crate) fn lambda_param_maybe_default(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            lambda_param(p)?;
            let r = default(p);
            opt(p, r)?;
            p.expect(COMMA)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            lambda_param(p)?;
            let r = default(p);
            opt(p, r)?;
            if !p.la_tok(true, COLON) {
                return None;
            }
            Some(Some(()))
        });
        None
    })
}

/// `lambda_param: NAME` (the token index stands for the `arg` node's location).
pub(crate) fn lambda_param(p: &mut Parser) -> Option<usize> {
    rule(p, |p| {
        let mark = p.mark;
        let _start = p.start_pos()?;
        alt!(p, mark, {
            let t = p.mark;
            name_token(p)?;
            Some(Some(t))
        });
        None
    })
}

/// `default: '=' expression | invalid_default`.
fn default(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            p.expect(EQUAL)?;
            expression(p)?;
            Some(Some(()))
        });
        inv!(p, mark, invalid::invalid_default);
        None
    })
}

// ------------------------------------------------------------------------ literals

/// `strings: STRING+` (memo) with `_PyPegen_concatenate_strings`.
pub(crate) fn strings(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::Strings, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = loop1(p, string_token)?;
            let r = p.concatenate_strings(&a);
            if r.is_none() && p.tok.err.is_some() {
                p.error_indicator = true;
                return None;
            }
            Some(r)
        });
        None
    })
}

/// `list: '[' [star_named_expressions] ']'`.
pub(crate) fn list(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(LSQB)?;
            let a = star_named_expressions(p);
            let a = opt(p, a)?;
            p.expect(RSQB)?;
            Some(Some(p.node(ExprKind::List { elts: a.unwrap_or_default() }, start)))
        });
        None
    })
}

/// `tuple: '(' [star_named_expression ',' [star_named_expressions]] ')'`.
pub(crate) fn tuple(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(LPAR)?;
            let a = tmp(p, |p| {
                let y = star_named_expression(p)?;
                p.expect(COMMA)?;
                let z = star_named_expressions(p);
                let z = opt(p, z)?;
                let mut v = vec![y];
                v.extend(z.unwrap_or_default());
                Some(Some(v))
            });
            let a = opt(p, a)?;
            p.expect(RPAR)?;
            Some(Some(p.node(ExprKind::Tuple { elts: a.unwrap_or_default() }, start)))
        });
        None
    })
}

/// `set: '{' star_named_expressions '}'`.
pub(crate) fn set(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(LBRACE)?;
            let a = star_named_expressions(p)?;
            p.expect(RBRACE)?;
            Some(Some(p.node(ExprKind::Set { elts: a }, start)))
        });
        None
    })
}

/// `dict`.
pub(crate) fn dict(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(LBRACE)?;
            let a = double_starred_kvpairs(p);
            opt(p, a)?;
            p.expect(RBRACE)?;
            Some(Some(p.node(ExprKind::Dict, start)))
        });
        inv!(p, mark, |p: &mut Parser| -> Option<()> {
            p.expect(LBRACE)?;
            invalid::invalid_double_starred_kvpairs(p)?;
            p.expect(RBRACE)?;
            None
        });
        None
    })
}

/// `double_starred_kvpairs: ','.double_starred_kvpair+ [',']`.
fn double_starred_kvpairs(p: &mut Parser) -> Option<Vec<(Option<E>, E)>> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = gather(p, COMMA, double_starred_kvpair)?;
            p.opt_tok(COMMA)?;
            Some(Some(a))
        });
        None
    })
}

/// `double_starred_kvpair: '**' bitwise_or | kvpair`.
pub(crate) fn double_starred_kvpair(p: &mut Parser) -> Option<(Option<E>, E)> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            p.expect(DOUBLESTAR)?;
            let a = bitwise_or(p)?;
            Some(Some((None, a)))
        });
        alt!(p, mark, { Some(Some(kvpair(p)?)) });
        None
    })
}

/// `kvpair: expression ':' expression`.
pub(crate) fn kvpair(p: &mut Parser) -> Option<(Option<E>, E)> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = expression(p)?;
            p.expect(COLON)?;
            let b = expression(p)?;
            Some(Some((Some(a), b)))
        });
        None
    })
}

// ------------------------------------------------------------------------ comprehensions

/// `for_if_clauses: for_if_clause+`.
pub(crate) fn for_if_clauses(p: &mut Parser) -> Option<Vec<Comprehension>> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, { Some(Some(loop1(p, for_if_clause)?)) });
        None
    })
}

/// `for_if_clause` (with the `~` cut after `'in'`).
fn for_if_clause(p: &mut Parser) -> Option<Comprehension> {
    rule(p, |p| {
        let mark = p.mark;
        for is_async in [true, false] {
            if p.error_indicator {
                return None;
            }
            let mut cut = false;
            let r = (|| {
                if is_async {
                    p.expect(ASYNC)?;
                }
                p.expect(KW_FOR)?;
                star_targets(p)?;
                p.expect(KW_IN)?;
                cut = true;
                let b = disjunction(p)?;
                let c = loop0(p, |p| {
                    tmp(p, |p| {
                        p.expect(KW_IF)?;
                        Some(Some(disjunction(p)?))
                    })
                })?;
                Some(Comprehension { iter: b, ifs: c })
            })();
            if let Some(c) = r {
                return Some(c);
            }
            p.mark = mark;
            if cut {
                return None;
            }
        }
        inv!(p, mark, invalid::invalid_for_target);
        None
    })
}

/// `listcomp`.
pub(crate) fn listcomp(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(LSQB)?;
            named_expression(p)?;
            for_if_clauses(p)?;
            p.expect(RSQB)?;
            Some(Some(p.node(ExprKind::ListComp, start)))
        });
        inv!(p, mark, invalid::invalid_comprehension);
        None
    })
}

/// `setcomp`.
pub(crate) fn setcomp(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(LBRACE)?;
            named_expression(p)?;
            for_if_clauses(p)?;
            p.expect(RBRACE)?;
            Some(Some(p.node(ExprKind::SetComp, start)))
        });
        inv!(p, mark, invalid::invalid_comprehension);
        None
    })
}

/// `assignment_expression | expression !':='` (`_tmp_116`, `_tmp_247`, `_tmp_255`).
pub(crate) fn assign_or_expr(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, { Some(Some(assignment_expression(p)?)) });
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

/// `genexp`.
pub(crate) fn genexp(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(LPAR)?;
            assign_or_expr(p)?;
            for_if_clauses(p)?;
            p.expect(RPAR)?;
            Some(Some(p.node(ExprKind::GeneratorExp, start)))
        });
        inv!(p, mark, invalid::invalid_comprehension);
        None
    })
}

/// `dictcomp`.
pub(crate) fn dictcomp(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(LBRACE)?;
            kvpair(p)?;
            for_if_clauses(p)?;
            p.expect(RBRACE)?;
            Some(Some(p.node(ExprKind::DictComp, start)))
        });
        inv!(p, mark, invalid::invalid_dict_comprehension);
        None
    })
}

// ------------------------------------------------------------------------ call arguments

/// `KeywordOrStarred`.
pub(crate) enum KwOrStarred {
    Keyword(Option<String>),
    Starred(E),
}

/// `arguments: args [','] &')' | invalid_arguments` (memo).
pub(crate) fn arguments(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::Arguments, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = args(p)?;
            p.opt_tok(COMMA)?;
            if !p.la_tok(true, RPAR) {
                return None;
            }
            Some(Some(a))
        });
        inv!(p, mark, invalid::invalid_arguments);
        None
    })
}

/// `starred_expression | (assignment_expression | expression !':=') !'='` (`_tmp_234`).
pub(crate) fn positional_arg(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, { Some(Some(starred_expression(p)?)) });
        alt!(p, mark, {
            let a = assign_or_expr(p)?;
            if !p.la_tok(false, EQUAL) {
                return None;
            }
            Some(Some(a))
        });
        None
    })
}

fn call_seqs(a: Vec<E>, b: Option<Vec<KwOrStarred>>) -> ExprKind {
    let mut args = a;
    let mut keywords = Vec::new();
    for k in b.unwrap_or_default() {
        match k {
            KwOrStarred::Starred(e) => args.push(e),
            KwOrStarred::Keyword(arg) => keywords.push(Keyword { arg }),
        }
    }
    ExprKind::Call { args, keywords }
}

/// `args`.
pub(crate) fn args(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let a = gather(p, COMMA, positional_arg)?;
            let b = tmp(p, |p| {
                p.expect(COMMA)?;
                Some(Some(kwargs(p)?))
            });
            let b = opt(p, b)?;
            Some(Some(p.node(call_seqs(a, b), start)))
        });
        alt!(p, mark, {
            let a = kwargs(p)?;
            Some(Some(p.node(call_seqs(Vec::new(), Some(a)), start)))
        });
        None
    })
}

/// `kwargs`.
pub(crate) fn kwargs(p: &mut Parser) -> Option<Vec<KwOrStarred>> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let mut a = gather(p, COMMA, kwarg_or_starred)?;
            p.expect(COMMA)?;
            let b = gather(p, COMMA, kwarg_or_double_starred)?;
            a.extend(b);
            Some(Some(a))
        });
        alt!(p, mark, { Some(Some(gather(p, COMMA, kwarg_or_starred)?)) });
        alt!(p, mark, { Some(Some(gather(p, COMMA, kwarg_or_double_starred)?)) });
        None
    })
}

/// `starred_expression: '*' expression`.
pub(crate) fn starred_expression(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(STAR)?;
            let a = expression(p)?;
            Some(Some(p.node(ExprKind::Starred { value: a }, start)))
        });
        None
    })
}

fn kwarg_or_starred(p: &mut Parser) -> Option<KwOrStarred> {
    rule(p, |p| {
        let mark = p.mark;
        let _start = p.start_pos()?;
        inv!(p, mark, invalid::invalid_kwarg);
        alt!(p, mark, {
            let a = p.expect(NAME)?;
            p.expect(EQUAL)?;
            expression(p)?;
            let arg = super::rules::new_identifier(p.token_bytes(a));
            Some(Some(KwOrStarred::Keyword(Some(arg))))
        });
        alt!(p, mark, { Some(Some(KwOrStarred::Starred(starred_expression(p)?))) });
        None
    })
}

fn kwarg_or_double_starred(p: &mut Parser) -> Option<KwOrStarred> {
    rule(p, |p| {
        let mark = p.mark;
        let _start = p.start_pos()?;
        inv!(p, mark, invalid::invalid_kwarg);
        alt!(p, mark, {
            let a = p.expect(NAME)?;
            p.expect(EQUAL)?;
            expression(p)?;
            let arg = super::rules::new_identifier(p.token_bytes(a));
            Some(Some(KwOrStarred::Keyword(Some(arg))))
        });
        alt!(p, mark, {
            p.expect(DOUBLESTAR)?;
            expression(p)?;
            Some(Some(KwOrStarred::Keyword(None)))
        });
        None
    })
}

// ------------------------------------------------------------------------ targets

/// `star_targets`.
pub(crate) fn star_targets(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            let a = star_target(p)?;
            if !p.la_tok(false, COMMA) {
                return None;
            }
            Some(Some(a))
        });
        alt!(p, mark, {
            let a = star_target(p)?;
            let b = loop0(p, |p| {
                tmp(p, |p| {
                    p.expect(COMMA)?;
                    Some(Some(star_target(p)?))
                })
            })?;
            p.opt_tok(COMMA)?;
            let mut elts = vec![a];
            elts.extend(b);
            Some(Some(p.node(ExprKind::Tuple { elts }, start)))
        });
        None
    })
}

fn star_targets_list_seq(p: &mut Parser) -> Option<Vec<E>> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = gather(p, COMMA, star_target)?;
            p.opt_tok(COMMA)?;
            Some(Some(a))
        });
        None
    })
}

fn star_targets_tuple_seq(p: &mut Parser) -> Option<Vec<E>> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = star_target(p)?;
            let b = loop1(p, |p| {
                tmp(p, |p| {
                    p.expect(COMMA)?;
                    Some(Some(star_target(p)?))
                })
            })?;
            p.opt_tok(COMMA)?;
            let mut v = vec![a];
            v.extend(b);
            Some(Some(v))
        });
        alt!(p, mark, {
            let a = star_target(p)?;
            p.expect(COMMA)?;
            Some(Some(vec![a]))
        });
        None
    })
}

/// `star_target` (memo).
fn star_target(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::StarTarget, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            p.expect(STAR)?;
            let a = tmp(p, |p| {
                if !p.la_tok(false, STAR) {
                    return None;
                }
                Some(Some(star_target(p)?))
            })?;
            Some(Some(p.node(ExprKind::Starred { value: a }, start)))
        });
        alt!(p, mark, { Some(Some(target_with_star_atom(p)?)) });
        None
    })
}

/// `target_with_star_atom` (memo).
fn target_with_star_atom(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::TargetWithStarAtom, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            t_primary(p)?;
            p.expect(DOT)?;
            name_token(p)?;
            if !p.la(false, t_lookahead) {
                return None;
            }
            Some(Some(p.node(ExprKind::Attribute, start)))
        });
        alt!(p, mark, {
            let a = t_primary(p)?;
            p.expect(LSQB)?;
            let b = slices(p)?;
            p.expect(RSQB)?;
            if !p.la(false, t_lookahead) {
                return None;
            }
            Some(Some(p.node(ExprKind::Subscript { value: a, slice: b }, start)))
        });
        alt!(p, mark, { Some(Some(star_atom(p)?)) });
        None
    })
}

/// `star_atom`.
fn star_atom(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, { Some(Some(name_token(p)?)) });
        alt!(p, mark, {
            p.expect(LPAR)?;
            let a = target_with_star_atom(p)?;
            p.expect(RPAR)?;
            Some(Some(a))
        });
        alt!(p, mark, {
            p.expect(LPAR)?;
            let a = star_targets_tuple_seq(p);
            let a = opt(p, a)?;
            p.expect(RPAR)?;
            Some(Some(p.node(ExprKind::Tuple { elts: a.unwrap_or_default() }, start)))
        });
        alt!(p, mark, {
            p.expect(LSQB)?;
            let a = star_targets_list_seq(p);
            let a = opt(p, a)?;
            p.expect(RSQB)?;
            Some(Some(p.node(ExprKind::List { elts: a.unwrap_or_default() }, start)))
        });
        None
    })
}

/// `t_primary` (left-recursive).
fn t_primary(p: &mut Parser) -> Option<E> {
    left_rec(p, Memo::TPrimary, t_primary_raw)
}

fn t_primary_raw(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            t_primary(p)?;
            p.expect(DOT)?;
            name_token(p)?;
            if !p.la(true, t_lookahead) {
                return None;
            }
            Some(Some(p.node(ExprKind::Attribute, start)))
        });
        alt!(p, mark, {
            let a = t_primary(p)?;
            p.expect(LSQB)?;
            let b = slices(p)?;
            p.expect(RSQB)?;
            if !p.la(true, t_lookahead) {
                return None;
            }
            Some(Some(p.node(ExprKind::Subscript { value: a, slice: b }, start)))
        });
        alt!(p, mark, {
            t_primary(p)?;
            let b = genexp(p)?;
            if !p.la(true, t_lookahead) {
                return None;
            }
            Some(Some(p.node(ExprKind::Call { args: vec![b], keywords: Vec::new() }, start)))
        });
        alt!(p, mark, {
            t_primary(p)?;
            p.expect(LPAR)?;
            let b = arguments(p);
            let b = opt(p, b)?;
            p.expect(RPAR)?;
            if !p.la(true, t_lookahead) {
                return None;
            }
            Some(Some(p.node(call_from_arguments(b.as_ref()), start)))
        });
        alt!(p, mark, {
            let a = atom(p)?;
            if !p.la(true, t_lookahead) {
                return None;
            }
            Some(Some(a))
        });
        None
    })
}

/// `t_lookahead: '(' | '[' | '.'`.
fn t_lookahead(p: &mut Parser) -> Option<usize> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, { Some(Some(p.expect(LPAR)?)) });
        alt!(p, mark, { Some(Some(p.expect(LSQB)?)) });
        alt!(p, mark, { Some(Some(p.expect(DOT)?)) });
        None
    })
}
