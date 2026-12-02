// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The `invalid_*` rules of `Grammar/python.gram` (CPython 3.11.9) reachable from an
//! expression: active only in the parser's second pass, they raise the specialised
//! `SyntaxError` messages. Each returns `None` (with the error set when it raised).

use super::ast::{CmpOp, Comprehension, E, Expr, ExprKind};
use super::parser::{Loc, Parser, alt, gather, loop0, loop1, memo_rule, rule, tmp, Memo};
use super::rules::{
    bitwise_or, disjunction, expression, name_token, soft_keyword_token, star_expressions,
    star_named_expression, star_named_expressions, string_token,
};
use super::rules_more::{
    args, double_starred_kvpair, for_if_clauses, genexp, kwargs, lambda_param, lambda_param_maybe_default,
    lambda_param_no_default, lambda_param_with_default, lambda_slash_no_default, lambda_slash_with_default, lambdef,
    list, positional_arg, starred_expression, tuple,
};
use super::tokenizer::{
    ASYNC, COLON, COLONEQUAL, COMMA, DOUBLESTAR, EQUAL, KW_ELSE, KW_FALSE, KW_FOR, KW_IF, KW_NONE, KW_TRUE, LBRACE,
    LPAR, LSQB, NAME, RBRACE, RPAR, SLASH, STAR,
};

fn loc(e: &Expr) -> Loc {
    Loc::from(e)
}

/// `_PyPegen_get_last_comprehension_item(PyPegen_last_item(b))`.
fn last_comprehension_item(b: &[Comprehension]) -> Option<Loc> {
    let c = b.last()?;
    Some(match c.ifs.last() {
        Some(e) => loc(e),
        None => loc(&c.iter),
    })
}

/// `_PyPegen_check_legacy_stmt`.
fn check_legacy_stmt(e: &Expr) -> bool {
    matches!(&e.kind, ExprKind::Name { id } if id == "print" || id == "exec")
}

/// `_PyPegen_get_invalid_target(e, FOR_TARGETS)` (the only target kind an expression
/// can reach, through `invalid_for_target`).
fn get_invalid_target(e: &E) -> Option<E> {
    match &e.kind {
        ExprKind::List { elts } | ExprKind::Tuple { elts } => elts.iter().find_map(get_invalid_target),
        ExprKind::Starred { value } => get_invalid_target(value),
        ExprKind::Compare { left, ops, .. } => {
            if ops.first() == Some(&CmpOp::In) {
                return get_invalid_target(left);
            }
            None
        }
        ExprKind::Name { .. } | ExprKind::Subscript { .. } | ExprKind::Attribute => None,
        // CATCH-ALL: every other expression is an invalid target.
        _ => Some(e.clone()),
    }
}

/// `RAISE_SYNTAX_ERROR_INVALID_TARGET(FOR_TARGETS, e)`.
fn raise_invalid_target(p: &mut Parser, e: &E) {
    if let Some(t) = get_invalid_target(e) {
        p.raise_loc(loc(&t), &format!("cannot assign to {}", t.expr_name()));
    }
}

const GENEXP_MSG: &str = "Generator expression must be parenthesized";
const EQ_MSG: &str = "invalid syntax. Maybe you meant '==' or ':=' instead of '='?";

