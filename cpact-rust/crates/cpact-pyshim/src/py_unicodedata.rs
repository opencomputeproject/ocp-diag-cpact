// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 `unicodedata` as CPACT's ports need it, from data generated off the
//! oracle (`tools/oracle/gen_unicodedata_tables.py`, Unicode 14.0.0):
//!
//! * [`normalize_nfkc`]: `unicodedata.normalize("NFKC", s)`, which CPython's tokenizer
//!   applies to every non-ASCII identifier (PEP 3131, `_PyPegen_new_identifier`);
//! * [`lookup_name`]: the `\N{...}` name lookup of string literals (and of `re`'s
//!   `\N{...}` through `unicodedata.lookup`): names, name aliases, Hangul syllables and
//!   CJK unified ideographs, ASCII case-insensitive; named sequences are not characters;
//! * [`name`]: `unicodedata.name(c, None)`.
//!
//! Python reference: CPython v3.11.9 `Modules/unicodedata.c` (`nfd_nfkd`, `nfc_nfkc`,
//! `_getcode`, `find_syllable`, `is_unified_ideograph`, `_getucname`).

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::unicodedata_tables as t;

const SBASE: u32 = 0xAC00;
const LBASE: u32 = 0x1100;
const VBASE: u32 = 0x1161;
const TBASE: u32 = 0x11A7;
const LCOUNT: u32 = 19;
const VCOUNT: u32 = 21;
const TCOUNT: u32 = 28;
const NCOUNT: u32 = VCOUNT * TCOUNT;
const SCOUNT: u32 = LCOUNT * NCOUNT;

/// `unicodedata.combining(c)`.
#[must_use]
pub fn combining(c: char) -> u8 {
    let cp = u32::from(c);
    let at = t::COMBINING.partition_point(|&(_, hi, _)| hi < cp);
    match t::COMBINING.get(at) {
        Some(&(lo, _, k)) if lo <= cp => k,
        _ => 0,
    }
}

/// `nfd_nfkd(.., k=1)` for one character, appended to `out`.
fn decompose_into(c: char, out: &mut Vec<char>) {
    let cp = u32::from(c);
    if let Some(s) = cp.checked_sub(SBASE).filter(|s| *s < SCOUNT) {
        // Hangul decomposition (algorithmic).
        let l = LBASE.saturating_add(s / NCOUNT);
        let v = VBASE.saturating_add((s % NCOUNT) / TCOUNT);
        let tt = s % TCOUNT;
        out.extend(char::from_u32(l));
        out.extend(char::from_u32(v));
        if tt != 0 {
            out.extend(char::from_u32(TBASE.saturating_add(tt)));
        }
        return;
    }
    if let Ok(i) = t::NFKD_INDEX.binary_search_by_key(&cp, |&(k, _, _)| k)
        && let Some(&(_, start, len)) = t::NFKD_INDEX.get(i)
        && let Ok(start) = usize::try_from(start)
        && let Some(chars) = t::NFKD_POOL.get(start..start.saturating_add(usize::from(len)))
    {
        out.extend_from_slice(chars);
        return;
    }
    out.push(c);
}

/// `nfd_nfkd(self, input, k=1)`: full compatibility decomposition, then the canonical
/// ordering (CPython sorts each run of non-starters by combining class, stably).
fn nfkd_chars(s: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        decompose_into(c, &mut out);
    }
    let mut i = 0;
    while i < out.len() {
        if out.get(i).copied().map_or(0, combining) == 0 {
            i = i.saturating_add(1);
            continue;
        }
        let start = i;
        while i < out.len() && out.get(i).copied().map_or(0, combining) != 0 {
            i = i.saturating_add(1);
        }
        if let Some(run) = out.get_mut(start..i) {
            run.sort_by_key(|&c| combining(c));
        }
    }
    out
}

fn compose_pair(first: char, second: char) -> Option<char> {
    let key = (u32::from(first), u32::from(second));
    let i = t::COMPOSE.binary_search_by_key(&key, |&(a, b, _)| (a, b)).ok()?;
    t::COMPOSE.get(i).and_then(|&(_, _, r)| char::from_u32(r))
}

