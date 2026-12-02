// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Code-point sets and CPython's character-class semantics.
//!
//! Every class the emitter writes is an explicit set computed here, so the engine never
//! applies its own case folding or Unicode tables. The IGNORECASE rules reproduce
//! `re._compiler._compile` / `_optimize_charset` (3.11.9) and `_sre`'s `charset()`
//! matching, using the oracle's own `_sre.unicode_tolower` / `unicode_iscased` data and
//! `re._casefix._EXTRA_CASES` (see `tables.rs`).

use super::tables;
use crate::unicode_tables::{RE_DIGIT, RE_SPACE, RE_WORD};

pub(crate) const MAX_CHAR: u32 = 0x10_FFFF;
const SURROGATES: (u32, u32) = (0xD800, 0xDFFF);
/// `_optimize_charset` keeps a 65536-entry charmap; larger codes go to the "tail".
const CHARMAP_LIMIT: u32 = 0x1_0000;

/// A sorted set of disjoint, non-adjacent inclusive code-point ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CharSet {
    ranges: Vec<(u32, u32)>,
}

impl CharSet {
    pub(crate) fn new() -> Self {
        Self { ranges: Vec::new() }
    }

    pub(crate) fn from_ranges<I: IntoIterator<Item = (u32, u32)>>(iter: I) -> Self {
        let mut v: Vec<(u32, u32)> = iter.into_iter().filter(|(a, b)| a <= b).collect();
        v.sort_unstable();
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(v.len());
        for (lo, hi) in v {
            match out.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => {
                    if hi > last.1 {
                        last.1 = hi;
                    }
                }
                _ => out.push((lo, hi)),
            }
        }
        Self { ranges: out }
    }

    pub(crate) fn single(c: u32) -> Self {
        Self { ranges: vec![(c, c)] }
    }

    pub(crate) fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub(crate) fn contains(&self, c: u32) -> bool {
        range_contains(&self.ranges, c)
    }

    pub(crate) fn union(&self, other: &CharSet) -> CharSet {
        CharSet::from_ranges(self.ranges.iter().chain(other.ranges.iter()).copied())
    }

    /// Complement over `0..=0x10FFFF`.
    pub(crate) fn complement(&self) -> CharSet {
        let mut out = Vec::with_capacity(self.ranges.len().saturating_add(1));
        let mut next: u32 = 0;
        let mut open = true;
        for &(lo, hi) in &self.ranges {
            if lo > next {
                out.push((next, lo.saturating_sub(1)));
            }
            if hi >= MAX_CHAR {
                open = false;
                break;
            }
            next = hi.saturating_add(1);
        }
        if open {
            out.push((next, MAX_CHAR));
        }
        CharSet { ranges: out }
    }

    pub(crate) fn difference(&self, other: &CharSet) -> CharSet {
        self.intersect(&other.complement())
    }

    pub(crate) fn intersect(&self, other: &CharSet) -> CharSet {
        let mut out = Vec::new();
        let (mut i, mut j) = (self.ranges.iter().peekable(), other.ranges.iter().peekable());
        while let (Some(&&(a_lo, a_hi)), Some(&&(b_lo, b_hi))) = (i.peek(), j.peek()) {
            let lo = a_lo.max(b_lo);
            let hi = a_hi.min(b_hi);
            if lo <= hi {
                out.push((lo, hi));
            }
            if a_hi < b_hi {
                i.next();
            } else {
                j.next();
            }
        }
        CharSet { ranges: out }
    }

    /// The set without UTF-16 surrogates (a Rust `str` cannot contain them).
    pub(crate) fn without_surrogates(&self) -> CharSet {
        self.difference(&CharSet::single_range(SURROGATES.0, SURROGATES.1))
    }

    pub(crate) fn single_range(lo: u32, hi: u32) -> Self {
        Self::from_ranges([(lo, hi)])
    }

    /// The only member, if the set has exactly one.
    pub(crate) fn as_single(&self) -> Option<u32> {
        match self.ranges.as_slice() {
            [(lo, hi)] if lo == hi => Some(*lo),
            _ => None,
        }
    }
}

pub(crate) fn range_contains(ranges: &[(u32, u32)], c: u32) -> bool {
    ranges
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn map_lookup(table: &[(u32, u32)], c: u32) -> Option<u32> {
    table.binary_search_by_key(&c, |&(k, _)| k).ok().and_then(|i| table.get(i)).map(|&(_, v)| v)
}

/// `_sre.unicode_tolower`.
pub(crate) fn lower_unicode(c: u32) -> u32 {
    map_lookup(tables::LOWER, c).unwrap_or(c)
}

/// `_sre.unicode_iscased`.
pub(crate) fn iscased_unicode(c: u32) -> bool {
    range_contains(tables::CASED, c)
}

/// `_sre.ascii_tolower`.
pub(crate) fn lower_ascii(c: u32) -> u32 {
    if (0x41..=0x5A).contains(&c) { c.saturating_add(0x20) } else { c }
}

/// `_sre.ascii_iscased`.
pub(crate) fn iscased_ascii(c: u32) -> bool {
    (0x41..=0x5A).contains(&c) || (0x61..=0x7A).contains(&c)
}

/// `re._casefix._EXTRA_CASES[c]`.
pub(crate) fn extra_cases(c: u32) -> Option<&'static [u32]> {
    tables::EXTRA_CASES.binary_search_by_key(&c, |&(k, _)| k).ok().and_then(|i| tables::EXTRA_CASES.get(i)).map(|&(_, v)| v)
}

