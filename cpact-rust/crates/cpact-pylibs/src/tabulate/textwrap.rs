// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `textwrap.TextWrapper` (CPython 3.11) and tabulate 0.10.0's `_CustomTextWrap`.
//!
//! Only the configuration CPACT reaches is ported: `width` from the caller, every other
//! option at its default (`expand_tabs`, `replace_whitespace`, `drop_whitespace`,
//! `break_long_words`, `break_on_hyphens` true; no indents, no `max_lines`).
//! `_CustomTextWrap` differs from the standard wrapper in three places, all ANSI-aware:
//! `_len` (ignores escape codes), `_handle_long_word` (no hyphen preference) and
//! `_update_lines` (re-opens active colour codes on every new line).

use std::sync::LazyLock;

use cpact_pyshim::py_re::{self, Flags, Regex};
use cpact_pyshim::py_str;

use super::{TabulateError, ansi_codes, char_len, char_slice, strip_ansi};

/// `TextWrapper.wordsep_re` (3.11, `break_on_hyphens=True`), compiled with
/// `re.VERBOSE` (the `str` pattern is implicitly `re.UNICODE`).
// Python reference: CPython 3.11 Lib/textwrap.py:TextWrapper.wordsep_re
const WORDSEP_PATTERN: &str = "\n        ( # any whitespace\n          [\\\t\\\n\\\x0b\\\x0c\\\r\\ ]+\n        | # em-dash between words\n          (?<=[\\w!\"\\'&.,?]) -{2,} (?=\\w)\n        | # word, possibly hyphenated\n          [^\\\t\\\n\\\x0b\\\x0c\\\r\\ ]+? (?:\n            # hyphenated word\n              -(?: (?<=[^\\d\\W]{2}-) | (?<=[^\\d\\W]-[^\\d\\W]-))\n              (?= [^\\d\\W] -? [^\\d\\W])\n            | # end of word\n              (?=[\\\t\\\n\\\x0b\\\x0c\\\r\\ ]|\\Z)\n            | # em-dash\n              (?<=[\\w!\"\\'&.,?]) (?=-{2,}\\w)\n            )\n        )";

static WORDSEP_RE: LazyLock<Result<Regex, py_re::ReError>> =
    LazyLock::new(|| py_re::compile(WORDSEP_PATTERN, Flags::from_bits(Flags::VERBOSE.bits() | Flags::UNICODE.bits())));

/// `_ansi_color_reset_code`.
// Python reference: tabulate/__init__.py:835
const ANSI_COLOR_RESET_CODE: &str = "\x1b[0m";

/// Which wrapper behaviour to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `textwrap.TextWrapper`.
    Std,
    /// `tabulate._CustomTextWrap`.
    Tabulate,
}

/// A `TextWrapper(width=width)` instance. `_CustomTextWrap` keeps `_active_codes` across
/// `wrap()` calls on the same instance, so the state lives here.
pub(crate) struct TextWrapper {
    width: i64,
    kind: Kind,
    active_codes: Vec<String>,
}

/// `textwrap.wrap(text, width)` with every other option at its default.
///
/// # Errors
/// `ValueError: invalid width {width} (must be > 0)` as Python raises it, or a regex
/// engine failure.
pub fn wrap(text: &str, width: i64) -> Result<Vec<String>, TabulateError> {
    TextWrapper::new(width, Kind::Std).wrap(text)
}

impl TextWrapper {
    pub(crate) fn new(width: i64, kind: Kind) -> Self {
        Self { width, kind, active_codes: Vec::new() }
    }

    /// `TextWrapper.wrap(text)`.
    pub(crate) fn wrap(&mut self, text: &str) -> Result<Vec<String>, TabulateError> {
        let chunks = split_chunks(text)?;
        self.wrap_chunks(chunks)
    }

    fn len(&self, item: &str) -> Result<i64, TabulateError> {
        let n = match self.kind {
            Kind::Std => char_len(item),
            Kind::Tabulate => char_len(&strip_ansi(item)?),
        };
        Ok(i64::try_from(n).unwrap_or(i64::MAX))
    }