fn is_nfc_first(c: char) -> bool {
    let cp = u32::from(c);
    let at = t::COMPOSE.partition_point(|&(a, _, _)| a < cp);
    t::COMPOSE.get(at).is_some_and(|&(a, _, _)| a == cp)
}

fn is_nfc_last(c: char) -> bool {
    static LAST: OnceLock<Vec<u32>> = OnceLock::new();
    let last = LAST.get_or_init(|| {
        let mut v: Vec<u32> = t::COMPOSE.iter().map(|&(_, b, _)| b).collect();
        v.sort_unstable();
        v.dedup();
        v
    });
    last.binary_search(&u32::from(c)).is_ok()
}

/// `nfc_nfkc(self, input, k=1)`: CPython's composition loop over the decomposed text
/// (Hangul `L V [T]` first; then each composable starter absorbs the following
/// unblocked characters it composes with, which are skipped later).
fn compose(input: &[char]) -> String {
    let len = input.len();
    let at = |i: usize| input.get(i).copied();
    let mut out = String::with_capacity(len);
    let mut skipped: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i < len {
        if let Some(pos) = skipped.iter().position(|&s| s == i) {
            skipped.swap_remove(pos);
            i = i.saturating_add(1);
            continue;
        }
        let Some(code) = at(i) else { break };
        let cp = u32::from(code);
        // Hangul Composition. We don't need to check for <LV,T> pairs, since we always
        // have decomposed data.
        if let Some(l_index) = cp.checked_sub(LBASE).filter(|l| *l < LCOUNT)
            && let Some(v_index) =
                at(i.saturating_add(1)).and_then(|v| u32::from(v).checked_sub(VBASE)).filter(|v| *v < VCOUNT)
        {
            let mut s = SBASE.saturating_add((l_index.saturating_mul(VCOUNT).saturating_add(v_index)).saturating_mul(TCOUNT));
            i = i.saturating_add(2);
            if let Some(tc) = at(i).map(u32::from)
                && TBASE < tc
                && tc < TBASE.saturating_add(TCOUNT)
            {
                s = s.saturating_add(tc.saturating_sub(TBASE));
                i = i.saturating_add(1);
            }
            out.extend(char::from_u32(s));
            continue;
        }
        if !is_nfc_first(code) {
            out.push(code);
            i = i.saturating_add(1);
            continue;
        }
        // Find next unblocked character.
        let mut current = code;
        let mut i1 = i.saturating_add(1);
        let mut comb = 0u8;
        while let Some(code1) = at(i1) {
            let comb1 = combining(code1);
            if comb != 0 {
                if comb1 == 0 {
                    break;
                }
                if comb >= comb1 {
                    // Character is blocked.
                    i1 = i1.saturating_add(1);
                    continue;
                }
            }
            let composed = if is_nfc_last(code1) { compose_pair(current, code1) } else { None };
            let Some(composed) = composed else {
                // not_combinable
                if comb1 == 0 {
                    break;
                }
                comb = comb1;
                i1 = i1.saturating_add(1);
                continue;
            };
            current = composed;
            skipped.push(i1);
            i1 = i1.saturating_add(1);
            if !is_nfc_first(current) {
                break;
            }
        }
        out.push(current);
        i = i.saturating_add(1);
    }
    out
}

/// `unicodedata.normalize("NFKC", s)`.
///
/// CPython first returns the input unchanged when the quick check says it is already
/// NFKC; the full algorithm gives the same string then, so it always runs here.
#[must_use]
pub fn normalize_nfkc(s: &str) -> String {
    if s.is_ascii() {
        return s.to_owned();
    }
    compose(&nfkd_chars(s))
}

/// The word-coded name table (`unicode_names.bin`).
static NAMES_BIN: &[u8] = include_bytes!("unicode_names.bin");

/// Every non-algorithmic name, decoded once on first use.
struct Names {
    by_code: Vec<(u32, String)>,
    by_name: HashMap<String, u32>,
}

fn read_u8(data: &[u8], pos: &mut usize) -> Option<u8> {
    let b = data.get(*pos).copied()?;
    *pos = pos.checked_add(1)?;
    Some(b)
}