/// `invalid_arguments`.
pub(crate) fn invalid_arguments(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, {
                    tmp(p, |p| {
                        gather(p, COMMA, positional_arg)?;
                        p.expect(COMMA)?;
                        kwargs(p)?;
                        Some(Some(()))
                    })?;
                    Some(Some(()))
                });
                alt!(p, mark, {
                    kwargs(p)?;
                    Some(Some(()))
                });
                None
            })?;
            p.expect(COMMA)?;
            let b = p.expect(STAR)?;
            let l = p.token_loc(b);
            p.raise_loc(l, "iterable argument unpacking follows keyword argument unpacking");
            Some(None)
        });
        alt!(p, mark, {
            let a = expression(p)?;
            let b = for_if_clauses(p)?;
            p.expect(COMMA)?;
            let r = rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(args(p).map(|_| ())?)) });
                alt!(p, mark, {
                    expression(p)?;
                    for_if_clauses(p)?;
                    Some(Some(()))
                });
                None
            });
            if p.error_indicator {
                return None;
            }
            let _ = r;
            if let Some(last) = last_comprehension_item(&b) {
                p.raise_range(loc(&a), last, GENEXP_MSG);
            }
            Some(None)
        });
        alt!(p, mark, {
            let a = name_token(p)?;
            let b = p.expect(EQUAL)?;
            expression(p)?;
            for_if_clauses(p)?;
            let bl = p.token_loc(b);
            p.raise_range(loc(&a), bl, EQ_MSG);
            Some(None)
        });
        alt!(p, mark, {
            let a = args(p)?;
            let b = for_if_clauses(p)?;
            // `_PyPegen_nonparen_genexp_in_call`.
            if let ExprKind::Call { args, .. } = &a.kind
                && args.len() > 1
                && let (Some(last_arg), Some(last)) = (args.last(), last_comprehension_item(&b))
            {
                p.raise_range(loc(last_arg), last, GENEXP_MSG);
            }
            Some(None)
        });
        alt!(p, mark, {
            args(p)?;
            p.expect(COMMA)?;
            let a = expression(p)?;
            let b = for_if_clauses(p)?;
            if let Some(last) = last_comprehension_item(&b) {
                p.raise_range(loc(&a), last, GENEXP_MSG);
            }
            Some(None)
        });
        alt!(p, mark, {
            let a = args(p)?;
            p.expect(COMMA)?;
            args(p)?;
            // `_PyPegen_arguments_parsing_error`.
            let unpacking = matches!(&a.kind, ExprKind::Call { keywords, .. } if keywords.iter().any(|k| k.arg.is_none()));
            let msg = if unpacking {
                "positional argument follows keyword argument unpacking"
            } else {
                "positional argument follows keyword argument"
            };
            p.raise_syntax(msg);
            Some(None)
        });
        None
    })
}

/// `invalid_kwarg`.
pub(crate) fn invalid_kwarg(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(p.expect(KW_TRUE)?)) });
                alt!(p, mark, { Some(Some(p.expect(KW_FALSE)?)) });
                alt!(p, mark, { Some(Some(p.expect(KW_NONE)?)) });
                None
            })?;
            let b = p.expect(EQUAL)?;
            let text = String::from_utf8_lossy(p.token_bytes(a)).into_owned();
            let (al, bl) = (p.token_loc(a), p.token_loc(b));
            p.raise_range(al, bl, &format!("cannot assign to {text}"));
            Some(None)
        });
        alt!(p, mark, {
            let a = name_token(p)?;
            let b = p.expect(EQUAL)?;
            expression(p)?;
            for_if_clauses(p)?;
            let bl = p.token_loc(b);
            p.raise_range(loc(&a), bl, EQ_MSG);
            Some(None)
        });
        alt!(p, mark, {
            let not_name_eq = p.la(false, |p| {
                tmp(p, |p| {
                    p.expect(NAME)?;
                    p.expect(EQUAL)?;
                    Some(Some(()))
                })
            });
            if !not_name_eq {
                return None;
            }
            let a = expression(p)?;
            let b = p.expect(EQUAL)?;
            let bl = p.token_loc(b);
            p.raise_range(loc(&a), bl, "expression cannot contain assignment, perhaps you meant \"==\"?");
            Some(None)
        });
        None
    })
}

/// `expression_without_invalid` (invalid rules switched off underneath).
fn expression_without_invalid(p: &mut Parser) -> Option<E> {
    let prev = p.call_invalid_rules;
    p.call_invalid_rules = false;
    let r = rule(p, |p| {
        let mark = p.mark;
        let start = p.start_pos()?;
        alt!(p, mark, {
            disjunction(p)?;
            p.expect(KW_IF)?;
            disjunction(p)?;
            p.expect(KW_ELSE)?;
            expression(p)?;
            Some(Some(p.node(ExprKind::IfExp, start)))
        });
        alt!(p, mark, { Some(Some(disjunction(p)?)) });
        alt!(p, mark, { Some(Some(lambdef(p)?)) });
        None
    });
    p.call_invalid_rules = prev;
    r
}

/// `invalid_legacy_expression`.
pub(crate) fn invalid_legacy_expression(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = name_token(p)?;
            if !p.la_tok(false, LPAR) {
                return None;
            }
            let b = star_expressions(p)?;
            if check_legacy_stmt(&a)
                && let ExprKind::Name { id } = &a.kind
            {
                let msg = format!("Missing parentheses in call to '{id}'. Did you mean {id}(...)?");
                p.raise_range(loc(&a), loc(&b), &msg);
            }
            Some(None)
        });
        None
    })
}

