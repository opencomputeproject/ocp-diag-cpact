// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 `list.sort` (`Objects/listobject.c` `listsort`: count_run, binary
//! insertion sort, powersort merge policy, galloping merges), ported so that a
//! comparison that raises (`TypeError`) is met at exactly the point Python meets it.
//! The sort works on indices; `lt(i, j)` is Python's `items[i] < items[j]`.
//!
//! Python reference: CPython v3.11.9 `Objects/listobject.c` (`list_sort_impl`).
//! Used by `cpact_pylibs::jsonschema` (`sorted(errors, key=...)`, `uniqueItems`).

const MIN_GALLOP: usize = 7;

#[derive(Clone, Copy)]
struct Run {
    base: usize,
    len: usize,
    power: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arr {
    Keys,
    Tmp,
}

struct Sorter<'f, E> {
    keys: Vec<usize>,
    tmp: Vec<usize>,
    pending: Vec<Run>,
    min_gallop: usize,
    listlen: usize,
    lt: &'f mut dyn FnMut(usize, usize) -> Result<bool, E>,
}

/// CPython 3.11 `list.sort()` over `n` items given `lt(i, j)` (`items[i] < items[j]`):
/// the sorted order as a permutation of `0..n`, performing the same comparisons in the
/// same order, so a comparison that raises is met exactly where Python meets it.
/// `sorted(xs, key=k)` is this with `lt` comparing `k(xs[i]) < k(xs[j])`.
///
/// # Errors
/// The first `Err` from `lt` aborts the sort and is returned.
pub fn py_list_sort<E>(n: usize, lt: &mut dyn FnMut(usize, usize) -> Result<bool, E>) -> Result<Vec<usize>, E> {
    let mut s = Sorter { keys: (0..n).collect(), tmp: Vec::new(), pending: Vec::new(), min_gallop: MIN_GALLOP, listlen: n, lt };
    s.listsort()?;
    Ok(s.keys)
}

fn compute_minrun(mut n: usize) -> usize {
    let mut r = 0;
    while n >= 64 {
        r |= n & 1;
        n >>= 1;
    }
    n.saturating_add(r)
}

