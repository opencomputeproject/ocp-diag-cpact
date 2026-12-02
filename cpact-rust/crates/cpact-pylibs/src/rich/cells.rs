// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `rich.cells` (13.9.4): terminal cell widths from rich's own `CELL_WIDTHS` table.

use cpact_pyshim::py_index::py_str_slice;

use super::tables::CELL_WIDTHS;

/// `_SINGLE_CELL_UNICODE_RANGES`
// Python reference: rich/cells.py:10
const SINGLE_CELL_RANGES: &[(u32, u32)] =
    &[(0x20, 0x7E), (0xA0, 0xAC), (0xAE, 0x2FF), (0x370, 0x482), (0x2500, 0x25FC), (0x2800, 0x28FF)];

fn is_single_cell(c: char) -> bool {
    let cp = u32::from(c);
    SINGLE_CELL_RANGES.iter().any(|&(lo, hi)| (lo..=hi).contains(&cp))
}

/// `_is_single_cell_widths(text)`
pub(crate) fn is_single_cell_widths(text: &str) -> bool {
    text.chars().all(is_single_cell)
}

/// `get_character_cell_size(character)`: 0, 1 or 2.
pub(crate) fn get_character_cell_size(c: char) -> usize {
    let cp = u32::from(c);
    let idx = CELL_WIDTHS.partition_point(|&(_, end, _)| end < cp);
    match CELL_WIDTHS.get(idx) {
        Some(&(start, _, width)) if start <= cp => usize::try_from(width).unwrap_or(0),
        // CATCH-ALL: code points outside the table are one cell wide.
        _ => 1,
    }
}

/// `cell_len(text)`
pub(crate) fn cell_len(text: &str) -> usize {
    if is_single_cell_widths(text) {
        return text.chars().count();
    }
    text.chars().map(get_character_cell_size).fold(0usize, usize::saturating_add)
}

fn len_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// `cell_len` as a Python int.
pub(crate) fn cell_len_i(text: &str) -> i64 {
    len_i64(cell_len(text))
}

/// `set_cell_size(text, total)`: crop or pad to `total` cells (a cut wide character
/// becomes a space). Python slicing applies for a negative `total` on single-cell text.
pub(crate) fn set_cell_size(text: &str, total: i64) -> String {
    if is_single_cell_widths(text) {
        let size = len_i64(text.chars().count());
        if size < total {
            let pad = usize::try_from(total.saturating_sub(size)).unwrap_or(0);
            return format!("{text}{}", " ".repeat(pad));
        }
        return py_str_slice(text, None, Some(total)).to_owned();
    }
    if total <= 0 {
        return String::new();
    }
    let cell_size = cell_len_i(text);
    if cell_size == total {
        return text.to_owned();
    }
    if cell_size < total {
        let pad = usize::try_from(total.saturating_sub(cell_size)).unwrap_or(0);
        return format!("{text}{}", " ".repeat(pad));
    }
    let chars: Vec<char> = text.chars().collect();
    let mut start: usize = 0;
    let mut end: usize = chars.len();
    // Python loops until it returns; the bound only stops a pathological input from
    // spinning forever (Python would hang).
    let mut budget = chars.len().saturating_mul(4).saturating_add(64);
    loop {
        let pos = start.saturating_add(end) / 2;
        let before: String = chars.iter().take(pos.saturating_add(1)).collect();
        let before_len = cell_len_i(&before);
        let last_wide = before.chars().last().is_some_and(|c| get_character_cell_size(c) == 2);
        if before_len == total.saturating_add(1) && last_wide {
            let mut s: String = chars.iter().take(pos).collect();
            s.push(' ');
            return s;
        }
        if before_len == total {
            return before;
        }
        if before_len > total {
            end = pos;
        } else {
            start = pos;
        }
        budget = budget.saturating_sub(1);
        if budget == 0 {
            return before;
        }
    }
}

/// `chop_cells(text, width)`
pub(crate) fn chop_cells(text: &str, width: i64) -> Vec<String> {
    let mut lines: Vec<String> = vec![String::new()];
    let mut total_width: i64 = 0;
    for c in text.chars() {
        let cw = len_i64(get_character_cell_size(c));
        if total_width.saturating_add(cw) > width {
            lines.push(c.to_string());
            total_width = cw;
        } else {
            if let Some(last) = lines.last_mut() {
                last.push(c);
            }
            total_width = total_width.saturating_add(cw);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths() {
        assert_eq!(cell_len("abc"), 3);
        assert_eq!(cell_len("日本"), 4);
        assert_eq!(cell_len("😀"), 2);
        assert_eq!(set_cell_size("日本語", 3), "日 ");
        assert_eq!(set_cell_size("abc", 5), "abc  ");
        assert_eq!(set_cell_size("abc", -1), "ab");
        assert_eq!(chop_cells("abcdef", 4), ["abcd", "ef"]);
    }
}