/// `invalid_expression`.
pub(crate) fn invalid_expression(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let ok = p.la(false, |p| {
                rule(p, |p| {
                    let mark = p.mark;
                    alt!(p, mark, {
                        name_token(p)?;
                        string_token(p)?;
                        Some(Some(()))
                    });
                    alt!(p, mark, {
                        soft_keyword_token(p)?;
                        Some(Some(()))
                    });
                    None
                })
            });
            if !ok {
                return None;
            }
            let a = disjunction(p)?;
            let b = expression_without_invalid(p)?;
            let prev_level = p.token(p.mark.saturating_sub(1)).map_or(0, |t| t.level);
            if !check_legacy_stmt(&a) && prev_level != 0 {
                p.raise_range(loc(&a), loc(&b), "invalid syntax. Perhaps you forgot a comma?");
            }
            Some(None)
        });
        alt!(p, mark, {
            let a = disjunction(p)?;
            p.expect(KW_IF)?;
            let b = disjunction(p)?;
            let ok = p.la(false, |p| {
                rule(p, |p| {
                    let mark = p.mark;
                    alt!(p, mark, { Some(Some(p.expect(KW_ELSE)?)) });
                    alt!(p, mark, { Some(Some(p.expect(COLON)?)) });
                    None
                })
            });
            if !ok {
                return None;
            }
            p.raise_range(loc(&a), loc(&b), "expected 'else' after 'if' expression");
            Some(None)
        });
        None
    })
}

/// `!('=' | ':=')` (a lookahead helper rule).
fn not_eq_or_walrus(p: &mut Parser) -> bool {
    p.la(false, |p| {
        rule(p, |p| {
            let mark = p.mark;
            alt!(p, mark, { Some(Some(p.expect(EQUAL)?)) });
            alt!(p, mark, { Some(Some(p.expect(COLONEQUAL)?)) });
            None
        })
    })
}

/// `invalid_named_expression` (memo).
pub(crate) fn invalid_named_expression(p: &mut Parser) -> Option<E> {
    memo_rule(p, Memo::InvalidNamedExpression, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = expression(p)?;
            p.expect(COLONEQUAL)?;
            expression(p)?;
            p.raise_loc(loc(&a), &format!("cannot use assignment expressions with {}", a.expr_name()));
            Some(None)
        });
        alt!(p, mark, {
            let a = name_token(p)?;
            p.expect(EQUAL)?;
            let b = bitwise_or(p)?;
            if !not_eq_or_walrus(p) {
                return None;
            }
            p.raise_range(loc(&a), loc(&b), EQ_MSG);
            Some(None)
        });
        alt!(p, mark, {
            let ok = p.la(false, |p| {
                rule(p, |p| {
                    let mark = p.mark;
                    alt!(p, mark, { Some(Some(list(p).map(|_| ())?)) });
                    alt!(p, mark, { Some(Some(tuple(p).map(|_| ())?)) });
                    alt!(p, mark, { Some(Some(genexp(p).map(|_| ())?)) });
                    alt!(p, mark, { Some(Some(p.expect(KW_TRUE).map(|_| ())?)) });
                    alt!(p, mark, { Some(Some(p.expect(KW_NONE).map(|_| ())?)) });
                    alt!(p, mark, { Some(Some(p.expect(KW_FALSE).map(|_| ())?)) });
                    None
                })
            });
            if !ok {
                return None;
            }
            let a = bitwise_or(p)?;
            p.expect(EQUAL)?;
            bitwise_or(p)?;
            if !not_eq_or_walrus(p) {
                return None;
            }
            p.raise_loc(loc(&a), &format!("cannot assign to {} here. Maybe you meant '==' instead of '='?", a.expr_name()));
            Some(None)
        });
        None
    })
}

/// `invalid_comprehension`.
pub(crate) fn invalid_comprehension(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        let open = |p: &mut Parser, toks: &[u16]| -> Option<usize> {
            rule(p, |p| {
                let mark = p.mark;
                for &t in toks {
                    alt!(p, mark, { Some(Some(p.expect(t)?)) });
                }
                None
            })
        };
        alt!(p, mark, {
            open(p, &[LSQB, LPAR, LBRACE])?;
            let a = starred_expression(p)?;
            for_if_clauses(p)?;
            p.raise_loc(loc(&a), "iterable unpacking cannot be used in comprehension");
            Some(None)
        });
        alt!(p, mark, {
            open(p, &[LSQB, LBRACE])?;
            let a = star_named_expression(p)?;
            p.expect(COMMA)?;
            let b = star_named_expressions(p)?;
            for_if_clauses(p)?;
            if let Some(last) = b.last() {
                p.raise_range(loc(&a), loc(last), "did you forget parentheses around the comprehension target?");
            }
            Some(None)
        });
        alt!(p, mark, {
            open(p, &[LSQB, LBRACE])?;
            let a = star_named_expression(p)?;
            let b = p.expect(COMMA)?;
            for_if_clauses(p)?;
            let bl = p.token_loc(b);
            p.raise_range(loc(&a), bl, "did you forget parentheses around the comprehension target?");
            Some(None)
        });
        None
    })
}

