// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python `str` predicates and methods whose Unicode behaviour differs from Rust's.
//!
//! Rust's `char::is_whitespace`/`str::trim`/`str::lines` use Unicode `White_Space` and
//! only `\n`/`\r\n`; Python's `str.isspace`, `strip`, `split` and `splitlines` also treat
//! `\x1c`-`\x1f` as whitespace and split lines on `\v`, `\f`, `\x1c`-`\x1e`, `\x85`,
//! `\u2028`, `\u2029`. These helpers use tables generated from the oracle interpreter.

use crate::unicode_tables;

fn in_table(table: &[(u32, u32)], c: char) -> bool {
    let cp = u32::from(c);
    table
        .binary_search_by(|&(lo, hi)| {
            if hi < cp {
                std::cmp::Ordering::Less
            } else if lo > cp {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// `c.isspace()`.
#[must_use]
pub fn is_space(c: char) -> bool {
    in_table(unicode_tables::IS_SPACE, c)
}

/// `c.isprintable()`.
#[must_use]
pub fn is_printable(c: char) -> bool {
    in_table(unicode_tables::IS_PRINTABLE, c)
}

/// `c.isalnum()`.
#[must_use]
pub fn is_alnum(c: char) -> bool {
    in_table(unicode_tables::IS_ALNUM, c)
}

/// `c.isdecimal()`.
#[must_use]
pub fn is_decimal(c: char) -> bool {
    in_table(unicode_tables::IS_DECIMAL, c)
}

/// Whether `c` ends a line for `str.splitlines()`.
#[must_use]
pub fn is_line_break(c: char) -> bool {
    in_table(unicode_tables::LINE_BREAK, c)
}

/// `c.isidentifier()`: `_PyUnicode_IsXidStart(c) || c == '_'` (the first character of
/// an identifier, PEP 3131).
#[must_use]
pub fn is_xid_start(c: char) -> bool {
    in_table(unicode_tables::XID_START, c)
}

/// `_PyUnicode_IsXidContinue(c)` (a non-first character of an identifier).
#[must_use]
pub fn is_xid_continue(c: char) -> bool {
    in_table(unicode_tables::XID_CONTINUE, c)
}

/// `s.strip()` (no argument).
#[must_use]
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `s.lstrip()` (no argument).
#[must_use]
pub fn lstrip(s: &str) -> &str {
    s.trim_start_matches(is_space)
}

/// `s.rstrip()` (no argument).
#[must_use]
pub fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// `s.strip(chars)`.
#[must_use]
pub fn strip_chars<'a>(s: &'a str, chars: &str) -> &'a str {
    s.trim_matches(|c| chars.contains(c))
}

/// `s.split()` (no separator): runs of whitespace separate, no empty strings.
#[must_use]
pub fn split_whitespace(s: &str) -> Vec<&str> {
    s.split(is_space).filter(|p| !p.is_empty()).collect()
}

/// `s.split(sep, maxsplit)` for a non-empty separator (`maxsplit < 0` means no limit).
/// An empty `sep` is a `ValueError` in Python; it returns `None` here.
#[must_use]
pub fn split<'a>(s: &'a str, sep: &str, maxsplit: i64) -> Option<Vec<&'a str>> {
    if sep.is_empty() {
        return None;
    }
    Some(match usize::try_from(maxsplit) {
        Ok(n) => s.splitn(n.saturating_add(1), sep).collect(),
        Err(_) => s.split(sep).collect(),
    })
}

/// `s.splitlines(keepends)`.
#[must_use]
pub fn splitlines(s: &str, keepends: bool) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut iter = s.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if !is_line_break(c) {
            continue;
        }
        let mut end = i.saturating_add(c.len_utf8());
        if c == '\r' && iter.peek().is_some_and(|&(_, n)| n == '\n') {
            iter.next();
            end = end.saturating_add(1);
        }
        let line = if keepends { s.get(start..end) } else { s.get(start..i) };
        out.push(line.unwrap_or_default());
        start = end;
    }
    if start < s.len() {
        out.push(s.get(start..).unwrap_or_default());
    }
    out
}

/// `len(s)`: Python counts code points, not bytes.
#[must_use]
pub fn len(s: &str) -> usize {
    s.chars().count()
}

fn case_lookup(single: &[(u32, u32)], multi: &'static [(u32, &'static str)], c: char) -> CaseMapping {
    let cp = u32::from(c);
    if let Ok(i) = single.binary_search_by_key(&cp, |&(k, _)| k)
        && let Some(&(_, to)) = single.get(i)
        && let Some(m) = char::from_u32(to)
    {
        return CaseMapping::One(m);
    }
    if let Ok(i) = multi.binary_search_by_key(&cp, |&(k, _)| k)
        && let Some(&(_, to)) = multi.get(i)
    {
        return CaseMapping::Many(to);
    }
    CaseMapping::One(c)
}