/// `re._parser` categories (`\d \D \s \S \w \W`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Category {
    Digit,
    NotDigit,
    Space,
    NotSpace,
    Word,
    NotWord,
}

const ASCII_DIGIT: &[(u32, u32)] = &[(0x30, 0x39)];
/// `Py_ISSPACE` (`\t\n\v\f\r` and space; not `\x1c`-`\x1f`).
const ASCII_SPACE: &[(u32, u32)] = &[(0x09, 0x0D), (0x20, 0x20)];
const ASCII_WORD: &[(u32, u32)] = &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)];

/// The word set used by `\b`/`\B` (`SRE_UNI_IS_WORD` or `SRE_IS_WORD`).
pub(crate) fn word_set(unicode: bool) -> CharSet {
    CharSet::from_ranges((if unicode { RE_WORD } else { ASCII_WORD }).iter().copied())
}

/// Members of a category (`CH_UNICODE` when `unicode`, else the ASCII `SRE_IS_*`).
pub(crate) fn category_set(cat: Category, unicode: bool) -> CharSet {
    let (table, negate) = match (cat, unicode) {
        (Category::Digit, true) => (RE_DIGIT, false),
        (Category::NotDigit, true) => (RE_DIGIT, true),
        (Category::Space, true) => (RE_SPACE, false),
        (Category::NotSpace, true) => (RE_SPACE, true),
        (Category::Word, true) => (RE_WORD, false),
        (Category::NotWord, true) => (RE_WORD, true),
        (Category::Digit, false) => (ASCII_DIGIT, false),
        (Category::NotDigit, false) => (ASCII_DIGIT, true),
        (Category::Space, false) => (ASCII_SPACE, false),
        (Category::NotSpace, false) => (ASCII_SPACE, true),
        (Category::Word, false) => (ASCII_WORD, false),
        (Category::NotWord, false) => (ASCII_WORD, true),
    };
    let set = CharSet::from_ranges(table.iter().copied());
    if negate { set.complement() } else { set }
}

/// One member of a parsed character set (`IN` argument).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetItem {
    Negate,
    Literal(u32),
    Range(u32, u32),
    Category(Category),
}

/// Case mode derived from the effective flags at a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CaseMode {
    pub(crate) ignore: bool,
    pub(crate) unicode: bool,
}

impl CaseMode {
    fn lower(self, c: u32) -> u32 {
        if self.unicode { lower_unicode(c) } else { lower_ascii(c) }
    }

    fn iscased(self, c: u32) -> bool {
        if self.unicode { iscased_unicode(c) } else { iscased_ascii(c) }
    }

    fn fixes(self, c: u32) -> Option<&'static [u32]> {
        if self.unicode { extra_cases(c) } else { None }
    }

    fn range_has_cased(self, lo: u32, hi: u32) -> bool {
        if self.unicode {
            let r = CharSet::single_range(lo, hi);
            !r.intersect(&CharSet::from_ranges(tables::CASED.iter().copied())).is_empty()
        } else {
            !CharSet::single_range(lo, hi)
                .intersect(&CharSet::from_ranges([(0x41, 0x5A), (0x61, 0x7A)]))
                .is_empty()
        }
    }

    /// `{ch : lower(ch) in q}`.
    fn lower_preimage(self, q: &CharSet) -> CharSet {
        let pairs: Vec<(u32, u32)> = if self.unicode {
            tables::LOWER.to_vec()
        } else {
            (0x41u32..=0x5A).map(|c| (c, c.saturating_add(0x20))).collect()
        };
        let mut remove = Vec::new();
        let mut add = Vec::new();
        for (c, lo) in pairs {
            if q.contains(lo) {
                add.push((c, c));
            } else {
                remove.push((c, c));
            }
        }
        q.difference(&CharSet::from_ranges(remove)).union(&CharSet::from_ranges(add))
    }

    /// The lowered image of `lo..=hi` (`map(fixup, range)`), plus `_EXTRA_CASES`.
    fn lowered_range(self, lo: u32, hi: u32) -> CharSet {
        let pairs: Vec<(u32, u32)> = if self.unicode {
            tables::LOWER.iter().copied().filter(|&(c, _)| c >= lo && c <= hi).collect()
        } else {
            (lo.max(0x41)..=hi.min(0x5A)).map(|c| (c, c.saturating_add(0x20))).collect()
        };
        let moved = CharSet::from_ranges(pairs.iter().map(|&(c, _)| (c, c)));
        let image = CharSet::single_range(lo, hi)
            .difference(&moved)
            .union(&CharSet::from_ranges(pairs.iter().map(|&(_, l)| (l, l))));
        self.with_fixes(image)
    }

    fn with_fixes(self, set: CharSet) -> CharSet {
        if !self.unicode {
            return set;
        }
        let extra: Vec<(u32, u32)> = tables::EXTRA_CASES
            .iter()
            .filter(|(k, _)| set.contains(*k))
            .flat_map(|(_, v)| v.iter().map(|&x| (x, x)))
            .collect();
        if extra.is_empty() { set } else { set.union(&CharSet::from_ranges(extra)) }
    }
}