/// `invalid_dict_comprehension`.
pub(crate) fn invalid_dict_comprehension(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            p.expect(LBRACE)?;
            let a = p.expect(DOUBLESTAR)?;
            bitwise_or(p)?;
            for_if_clauses(p)?;
            p.expect(RBRACE)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "dict unpacking cannot be used in dict comprehension");
            Some(None)
        });
        None
    })
}

/// `&(')' | ',')` / `&('}' | ',')` (a lookahead helper rule).
fn la_either(p: &mut Parser, a: u16, b: u16) -> bool {
    p.la(true, |p| {
        rule(p, |p| {
            let mark = p.mark;
            alt!(p, mark, { Some(Some(p.expect(a)?)) });
            alt!(p, mark, { Some(Some(p.expect(b)?)) });
            None
        })
    })
}

/// `invalid_default: '=' &(')' | ',')`.
pub(crate) fn invalid_default(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = p.expect(EQUAL)?;
            if !la_either(p, RPAR, COMMA) {
                return None;
            }
            let al = p.token_loc(a);
            p.raise_loc(al, "expected default value expression");
            Some(None)
        });
        None
    })
}

/// `invalid_lambda_parameters`.
pub(crate) fn invalid_lambda_parameters(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            loop0(p, lambda_param_no_default)?;
            // invalid_lambda_parameters_helper
            rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(lambda_slash_with_default(p)?)) });
                alt!(p, mark, { Some(Some(loop1(p, lambda_param_with_default).map(|_| ())?)) });
                None
            })?;
            let a = lambda_param_no_default(p)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "non-default argument follows default argument");
            Some(None)
        });
        alt!(p, mark, {
            loop0(p, lambda_param_no_default)?;
            let a = p.expect(LPAR)?;
            gather(p, COMMA, lambda_param)?;
            p.opt_tok(COMMA)?;
            let b = p.expect(RPAR)?;
            let (al, bl) = (p.token_loc(a), p.token_loc(b));
            p.raise_range(al, bl, "Lambda expression parameters cannot be parenthesized");
            Some(None)
        });
        alt!(p, mark, {
            let a = p.expect(SLASH)?;
            p.expect(COMMA)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "at least one argument must precede /");
            Some(None)
        });
        let slash_either = |p: &mut Parser| -> Option<()> {
            rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(lambda_slash_no_default(p)?)) });
                alt!(p, mark, { Some(Some(lambda_slash_with_default(p)?)) });
                None
            })
        };
        alt!(p, mark, {
            slash_either(p)?;
            loop0(p, lambda_param_maybe_default)?;
            let a = p.expect(SLASH)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "/ may appear only once");
            Some(None)
        });
        alt!(p, mark, {
            let r = slash_either(p);
            if p.error_indicator {
                return None;
            }
            let _ = r;
            loop0(p, lambda_param_maybe_default)?;
            p.expect(STAR)?;
            rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(p.expect(COMMA).map(|_| ())?)) });
                alt!(p, mark, { Some(Some(lambda_param_no_default(p).map(|_| ())?)) });
                None
            })?;
            loop0(p, lambda_param_maybe_default)?;
            let a = p.expect(SLASH)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "/ must be ahead of *");
            Some(None)
        });
        alt!(p, mark, {
            loop1(p, lambda_param_maybe_default)?;
            p.expect(SLASH)?;
            let a = p.expect(STAR)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "expected comma between / and *");
            Some(None)
        });
        None
    })
}

/// `invalid_lambda_star_etc`.
pub(crate) fn invalid_lambda_star_etc(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            p.expect(STAR)?;
            rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(p.expect(COLON).map(|_| ())?)) });
                alt!(p, mark, {
                    p.expect(COMMA)?;
                    rule(p, |p| {
                        let mark = p.mark;
                        alt!(p, mark, { Some(Some(p.expect(COLON)?)) });
                        alt!(p, mark, { Some(Some(p.expect(DOUBLESTAR)?)) });
                        None
                    })?;
                    Some(Some(()))
                });
                None
            })?;
            p.raise_syntax("named arguments must follow bare *");
            Some(None)
        });
        alt!(p, mark, {
            p.expect(STAR)?;
            lambda_param(p)?;
            let a = p.expect(EQUAL)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "var-positional argument cannot have default value");
            Some(None)
        });
        let no_default_or_comma = |p: &mut Parser| -> Option<()> {
            rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(lambda_param_no_default(p).map(|_| ())?)) });
                alt!(p, mark, { Some(Some(p.expect(COMMA).map(|_| ())?)) });
                None
            })
        };
        alt!(p, mark, {
            p.expect(STAR)?;
            no_default_or_comma(p)?;
            loop0(p, lambda_param_maybe_default)?;
            let a = p.expect(STAR)?;
            no_default_or_comma(p)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "* argument may appear only once");
            Some(None)
        });
        None
    })
}