fn decode_names() -> Option<Names> {
    let data = NAMES_BIN;
    let count = u32::from_le_bytes(data.get(..4)?.try_into().ok()?);
    let mut pos = 4usize;
    let mut words: Vec<&str> = Vec::with_capacity(usize::try_from(count).ok()?);
    for _ in 0..count {
        let rest = data.get(pos..)?;
        let end = rest.iter().position(|&b| b == 0)?;
        words.push(std::str::from_utf8(rest.get(..end)?).ok()?);
        pos = pos.checked_add(end)?.checked_add(1)?;
    }
    let mut by_code = Vec::with_capacity(t::NAMED_COUNT);
    let mut cp = 0u32;
    while pos < data.len() {
        let mut delta = 0u32;
        let mut shift = 0u32;
        loop {
            let b = read_u8(data, &mut pos)?;
            delta |= u32::from(b & 0x7F).checked_shl(shift)?;
            if b & 0x80 == 0 {
                break;
            }
            shift = shift.checked_add(7)?;
        }
        cp = cp.checked_add(delta)?;
        let ntok = read_u8(data, &mut pos)?;
        let mut name = String::new();
        let mut prev_word = false;
        for _ in 0..ntok {
            let b = read_u8(data, &mut pos)?;
            let tok = if b < 0x80 { usize::from(b) } else { (usize::from(b & 0x7F) << 8) | usize::from(read_u8(data, &mut pos)?) };
            match tok {
                0 => {
                    name.push('-');
                    prev_word = false;
                }
                1 => {
                    name.push(' ');
                    prev_word = false;
                }
                k => {
                    if prev_word {
                        name.push(' ');
                    }
                    name.push_str(words.get(k.checked_sub(2)?)?);
                    prev_word = true;
                }
            }
        }
        by_code.push((cp, name));
    }
    let mut by_name = HashMap::with_capacity(by_code.len().saturating_add(t::ALIASES.len()));
    for (code, name) in &by_code {
        by_name.insert(name.clone(), *code);
    }
    for &(alias, code) in t::ALIASES {
        by_name.entry(alias.to_owned()).or_insert(code);
    }
    Some(Names { by_code, by_name })
}

fn names() -> &'static Names {
    static NAMES: OnceLock<Names> = OnceLock::new();
    NAMES.get_or_init(|| decode_names().unwrap_or_else(|| Names { by_code: Vec::new(), by_name: HashMap::new() }))
}

fn is_unified_ideograph(cp: u32) -> bool {
    t::UNIFIED_IDEOGRAPHS.iter().any(|&(lo, hi)| lo <= cp && cp <= hi)
}

/// `unicodedata.name(c, None)` (no name: `None`).
#[must_use]
pub fn name(c: char) -> Option<String> {
    let cp = u32::from(c);
    if let Some(s) = cp.checked_sub(SBASE).filter(|s| *s < SCOUNT) {
        let l = t::HANGUL_L.get(usize::try_from(s / NCOUNT).ok()?)?;
        let v = t::HANGUL_V.get(usize::try_from((s % NCOUNT) / TCOUNT).ok()?)?;
        let tt = t::HANGUL_T.get(usize::try_from(s % TCOUNT).ok()?)?;
        return Some(format!("HANGUL SYLLABLE {l}{v}{tt}"));
    }
    if is_unified_ideograph(cp) {
        return Some(format!("CJK UNIFIED IDEOGRAPH-{cp:X}"));
    }
    let table = &names().by_code;
    let i = table.binary_search_by_key(&cp, |(k, _)| *k).ok()?;
    table.get(i).map(|(_, n)| n.clone())
}

/// `find_syllable`: the longest jamo short name of `column` that `s` starts with
/// (case-sensitive `strncmp`); `(length, index)`, `(0, None)` when none matches.
fn find_syllable(s: &[u8], column: &[&str]) -> (usize, Option<usize>) {
    let mut len: Option<usize> = None;
    let mut pos = None;
    for (i, name) in column.iter().enumerate() {
        let len1 = name.len();
        if len.is_some_and(|l| len1 <= l) {
            continue;
        }
        if s.starts_with(name.as_bytes()) {
            len = Some(len1);
            pos = Some(i);
        }
    }
    (len.unwrap_or(0), pos)
}