    fn wrap_chunks(&mut self, mut chunks: Vec<String>) -> Result<Vec<String>, TabulateError> {
        let mut lines: Vec<String> = Vec::new();
        if self.width <= 0 {
            // Python reference: CPython 3.11 Lib/textwrap.py:_wrap_chunks
            return Err(TabulateError::new("ValueError", format!("invalid width {} (must be > 0)", self.width)));
        }
        chunks.reverse();
        while !chunks.is_empty() {
            let mut cur_line: Vec<String> = Vec::new();
            let mut cur_len: i64 = 0;
            // indent is always "" (initial_indent / subsequent_indent defaults)
            let width = self.width;
            if !lines.is_empty() && chunks.last().is_some_and(|c| py_str::strip(c).is_empty()) {
                chunks.pop();
            }
            while let Some(last) = chunks.last() {
                let chunk_len = self.len(last)?;
                if cur_len.saturating_add(chunk_len) <= width {
                    if let Some(c) = chunks.pop() {
                        cur_line.push(c);
                    }
                    cur_len = cur_len.saturating_add(chunk_len);
                } else {
                    break;
                }
            }
            if let Some(last) = chunks.last()
                && self.len(last)? > width
            {
                self.handle_long_word(&mut chunks, &mut cur_line, cur_len, width)?;
            }
            // (`cur_len` only feeds the `max_lines` logic from here on; `max_lines` is None.)
            if cur_line.last().is_some_and(|c| py_str::strip(c).is_empty()) {
                cur_line.pop();
            }
            if !cur_line.is_empty() {
                let line = cur_line.concat();
                match self.kind {
                    Kind::Std => lines.push(line),
                    Kind::Tabulate => self.update_lines(&mut lines, line)?,
                }
            }
        }
        Ok(lines)
    }

    fn handle_long_word(
        &self,
        reversed_chunks: &mut [String],
        cur_line: &mut Vec<String>,
        cur_len: i64,
        width: i64,
    ) -> Result<(), TabulateError> {
        let space_left = if width < 1 { 1 } else { width.saturating_sub(cur_len) };
        let Some(chunk) = reversed_chunks.last_mut() else { return Ok(()) };
        // CPython 3.11's TextWrapper breaks whenever break_long_words is set, even with no
        // space left (it then appends ""); tabulate's override also requires space_left > 0.
        let breaks = match self.kind {
            Kind::Std => true,
            Kind::Tabulate => space_left > 0,
        };
        if breaks {
            match self.kind {
                Kind::Std => {
                    let space = usize::try_from(space_left).unwrap_or(0);
                    let mut end = space;
                    if char_len(chunk) > space {
                        // hyphen = chunk.rfind('-', 0, space_left)
                        let head = char_slice(chunk, 0, space);
                        if let Some(hyphen) = head.chars().collect::<Vec<_>>().iter().rposition(|&c| c == '-')
                            && hyphen > 0
                            && char_slice(chunk, 0, hyphen).chars().any(|c| c != '-')
                        {
                            end = hyphen.saturating_add(1);
                        }
                    }
                    cur_line.push(char_slice(chunk, 0, end).to_owned());
                    *chunk = char_slice(chunk, end, usize::MAX).to_owned();
                }
                Kind::Tabulate => {
                    let stripped = strip_ansi(chunk)?;
                    let stripped_len = char_len(&stripped);
                    let mut i: usize = 1;
                    while i <= stripped_len && self.len(char_slice(&stripped, 0, i))? <= space_left {
                        i = i.saturating_add(1);
                    }
                    let mut total_escape_len: usize = 0;
                    let mut last_group: usize = 0;
                    let re = ansi_codes()?;
                    if re.search(chunk).map_err(TabulateError::from_re)?.is_some() {
                        for item in re.findall(chunk).map_err(TabulateError::from_re)? {
                            let group = match &item {
                                py_re::FindAllItem::Tuple(groups) => groups.first().copied().unwrap_or(""),
                                py_re::FindAllItem::Str(s) => s,
                            };
                            let escape_len = char_len(group);
                            let window_end =
                                i.saturating_add(total_escape_len).saturating_add(escape_len).saturating_sub(1);
                            if char_slice(chunk, last_group, window_end).contains(group) {
                                total_escape_len = total_escape_len.saturating_add(escape_len);
                                let rest = char_slice(chunk, last_group, usize::MAX);
                                if let Some(found) = re.search(rest).map_err(TabulateError::from_re)? {
                                    last_group = last_group.saturating_add(found.end());
                                }
                            }
                        }
                    }
                    let cut = i.saturating_add(total_escape_len).saturating_sub(1);
                    cur_line.push(char_slice(chunk, 0, cut).to_owned());
                    *chunk = char_slice(chunk, cut, usize::MAX).to_owned();
                }
            }
        } else if cur_line.is_empty() {
            // Unreachable with break_long_words=True and width > 0; kept for parity.
            cur_line.push(std::mem::take(chunk));
        }
        Ok(())
    }