/// One character's full case mapping.
enum CaseMapping {
    One(char),
    Many(&'static str),
}

impl CaseMapping {
    fn push_to(self, out: &mut String) {
        match self {
            Self::One(c) => out.push(c),
            Self::Many(s) => out.push_str(s),
        }
    }
}

/// CPython `handle_capital_sigma`: whether the U+03A3 at `i` is in the Final_Sigma
/// context (`\p{cased}\p{case-ignorable}* Σ !(\p{case-ignorable}* \p{cased})`).
fn final_sigma(chars: &[char], i: usize) -> bool {
    let is_ignorable = |c: char| in_table(unicode_tables::CASE_IGNORABLE, c);
    let is_cased = |c: char| in_table(unicode_tables::CASED_NOT_IGNORABLE, c);
    let before = chars.get(..i).unwrap_or_default();
    let Some(&prev) = before.iter().rev().find(|&&c| !is_ignorable(c)) else {
        return false;
    };
    if !is_cased(prev) {
        return false;
    }
    let after = chars.get(i.saturating_add(1)..).unwrap_or_default();
    after.iter().find(|&&c| !is_ignorable(c)).is_none_or(|&next| !is_cased(next))
}

/// `s.lower()` (CPython 3.11 `do_lower`: full case mappings of Unicode 14.0.0, incl.
/// `'\u0130'` → `'i\u0307'`, and Final_Sigma for U+03A3), independent of Rust's
/// (newer) Unicode tables.
#[must_use]
pub fn lower(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    if !s.contains('\u{3a3}') {
        for c in s.chars() {
            case_lookup(unicode_tables::LOWER_SINGLE, unicode_tables::LOWER_MULTI, c).push_to(&mut out);
        }
        return out;
    }
    let chars: Vec<char> = s.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c == '\u{3a3}' {
            // Python reference: CPython v3.11.9 Objects/unicodeobject.c (`lower_ucs4`).
            out.push(if final_sigma(&chars, i) { '\u{3c2}' } else { '\u{3c3}' });
        } else {
            case_lookup(unicode_tables::LOWER_SINGLE, unicode_tables::LOWER_MULTI, c).push_to(&mut out);
        }
    }
    out
}

/// `s.upper()` (CPython 3.11 `do_upper`: full case mappings of Unicode 14.0.0, e.g.
/// `'ß'` → `'SS'`, `'\ufb03'` → `'FFI'`).
#[must_use]
pub fn upper(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        case_lookup(unicode_tables::UPPER_SINGLE, unicode_tables::UPPER_MULTI, c).push_to(&mut out);
    }
    out
}

/// `s[:n]` for `n >= 0` (code points; clamps like Python).
#[must_use]
pub fn prefix(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((byte, _)) => s.get(..byte).unwrap_or(s),
        None => s,
    }
}

/// `s.center(width)` (fill `' '`; CPython `pad()`: the extra space goes left when
/// `marg & width & 1`).
#[must_use]
pub fn center(s: &str, width: usize) -> String {
    let len = len(s);
    if len >= width {
        return s.to_owned();
    }
    let marg = width.saturating_sub(len);
    let left = (marg / 2).saturating_add(marg & width & 1);
    let right = marg.saturating_sub(left);
    format!("{}{s}{}", " ".repeat(left), " ".repeat(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn center_matches_cpython() {
        assert_eq!(center("SCHEMA VALIDATION REPORT", 80).len(), 80);
        assert_eq!(center("ab", 5), "  ab ");
        assert_eq!(center("abc", 6), " abc  ");
        assert_eq!(center("a", 4), " a  ");
        assert_eq!(center("abcdef", 3), "abcdef");
    }

    #[test]
    fn whitespace_matches_python() {
        assert!(is_space('\x1c') && is_space('\u{85}') && is_space('\u{3000}'));
        assert!(!is_space('\u{200b}'));
        assert_eq!(strip("\x1f a \u{a0}"), "a");
        assert_eq!(split_whitespace(" a\x1eb  c "), vec!["a", "b", "c"]);
    }

    #[test]
    fn identifier_chars_match_python() {
        // Oracle: c.isidentifier(), ("a" + c).isidentifier().
        for c in ['_', 'a', '\u{e9}', '\u{ff21}', '\u{fb01}', '\u{212b}', '\u{2b0}', '\u{2118}'] {
            assert!(is_xid_start(c) && is_xid_continue(c), "{c:?}");
        }
        for c in ['\u{661}', '\u{300}', '1', '\u{b7}'] {
            assert!(!is_xid_start(c) && is_xid_continue(c), "{c:?}");
        }
        for c in ['\u{20ac}', '\u{b2}', '\u{2074}', '$', '\u{309b}'] {
            assert!(!is_xid_start(c) && !is_xid_continue(c), "{c:?}");
        }
    }

    #[test]
    fn splitlines_matches_python() {
        assert_eq!(splitlines("a\r\nb\rc\x0bd\u{2028}e\n", false), vec!["a", "b", "c", "d", "e"]);
        assert_eq!(splitlines("a\r\nb", true), vec!["a\r\n", "b"]);
        assert_eq!(splitlines("", false), Vec::<&str>::new());
        assert_eq!(splitlines("\n", false), vec![""]);
    }

    #[test]
    fn split_and_prefix() {
        assert_eq!(split("a,b,c", ",", 1), Some(vec!["a", "b,c"]));
        assert_eq!(split("a,b", ",", -1), Some(vec!["a", "b"]));
        assert_eq!(split("a", "", -1), None);
        assert_eq!(prefix("h\u{e9}llo", 2), "h\u{e9}");
        assert_eq!(prefix("ab", 10), "ab");
        assert_eq!(len("h\u{e9}"), 2);
    }
}
