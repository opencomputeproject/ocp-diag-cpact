// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python indexing and slicing on sequences, without panics (panic-freedom.md §1).
//!
//! `lst[i]` raises `IndexError` (here: `None`); `lst[a:b]` clamps silently.

/// Resolve a Python index (negative counts from the end); `None` where Python raises `IndexError`.
#[must_use]
pub fn py_index(len: usize, i: i64) -> Option<usize> {
    let at = if i < 0 {
        len.checked_sub(usize::try_from(i.unsigned_abs()).ok()?)?
    } else {
        usize::try_from(i).ok()?
    };
    (at < len).then_some(at)
}

/// `seq[i]`.
#[must_use]
pub fn py_get<T>(seq: &[T], i: i64) -> Option<&T> {
    py_index(seq.len(), i).and_then(|at| seq.get(at))
}

fn clamp_bound(len: usize, i: Option<i64>, default: usize) -> usize {
    match i {
        None => default,
        Some(i) if i < 0 => usize::try_from(i.unsigned_abs()).map_or(0, |back| len.saturating_sub(back)),
        Some(i) => usize::try_from(i).map_or(len, |at| at.min(len)),
    }
}

/// `seq[start:end]` (step 1, either bound optional or negative). Never raises.
#[must_use]
pub fn py_slice<T>(seq: &[T], start: Option<i64>, end: Option<i64>) -> &[T] {
    let len = seq.len();
    let lo = clamp_bound(len, start, 0);
    let hi = clamp_bound(len, end, len);
    if lo >= hi {
        return &[];
    }
    seq.get(lo..hi).unwrap_or(&[])
}

/// `s[start:end]` on a `str` (code-point positions). Never raises.
#[must_use]
pub fn py_str_slice(s: &str, start: Option<i64>, end: Option<i64>) -> &str {
    if s.is_ascii() {
        let bytes = py_slice(s.as_bytes(), start, end);
        let lo = (bytes.as_ptr() as usize).saturating_sub(s.as_ptr() as usize);
        return s.get(lo..lo.saturating_add(bytes.len())).unwrap_or_default();
    }
    let len = s.chars().count();
    let lo = clamp_bound(len, start, 0);
    let hi = clamp_bound(len, end, len);
    if lo >= hi {
        return "";
    }
    let byte = |n: usize| s.char_indices().nth(n).map_or(s.len(), |(b, _)| b);
    s.get(byte(lo)..byte(hi)).unwrap_or_default()
}

/// `lst.insert(i, x)`: clamps like Python.
pub fn py_insert<T>(v: &mut Vec<T>, i: i64, x: T) {
    let at = clamp_bound(v.len(), Some(i), 0);
    v.insert(at.min(v.len()), x);
}

/// `lst.pop(i)`; `None` where Python raises `IndexError`.
pub fn py_pop<T>(v: &mut Vec<T>, i: i64) -> Option<T> {
    let at = py_index(v.len(), i)?;
    (at < v.len()).then(|| v.remove(at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexing_matches_python() {
        let v = [10, 20, 30];
        assert_eq!(py_get(&v, -1), Some(&30));
        assert_eq!(py_get(&v, 3), None);
        assert_eq!(py_get(&v, -4), None);
        assert_eq!(py_get::<i32>(&[], -1), None);
        assert_eq!(py_index(3, i64::MIN), None);
    }

    #[test]
    fn slicing_matches_python() {
        let v = [0, 1, 2, 3, 4, 5];
        assert_eq!(py_slice(&v, Some(4), Some(8)), &[4, 5]);
        assert_eq!(py_slice(&v, Some(9), Some(12)), &[] as &[i32]);
        assert_eq!(py_slice(&v, Some(5), Some(3)), &[] as &[i32]);
        assert_eq!(py_slice(&v, Some(-2), None), &[4, 5]);
        assert_eq!(py_slice(&v, None, Some(-4)), &[0, 1]);
        assert_eq!(py_slice(&v, Some(-100), Some(2)), &[0, 1]);
        assert_eq!(py_str_slice("h\u{e9}llo", Some(1), Some(-1)), "\u{e9}ll");
        assert_eq!(py_str_slice("hello", Some(-3), None), "llo");
        assert_eq!(py_str_slice("hello", Some(7), None), "");
    }

    #[test]
    fn insert_and_pop_clamp_like_python() {
        let mut v = vec![1, 2];
        py_insert(&mut v, 100, 3);
        py_insert(&mut v, -100, 0);
        assert_eq!(v, vec![0, 1, 2, 3]);
        assert_eq!(py_pop(&mut v, -1), Some(3));
        assert_eq!(py_pop(&mut v, 10), None);
    }
}