/// Characters matched by `LITERAL c` under `mode` (`_compile`'s LITERAL branch).
pub(crate) fn literal_set(c: u32, mode: CaseMode) -> CharSet {
    if !mode.ignore || !mode.iscased(c) {
        return CharSet::single(c);
    }
    let lo = mode.lower(c);
    let mut q = CharSet::single(lo);
    if let Some(fixes) = mode.fixes(lo) {
        q = q.union(&CharSet::from_ranges(fixes.iter().map(|&x| (x, x))));
    }
    mode.lower_preimage(&q)
}

/// Characters matched by an `IN` set under `mode` (`_optimize_charset` + `charset()`).
pub(crate) fn in_set(items: &[SetItem], mode: CaseMode) -> CharSet {
    let negate = items.iter().any(|i| matches!(i, SetItem::Negate));
    let unicode_categories = mode.unicode;
    if !mode.ignore {
        let mut parts = Vec::new();
        for item in items {
            match *item {
                SetItem::Negate => {}
                SetItem::Literal(c) => parts.push((c, c)),
                SetItem::Range(a, b) => parts.push((a, b)),
                SetItem::Category(cat) => parts.extend(category_set(cat, unicode_categories).ranges().iter().copied()),
            }
        }
        let set = CharSet::from_ranges(parts);
        return if negate { set.complement() } else { set };
    }
    // charmap (lowered BMP codes) and tail (categories, non-BMP members).
    let mut charmap = CharSet::new();
    let mut tail = CharSet::new();
    let mut hascased = false;
    for item in items {
        match *item {
            SetItem::Negate => {}
            SetItem::Literal(av) => {
                let lo = mode.lower(av);
                if lo < CHARMAP_LIMIT {
                    charmap = charmap.union(&mode.with_fixes(CharSet::single(lo)));
                    if !hascased && mode.iscased(av) {
                        hascased = true;
                    }
                } else {
                    // IndexError path: the original code goes to the tail.
                    hascased = true;
                    tail = tail.union(&CharSet::single(av));
                }
            }
            SetItem::Range(a, b) => {
                if b < CHARMAP_LIMIT {
                    charmap = charmap.union(&mode.lowered_range(a, b));
                    if !hascased {
                        hascased = mode.range_has_cased(a, b);
                    }
                } else {
                    // BMP part processed, then IndexError: RANGE_UNI_IGNORE in the tail,
                    // which matches lowered ch when ch or upper(ch) is in the range.
                    if a < CHARMAP_LIMIT {
                        charmap = charmap.union(&mode.lowered_range(a, CHARMAP_LIMIT.saturating_sub(1)));
                    }
                    hascased = true;
                    let uppers: Vec<(u32, u32)> =
                        tables::UPPER.iter().filter(|&&(_, u)| u >= a && u <= b).map(|&(c, _)| (c, c)).collect();
                    tail = tail.union(&CharSet::single_range(a, b)).union(&CharSet::from_ranges(uppers));
                }
            }
            SetItem::Category(cat) => tail = tail.union(&category_set(cat, unicode_categories)),
        }
    }
    let q = charmap.union(&tail);
    let set = if hascased { mode.lower_preimage(&q) } else { q };
    if negate { set.complement() } else { set }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complement_roundtrip() {
        let s = CharSet::from_ranges([(0, 5), (10, 10), (0x10FFFF, 0x10FFFF)]);
        assert_eq!(s.complement().ranges(), &[(6, 9), (11, 0x10FFFE)]);
        assert_eq!(s.complement().complement(), s);
        assert_eq!(CharSet::new().complement().ranges(), &[(0, MAX_CHAR)]);
    }

    #[test]
    fn turkish_i_group() {
        let m = CaseMode { ignore: true, unicode: true };
        let s = literal_set(u32::from('i'), m);
        assert_eq!(s, CharSet::from_ranges([(0x49, 0x49), (0x69, 0x69), (0x130, 0x131)]));
    }
}