/// `_getcode(NULL, name, namelen, &code, with_named_seq=0)`: the character `\N{name}`
/// denotes in a string literal (`None`: CPython's `unknown Unicode character name`).
/// Names and aliases compare ASCII case-insensitively (`Py_TOUPPER`); the algorithmic
/// `HANGUL SYLLABLE ` / `CJK UNIFIED IDEOGRAPH-` forms are case-sensitive (`strncmp`,
/// upper-case jamo short names and hex digits).
#[must_use]
pub fn lookup_name(name: &str) -> Option<char> {
    let bytes = name.as_bytes();
    // Check for hangul syllables (`strncmp`: case-sensitive prefix).
    if bytes.starts_with(b"HANGUL SYLLABLE ") {
        let mut pos = 16usize;
        let rest = |p: usize| bytes.get(p..).unwrap_or_default();
        let (len, l) = find_syllable(rest(pos), t::HANGUL_L);
        pos = pos.saturating_add(len);
        let (len, v) = find_syllable(rest(pos), t::HANGUL_V);
        pos = pos.saturating_add(len);
        let (len, tt) = find_syllable(rest(pos), t::HANGUL_T);
        pos = pos.saturating_add(len);
        let (Some(l), Some(v), Some(tt)) = (l, v, tt) else { return None };
        if pos != bytes.len() {
            return None;
        }
        let (l, v, tt) = (u32::try_from(l).ok()?, u32::try_from(v).ok()?, u32::try_from(tt).ok()?);
        return char::from_u32(SBASE.checked_add((l.checked_mul(VCOUNT)?.checked_add(v)?).checked_mul(TCOUNT)?.checked_add(tt)?)?);
    }
    // Check for unified ideographs (`strncmp`: case-sensitive prefix).
    if let Some(hex) = bytes.strip_prefix(b"CJK UNIFIED IDEOGRAPH-") {
        if hex.len() != 4 && hex.len() != 5 {
            return None;
        }
        let mut v = 0u32;
        for &b in hex {
            let d = match b {
                b'0'..=b'9' => b.wrapping_sub(b'0'),
                b'A'..=b'F' => b.wrapping_sub(b'A').wrapping_add(10),
                _ => return None,
            };
            v = v.checked_mul(16)?.checked_add(u32::from(d))?;
        }
        if !is_unified_ideograph(v) {
            return None;
        }
        return char::from_u32(v);
    }
    let upper = name.to_ascii_uppercase();
    names().by_name.get(&upper).copied().and_then(char::from_u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nfkc_samples() {
        assert_eq!(normalize_nfkc("\u{ff45}\u{ff52}\u{ff52}"), "err");
        assert_eq!(normalize_nfkc("\u{fb01}"), "fi");
        assert_eq!(normalize_nfkc("e\u{301}"), "\u{e9}");
        assert_eq!(normalize_nfkc("\u{212b}"), "\u{c5}");
        assert_eq!(normalize_nfkc("\u{1100}\u{1161}\u{11a8}"), "\u{ac01}");
        assert_eq!(normalize_nfkc("\u{2075}"), "5");
    }

    #[test]
    fn names_samples() {
        assert_eq!(lookup_name("EURO SIGN"), Some('\u{20ac}'));
        assert_eq!(lookup_name("euro sign"), Some('\u{20ac}'));
        assert_eq!(lookup_name("LF"), Some('\n'));
        assert_eq!(lookup_name("HANGUL SYLLABLE GAG"), Some('\u{ac01}'));
        assert_eq!(lookup_name("hangul syllable GAG"), None);
        assert_eq!(lookup_name("CJK UNIFIED IDEOGRAPH-4E00"), Some('\u{4e00}'));
        assert_eq!(lookup_name("CJK UNIFIED IDEOGRAPH-4e00"), None);
        assert_eq!(lookup_name("NOPE"), None);
        assert_eq!(name('\u{20ac}').as_deref(), Some("EURO SIGN"));
        assert_eq!(name('\u{ac01}').as_deref(), Some("HANGUL SYLLABLE GAG"));
        assert_eq!(names().by_code.len(), t::NAMED_COUNT);
    }
}