    /// `_CustomTextWrap._update_lines`.
    fn update_lines(&mut self, lines: &mut Vec<String>, new_line: String) -> Result<(), TabulateError> {
        let re = ansi_codes()?;
        let mut color_codes: Vec<String> = Vec::new();
        for m in re.finditer(&new_line) {
            let m = m.map_err(TabulateError::from_re)?;
            color_codes.push(m.as_str().to_owned());
        }
        let mut line = self.active_codes.concat();
        line.push_str(&new_line);
        for code in color_codes {
            if code == ANSI_COLOR_RESET_CODE {
                self.active_codes.clear();
            } else {
                self.active_codes.push(code);
            }
        }
        if !self.active_codes.is_empty() {
            line.push_str(ANSI_COLOR_RESET_CODE);
        }
        lines.push(line);
        Ok(())
    }
}

/// `TextWrapper._split_chunks`: `_munge_whitespace` then `wordsep_re.split` without empties.
fn split_chunks(text: &str) -> Result<Vec<String>, TabulateError> {
    let munged: String = expandtabs(text, 8)
        .chars()
        .map(|c| if matches!(c, '\t' | '\n' | '\x0b' | '\x0c' | '\r' | ' ') { ' ' } else { c })
        .collect();
    let re = WORDSEP_RE.as_ref().map_err(|e| TabulateError::from_re(e.clone()))?;
    let parts = re.split(&munged, 0).map_err(TabulateError::from_re)?;
    Ok(parts.into_iter().flatten().filter(|c| !c.is_empty()).map(str::to_owned).collect())
}

/// `str.expandtabs(tabsize)`: the column resets after `\n` and `\r`.
pub(crate) fn expandtabs(s: &str, tabsize: usize) -> String {
    let mut out = String::with_capacity(s.len());
    let mut col: usize = 0;
    for c in s.chars() {
        match c {
            '\t' => {
                if tabsize > 0 {
                    let spaces = tabsize.saturating_sub(col.checked_rem(tabsize).unwrap_or(0));
                    out.extend(std::iter::repeat_n(' ', spaces));
                    col = col.saturating_add(spaces);
                }
            }
            '\n' | '\r' => {
                out.push(c);
                col = 0;
            }
            _ => {
                out.push(c);
                col = col.saturating_add(1);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn std_wrap_matches_python() {
        assert_eq!(wrap("abcdefgh-ijklmnop-qrstuv", 10).unwrap(), ["abcdefgh-", "ijklmnop-", "qrstuv"]);
        assert_eq!(wrap("aaaaaaaaaaaaaaaaaaaaaaa", 10).unwrap(), ["aaaaaaaaaa", "aaaaaaaaaa", "aaa"]);
        assert_eq!(wrap("---------------", 5).unwrap(), ["-----", "-----", "-----"]);
        assert!(wrap("", 3).unwrap().is_empty());
        assert_eq!(wrap("x", 0).unwrap_err().to_string(), "ValueError: invalid width 0 (must be > 0)");
    }

    #[test]
    fn expandtabs_matches_python() {
        assert_eq!(expandtabs("a\tb\n\tc", 8), "a       b\n        c");
    }
}
