// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `difflib.SequenceMatcher(None, a, b).ratio()` over code points (CPython 3.11),
//! including the `autojunk` heuristic (popular elements of `b` with 200+ items).
//!
//! Python reference: CPython v3.11.9 `Lib/difflib.py` (`SequenceMatcher.__chain_b`,
//! `find_longest_match`, `get_matching_blocks`, `_calculate_ratio`).

use std::collections::{HashMap, HashSet};

use crate::py_builtins::count_to_float;

struct Matcher<'a> {
    a: &'a [char],
    b: &'a [char],
    b2j: HashMap<char, Vec<usize>>,
    /// `bjunk` is always empty here (`isjunk=None`).
    bjunk: HashSet<char>,
}

impl<'a> Matcher<'a> {
    /// `SequenceMatcher(None, a, b)` with `__chain_b`.
    fn new(a: &'a [char], b: &'a [char]) -> Self {
        let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
        for (i, &elt) in b.iter().enumerate() {
            b2j.entry(elt).or_default().push(i);
        }
        // Purge popular elements that are not junk
        let n = b.len();
        if n >= 200 {
            let ntest = (n / 100).saturating_add(1);
            b2j.retain(|_, idxs| idxs.len() <= ntest);
        }
        Self { a, b, b2j, bjunk: HashSet::new() }
    }

    fn a_at(&self, i: usize) -> Option<char> {
        self.a.get(i).copied()
    }

    fn b_at(&self, j: usize) -> Option<char> {
        self.b.get(j).copied()
    }

    fn isbjunk(&self, c: Option<char>) -> bool {
        c.is_some_and(|c| self.bjunk.contains(&c))
    }

    /// `find_longest_match(alo, ahi, blo, bhi)` → (i, j, k).
    fn find_longest_match(&self, alo: usize, ahi: usize, blo: usize, bhi: usize) -> (usize, usize, usize) {
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0usize);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut newj2len: HashMap<usize, usize> = HashMap::new();
            if let Some(js) = self.a_at(i).and_then(|c| self.b2j.get(&c)) {
                for &j in js {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let prev = j.checked_sub(1).and_then(|p| j2len.get(&p)).copied().unwrap_or(0);
                    let k = prev.saturating_add(1);
                    newj2len.insert(j, k);
                    if k > bestsize {
                        besti = i.saturating_add(1).saturating_sub(k);
                        bestj = j.saturating_add(1).saturating_sub(k);
                        bestsize = k;
                    }
                }
            }
            j2len = newj2len;
        }
        // Extend the best by non-junk elements on each end.
        while besti > alo
            && bestj > blo
            && !self.isbjunk(self.b_at(bestj.saturating_sub(1)))
            && self.a_at(besti.saturating_sub(1)) == self.b_at(bestj.saturating_sub(1))
        {
            besti = besti.saturating_sub(1);
            bestj = bestj.saturating_sub(1);
            bestsize = bestsize.saturating_add(1);
        }
        while besti.saturating_add(bestsize) < ahi
            && bestj.saturating_add(bestsize) < bhi
            && !self.isbjunk(self.b_at(bestj.saturating_add(bestsize)))
            && self.a_at(besti.saturating_add(bestsize)) == self.b_at(bestj.saturating_add(bestsize))
        {
            bestsize = bestsize.saturating_add(1);
        }
        // Suck up matching junk on each side (no junk without `isjunk`, kept for parity).
        while besti > alo
            && bestj > blo
            && self.isbjunk(self.b_at(bestj.saturating_sub(1)))
            && self.a_at(besti.saturating_sub(1)) == self.b_at(bestj.saturating_sub(1))
        {
            besti = besti.saturating_sub(1);
            bestj = bestj.saturating_sub(1);
            bestsize = bestsize.saturating_add(1);
        }
        while besti.saturating_add(bestsize) < ahi
            && bestj.saturating_add(bestsize) < bhi
            && self.isbjunk(self.b_at(bestj.saturating_add(bestsize)))
            && self.a_at(besti.saturating_add(bestsize)) == self.b_at(bestj.saturating_add(bestsize))
        {
            bestsize = bestsize.saturating_add(1);
        }
        (besti, bestj, bestsize)
    }

    /// Sum of the sizes of `get_matching_blocks()`.
    fn matches(&self) -> usize {
        let mut queue = vec![(0usize, self.a.len(), 0usize, self.b.len())];
        let mut total = 0usize;
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.find_longest_match(alo, ahi, blo, bhi);
            if k > 0 {
                total = total.saturating_add(k);
                if alo < i && blo < j {
                    queue.push((alo, i, blo, j));
                }
                if i.saturating_add(k) < ahi && j.saturating_add(k) < bhi {
                    queue.push((i.saturating_add(k), ahi, j.saturating_add(k), bhi));
                }
            }
        }
        total
    }
}

/// `SequenceMatcher(None, a, b).ratio()`.
#[must_use]
pub fn ratio(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let m = Matcher::new(&a, &b).matches();
    let length = a.len().saturating_add(b.len());
    // _calculate_ratio: 2.0 * matches / length if length else 1.0
    if length == 0 { 1.0 } else { 2.0 * count_to_float(m) / count_to_float(length) }
}

#[cfg(test)]
mod tests {
    use super::ratio;

    // Expected values from CPython 3.11 `difflib.SequenceMatcher(None, a, b).ratio()`.
    #[test]
    fn ratios() {
        assert!((ratio("abcd", "bcde") - 0.75).abs() < 1e-12);
        assert!((ratio("", "") - 1.0).abs() < 1e-12);
        assert!((ratio("a", "") - 0.0).abs() < 1e-12);
    }
}