/// `invalid_lambda_kwds`.
pub(crate) fn invalid_lambda_kwds(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            p.expect(DOUBLESTAR)?;
            lambda_param(p)?;
            let a = p.expect(EQUAL)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "var-keyword argument cannot have default value");
            Some(None)
        });
        alt!(p, mark, {
            p.expect(DOUBLESTAR)?;
            lambda_param(p)?;
            p.expect(COMMA)?;
            let a = lambda_param(p)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "arguments cannot follow var-keyword argument");
            Some(None)
        });
        alt!(p, mark, {
            p.expect(DOUBLESTAR)?;
            lambda_param(p)?;
            p.expect(COMMA)?;
            let a = rule(p, |p| {
                let mark = p.mark;
                alt!(p, mark, { Some(Some(p.expect(STAR)?)) });
                alt!(p, mark, { Some(Some(p.expect(DOUBLESTAR)?)) });
                alt!(p, mark, { Some(Some(p.expect(SLASH)?)) });
                None
            })?;
            let al = p.token_loc(a);
            p.raise_loc(al, "arguments cannot follow var-keyword argument");
            Some(None)
        });
        None
    })
}

/// `invalid_for_target: ASYNC? 'for' star_expressions`.
pub(crate) fn invalid_for_target(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            p.opt_tok(ASYNC)?;
            p.expect(KW_FOR)?;
            let a = star_expressions(p)?;
            raise_invalid_target(p, &a);
            Some(None)
        });
        None
    })
}

/// `invalid_group`.
pub(crate) fn invalid_group(p: &mut Parser) -> Option<E> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            p.expect(LPAR)?;
            let a = starred_expression(p)?;
            p.expect(RPAR)?;
            p.raise_loc(loc(&a), "cannot use starred expression here");
            Some(None)
        });
        alt!(p, mark, {
            p.expect(LPAR)?;
            let a = p.expect(DOUBLESTAR)?;
            expression(p)?;
            p.expect(RPAR)?;
            let al = p.token_loc(a);
            p.raise_loc(al, "cannot use double starred expression here");
            Some(None)
        });
        None
    })
}

const STARRED_VALUE_MSG: &str = "cannot use a starred expression in a dictionary value";
const VALUE_EXPECTED_MSG: &str = "expression expected after dictionary key and ':'";

/// `invalid_double_starred_kvpairs`.
pub(crate) fn invalid_double_starred_kvpairs(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            gather(p, COMMA, double_starred_kvpair)?;
            p.expect(COMMA)?;
            invalid_kvpair(p)?;
            Some(Some(()))
        });
        alt!(p, mark, {
            expression(p)?;
            p.expect(COLON)?;
            let a = p.expect(STAR)?;
            bitwise_or(p)?;
            let al = p.token_loc(a);
            p.raise_from(al, STARRED_VALUE_MSG);
            Some(None)
        });
        alt!(p, mark, {
            expression(p)?;
            let a = p.expect(COLON)?;
            if !la_either(p, RBRACE, COMMA) {
                return None;
            }
            let al = p.token_loc(a);
            p.raise_loc(al, VALUE_EXPECTED_MSG);
            Some(None)
        });
        None
    })
}

/// `invalid_kvpair`.
fn invalid_kvpair(p: &mut Parser) -> Option<()> {
    rule(p, |p| {
        let mark = p.mark;
        alt!(p, mark, {
            let a = expression(p)?;
            if !p.la_tok(false, COLON) {
                return None;
            }
            p.raise_at("SyntaxError", a.lineno, a.end_col_offset.saturating_sub(1), a.end_lineno, -1, "':' expected after dictionary key");
            Some(None)
        });
        alt!(p, mark, {
            expression(p)?;
            p.expect(COLON)?;
            let a = p.expect(STAR)?;
            bitwise_or(p)?;
            let al = p.token_loc(a);
            p.raise_from(al, STARRED_VALUE_MSG);
            Some(None)
        });
        alt!(p, mark, {
            expression(p)?;
            let a = p.expect(COLON)?;
            if !la_either(p, RBRACE, COMMA) {
                return None;
            }
            let al = p.token_loc(a);
            p.raise_loc(al, VALUE_EXPECTED_MSG);
            Some(None)
        });
        None
    })
}