#[expect(
    clippy::arithmetic_side_effects,
    reason = "index arithmetic of CPython's listsort: every offset stays within 0..=len (listsort invariants), len <= isize::MAX"
)]
impl<E> Sorter<'_, E> {
    fn get(&self, arr: Arr, i: usize) -> usize {
        let v = match arr {
            Arr::Keys => &self.keys,
            Arr::Tmp => &self.tmp,
        };
        // Invariant: in bounds (CPython asserts the same); 0 is never used otherwise.
        v.get(i).copied().unwrap_or(0)
    }

    fn set(&mut self, i: usize, value: usize) {
        if let Some(slot) = self.keys.get_mut(i) {
            *slot = value;
        }
    }

    fn islt(&mut self, a: usize, b: usize) -> Result<bool, E> {
        (self.lt)(a, b)
    }

    fn listsort(&mut self) -> Result<(), E> {
        let n = self.listlen;
        if n < 2 {
            return Ok(());
        }
        let minrun = compute_minrun(n);
        let mut lo = 0;
        let mut nremaining = n;
        loop {
            let (mut run, descending) = self.count_run(lo, lo + nremaining)?;
            if descending && let Some(slice) = self.keys.get_mut(lo..lo + run) {
                slice.reverse();
            }
            if run < minrun {
                let force = if nremaining <= minrun { nremaining } else { minrun };
                self.binarysort(lo, lo + force, lo + run)?;
                run = force;
            }
            self.found_new_run(run)?;
            self.pending.push(Run { base: lo, len: run, power: 0 });
            lo += run;
            nremaining -= run;
            if nremaining == 0 {
                break;
            }
        }
        self.merge_force_collapse()
    }

    /// Length of the run starting at `lo` (strictly descending runs are reported so
    /// the caller reverses them).
    fn count_run(&mut self, lo: usize, hi: usize) -> Result<(usize, bool), E> {
        let mut lo = lo + 1;
        if lo == hi {
            return Ok((1, false));
        }
        let mut n = 2;
        let (a, b) = (self.get(Arr::Keys, lo), self.get(Arr::Keys, lo - 1));
        if self.islt(a, b)? {
            lo += 1;
            while lo < hi {
                let (a, b) = (self.get(Arr::Keys, lo), self.get(Arr::Keys, lo - 1));
                if !self.islt(a, b)? {
                    break;
                }
                lo += 1;
                n += 1;
            }
            Ok((n, true))
        } else {
            lo += 1;
            while lo < hi {
                let (a, b) = (self.get(Arr::Keys, lo), self.get(Arr::Keys, lo - 1));
                if self.islt(a, b)? {
                    break;
                }
                lo += 1;
                n += 1;
            }
            Ok((n, false))
        }
    }

    fn binarysort(&mut self, lo: usize, hi: usize, start: usize) -> Result<(), E> {
        let mut start = start;
        if lo == start {
            start += 1;
        }
        while start < hi {
            let mut l = lo;
            let mut r = start;
            let pivot = self.get(Arr::Keys, r);
            loop {
                let p = l + ((r - l) >> 1);
                let pv = self.get(Arr::Keys, p);
                if self.islt(pivot, pv)? {
                    r = p;
                } else {
                    l = p + 1;
                }
                if l >= r {
                    break;
                }
            }
            let mut p = start;
            while p > l {
                let v = self.get(Arr::Keys, p - 1);
                self.set(p, v);
                p -= 1;
            }
            self.set(l, pivot);
            start += 1;
        }
        Ok(())
    }

    fn powerloop(s1: usize, n1: usize, n2: usize, n: usize) -> u32 {
        let mut result = 0;
        let mut a = 2 * s1 + n1;
        let mut b = a + n1 + n2;
        loop {
            result += 1;
            if a >= n {
                a -= n;
                b -= n;
            } else if b >= n {
                break;
            }
            a <<= 1;
            b <<= 1;
        }
        result
    }

    fn found_new_run(&mut self, n2: usize) -> Result<(), E> {
        if let Some(top) = self.pending.last().copied() {
            let power = Self::powerloop(top.base, top.len, n2, self.listlen);
            while self.pending.len() > 1 && self.pending.get(self.pending.len() - 2).is_some_and(|r| r.power > power) {
                self.merge_at(self.pending.len() - 2)?;
            }
            if let Some(top) = self.pending.last_mut() {
                top.power = power;
            }
        }
        Ok(())
    }

    fn merge_force_collapse(&mut self) -> Result<(), E> {
        while self.pending.len() > 1 {
            let mut n = self.pending.len() - 2;
            if n > 0 {
                let before = self.pending.get(n - 1).map_or(0, |r| r.len);
                let after = self.pending.get(n + 1).map_or(0, |r| r.len);
                if before < after {
                    n -= 1;
                }
            }
            self.merge_at(n)?;
        }
        Ok(())
    }

    fn merge_at(&mut self, i: usize) -> Result<(), E> {
        let (Some(a), Some(b)) = (self.pending.get(i).copied(), self.pending.get(i + 1).copied()) else {
            return Ok(());
        };
        if let Some(r) = self.pending.get_mut(i) {
            r.len = a.len + b.len;
        }
        self.pending.remove(i + 1);

        let (mut ssa, mut na, ssb, mut nb) = (a.base, a.len, b.base, b.len);
        let key = self.get(Arr::Keys, ssb);
        let k = self.gallop_right(key, Arr::Keys, ssa, na, 0)?;
        ssa += k;
        na -= k;
        if na == 0 {
            return Ok(());
        }
        let key = self.get(Arr::Keys, ssa + na - 1);
        nb = self.gallop_left(key, Arr::Keys, ssb, nb, nb - 1)?;
        if nb == 0 {
            return Ok(());
        }
        if na <= nb { self.merge_lo(ssa, na, ssb, nb) } else { self.merge_hi(ssa, na, ssb, nb) }
    }

    /// Position where `key` belongs in the sorted `arr[base..base+n]`, leftmost among
    /// equals (`a[k-1] < key <= a[k]`).
    fn gallop_left(&mut self, key: usize, arr: Arr, base: usize, n: usize, hint: usize) -> Result<usize, E> {
        let at = |s: &Self, i: usize| s.get(arr, base + i);
        let mut lastofs: usize;
        let mut ofs: usize;
        let mut lo_ofs = 0usize;
        let mut hi_ofs = 1usize;
        let ah = at(self, hint);
        if self.islt(ah, key)? {
            let maxofs = n - hint;
            while hi_ofs < maxofs {
                let v = at(self, hint + hi_ofs);
                if self.islt(v, key)? {
                    lo_ofs = hi_ofs;
                    hi_ofs = (hi_ofs << 1) + 1;
                } else {
                    break;
                }
            }
            if hi_ofs > maxofs {
                hi_ofs = maxofs;
            }
            // lastofs may be -1 conceptually only in the other branch.
            lastofs = lo_ofs + hint;
            ofs = hi_ofs + hint;
            // Binary search with invariant a[lastofs-1] < key <= a[ofs] after ++lastofs.
            lastofs += 1;
        } else {
            let maxofs = hint + 1;
            while hi_ofs < maxofs {
                let v = at(self, hint - hi_ofs);
                if self.islt(v, key)? {
                    break;
                }
                lo_ofs = hi_ofs;
                hi_ofs = (hi_ofs << 1) + 1;
            }
            if hi_ofs > maxofs {
                hi_ofs = maxofs;
            }
            // lastofs = hint - ofs (may be -1), ofs = hint - k; then ++lastofs.
            lastofs = hint + 1 - hi_ofs;
            ofs = hint - lo_ofs;
        }
        while lastofs < ofs {
            let m = lastofs + ((ofs - lastofs) >> 1);
            let v = at(self, m);
            if self.islt(v, key)? {
                lastofs = m + 1;
            } else {
                ofs = m;
            }
        }
        Ok(ofs)
    }

    /// Position where `key` belongs in the sorted `arr[base..base+n]`, rightmost among
    /// equals (`a[k-1] <= key < a[k]`).
    fn gallop_right(&mut self, key: usize, arr: Arr, base: usize, n: usize, hint: usize) -> Result<usize, E> {
        let at = |s: &Self, i: usize| s.get(arr, base + i);
        let mut lastofs: usize;
        let mut ofs: usize;
        let mut lo_ofs = 0usize;
        let mut hi_ofs = 1usize;
        let ah = at(self, hint);
        if self.islt(key, ah)? {
            let maxofs = hint + 1;
            while hi_ofs < maxofs {
                let v = at(self, hint - hi_ofs);
                if self.islt(key, v)? {
                    lo_ofs = hi_ofs;
                    hi_ofs = (hi_ofs << 1) + 1;
                } else {
                    break;
                }
            }
            if hi_ofs > maxofs {
                hi_ofs = maxofs;
            }
            lastofs = hint + 1 - hi_ofs;
            ofs = hint - lo_ofs;
        } else {
            let maxofs = n - hint;
            while hi_ofs < maxofs {
                let v = at(self, hint + hi_ofs);
                if self.islt(key, v)? {
                    break;
                }
                lo_ofs = hi_ofs;
                hi_ofs = (hi_ofs << 1) + 1;
            }
            if hi_ofs > maxofs {
                hi_ofs = maxofs;
            }
            lastofs = lo_ofs + hint + 1;
            ofs = hi_ofs + hint;
        }
        while lastofs < ofs {
            let m = lastofs + ((ofs - lastofs) >> 1);
            let v = at(self, m);
            if self.islt(key, v)? {
                ofs = m;
            } else {
                lastofs = m + 1;
            }
        }
        Ok(ofs)
    }

    fn merge_lo(&mut self, ssa: usize, na: usize, ssb: usize, nb: usize) -> Result<(), E> {
        self.tmp = self.keys.get(ssa..ssa + na).map(<[usize]>::to_vec).unwrap_or_default();
        let (mut na, mut nb) = (na, nb);
        let mut dest = ssa;
        let mut a = 0usize; // index into tmp
        let mut b = ssb; // index into keys

        let v = self.get(Arr::Keys, b);
        self.set(dest, v);
        dest += 1;
        b += 1;
        nb -= 1;

        enum Exit {
            Succeed,
            CopyB,
        }
        let exit = 'outer: {
            if nb == 0 {
                break 'outer Exit::Succeed;
            }
            if na == 1 {
                break 'outer Exit::CopyB;
            }
            let mut min_gallop = self.min_gallop;
            loop {
                let mut acount = 0usize;
                let mut bcount = 0usize;
                loop {
                    let (kb, ka) = (self.get(Arr::Keys, b), self.get(Arr::Tmp, a));
                    if self.islt(kb, ka)? {
                        self.set(dest, kb);
                        dest += 1;
                        b += 1;
                        bcount += 1;
                        acount = 0;
                        nb -= 1;
                        if nb == 0 {
                            break 'outer Exit::Succeed;
                        }
                        if bcount >= min_gallop {
                            break;
                        }
                    } else {
                        self.set(dest, ka);
                        dest += 1;
                        a += 1;
                        acount += 1;
                        bcount = 0;
                        na -= 1;
                        if na == 1 {
                            break 'outer Exit::CopyB;
                        }
                        if acount >= min_gallop {
                            break;
                        }
                    }
                }
                min_gallop += 1;
                loop {
                    min_gallop -= usize::from(min_gallop > 1);
                    self.min_gallop = min_gallop;
                    let kb = self.get(Arr::Keys, b);
                    let k = self.gallop_right(kb, Arr::Tmp, a, na, 0)?;
                    acount = k;
                    if k != 0 {
                        for i in 0..k {
                            let v = self.get(Arr::Tmp, a + i);
                            self.set(dest + i, v);
                        }
                        dest += k;
                        a += k;
                        na -= k;
                        if na == 1 {
                            break 'outer Exit::CopyB;
                        }
                        if na == 0 {
                            break 'outer Exit::Succeed;
                        }
                    }
                    let v = self.get(Arr::Keys, b);
                    self.set(dest, v);
                    dest += 1;
                    b += 1;
                    nb -= 1;
                    if nb == 0 {
                        break 'outer Exit::Succeed;
                    }

                    let ka = self.get(Arr::Tmp, a);
                    let k = self.gallop_left(ka, Arr::Keys, b, nb, 0)?;
                    bcount = k;
                    if k != 0 {
                        for i in 0..k {
                            let v = self.get(Arr::Keys, b + i);
                            self.set(dest + i, v);
                        }
                        dest += k;
                        b += k;
                        nb -= k;
                        if nb == 0 {
                            break 'outer Exit::Succeed;
                        }
                    }
                    let v = self.get(Arr::Tmp, a);
                    self.set(dest, v);
                    dest += 1;
                    a += 1;
                    na -= 1;
                    if na == 1 {
                        break 'outer Exit::CopyB;
                    }
                    if acount < MIN_GALLOP && bcount < MIN_GALLOP {
                        break;
                    }
                }
                min_gallop += 1;
                self.min_gallop = min_gallop;
            }
        };
        match exit {
            Exit::Succeed => {
                for i in 0..na {
                    let v = self.get(Arr::Tmp, a + i);
                    self.set(dest + i, v);
                }
            }
            Exit::CopyB => {
                for i in 0..nb {
                    let v = self.get(Arr::Keys, b + i);
                    self.set(dest + i, v);
                }
                let v = self.get(Arr::Tmp, a);
                self.set(dest + nb, v);
            }
        }
        Ok(())
    }

    fn merge_hi(&mut self, ssa: usize, na: usize, ssb: usize, nb: usize) -> Result<(), E> {
        self.tmp = self.keys.get(ssb..ssb + nb).map(<[usize]>::to_vec).unwrap_or_default();
        let (mut na, mut nb) = (na, nb);
        let basea = ssa;
        // Positions are kept +1 (one past the current slot) so that "one before the
        // start" stays representable in usize; slot = pos - 1.
        let mut dest = ssb + nb; // slot ssb + nb - 1
        let mut a = ssa + na; // slot ssa + na - 1 (keys)
        let mut b = nb; // slot nb - 1 (tmp)

        let v = self.get(Arr::Keys, a - 1);
        self.set(dest - 1, v);
        dest -= 1;
        a -= 1;
        na -= 1;

        enum Exit {
            Succeed,
            CopyA,
        }
        let exit = 'outer: {
            if na == 0 {
                break 'outer Exit::Succeed;
            }
            if nb == 1 {
                break 'outer Exit::CopyA;
            }
            let mut min_gallop = self.min_gallop;
            loop {
                let mut acount = 0usize;
                let mut bcount = 0usize;
                loop {
                    let (kb, ka) = (self.get(Arr::Tmp, b - 1), self.get(Arr::Keys, a - 1));
                    if self.islt(kb, ka)? {
                        self.set(dest - 1, ka);
                        dest -= 1;
                        a -= 1;
                        acount += 1;
                        bcount = 0;
                        na -= 1;
                        if na == 0 {
                            break 'outer Exit::Succeed;
                        }
                        if acount >= min_gallop {
                            break;
                        }
                    } else {
                        self.set(dest - 1, kb);
                        dest -= 1;
                        b -= 1;
                        bcount += 1;
                        acount = 0;
                        nb -= 1;
                        if nb == 1 {
                            break 'outer Exit::CopyA;
                        }
                        if bcount >= min_gallop {
                            break;
                        }
                    }
                }
                min_gallop += 1;
                loop {
                    min_gallop -= usize::from(min_gallop > 1);
                    self.min_gallop = min_gallop;
                    let kb = self.get(Arr::Tmp, b - 1);
                    let k = self.gallop_right(kb, Arr::Keys, basea, na, na - 1)?;
                    let k = na - k;
                    acount = k;
                    if k != 0 {
                        dest -= k;
                        a -= k;
                        // memmove(dest+1, ssa+1, k): slots dest..dest+k <- a..a+k (high to low).
                        for i in (0..k).rev() {
                            let v = self.get(Arr::Keys, a + i);
                            self.set(dest + i, v);
                        }
                        na -= k;
                        if na == 0 {
                            break 'outer Exit::Succeed;
                        }
                    }
                    let v = self.get(Arr::Tmp, b - 1);
                    self.set(dest - 1, v);
                    dest -= 1;
                    b -= 1;
                    nb -= 1;
                    if nb == 1 {
                        break 'outer Exit::CopyA;
                    }

                    let ka = self.get(Arr::Keys, a - 1);
                    let k = self.gallop_left(ka, Arr::Tmp, 0, nb, nb - 1)?;
                    let k = nb - k;
                    bcount = k;
                    if k != 0 {
                        dest -= k;
                        b -= k;
                        for i in 0..k {
                            let v = self.get(Arr::Tmp, b + i);
                            self.set(dest + i, v);
                        }
                        nb -= k;
                        if nb == 1 {
                            break 'outer Exit::CopyA;
                        }
                        if nb == 0 {
                            break 'outer Exit::Succeed;
                        }
                    }
                    let v = self.get(Arr::Keys, a - 1);
                    self.set(dest - 1, v);
                    dest -= 1;
                    a -= 1;
                    na -= 1;
                    if na == 0 {
                        break 'outer Exit::Succeed;
                    }
                    if acount < MIN_GALLOP && bcount < MIN_GALLOP {
                        break;
                    }
                }
                min_gallop += 1;
                self.min_gallop = min_gallop;
            }
        };
        match exit {
            Exit::Succeed => {
                // memcpy(dest-(nb-1), baseb, nb): slots dest-nb .. dest-1 <- tmp[0..nb].
                for i in 0..nb {
                    let v = self.get(Arr::Tmp, i);
                    self.set(dest - nb + i, v);
                }
            }
            Exit::CopyA => {
                // memmove(dest+1-na, ssa+1-na, na) then dest -= na; *dest = *ssb.
                for i in (0..na).rev() {
                    let v = self.get(Arr::Keys, a - na + i);
                    self.set(dest - na + i, v);
                }
                dest -= na;
                let v = self.get(Arr::Tmp, b - 1);
                self.set(dest - 1, v);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sort(v: &[i64]) -> Vec<i64> {
        let order = py_list_sort::<()>(v.len(), &mut |i, j| Ok(v[i] < v[j])).unwrap();
        order.iter().map(|&i| v[i]).collect()
    }

    #[test]
    fn sorts_like_std_stable_sort() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for n in [0usize, 1, 2, 3, 10, 63, 64, 65, 100, 257, 1000, 5000] {
            for modulus in [3i64, 50, 1_000_000] {
                let v: Vec<i64> = (0..n)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        i64::try_from(seed % 1_000_003).unwrap() % modulus
                    })
                    .collect();
                let mut expect = v.clone();
                expect.sort();
                assert_eq!(sort(&v), expect, "n={n} mod={modulus}");
                // Stability: sort pairs by key only.
                let order = py_list_sort::<()>(n, &mut |i, j| Ok(v[i] < v[j])).unwrap();
                for w in order.windows(2) {
                    if v[w[0]] == v[w[1]] {
                        assert!(w[0] < w[1]);
                    }
                }
            }
        }
        let desc: Vec<i64> = (0..300).rev().collect();
        assert_eq!(sort(&desc), (0..300).collect::<Vec<_>>());
    }
}
