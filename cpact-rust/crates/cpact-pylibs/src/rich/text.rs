// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `rich.text.Text`, `rich.containers.Lines`, `rich._wrap`, `rich.markup`,
//! `rich._emoji_replace` and `rich.highlighter.ReprHighlighter` (13.9.4).
//!
//! Offsets are code points, as in Python.

use std::sync::LazyLock;

use cpact_pyshim::py_index::py_str_slice;
use cpact_pyshim::py_re::{self, Flags, Regex};
use cpact_pyshim::py_str;

use super::RichError;
use super::cells::{cell_len, cell_len_i, chop_cells, set_cell_size};
use super::segment::Segment;
use super::style::{Style, StyleRef, get_style_or_null};
use super::tables::EMOJI;
use crate::tabulate::char_slice;

/// `JustifyMethod`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Justify {
    /// `"default"`
    Default,
    /// `"left"`
    Left,
    /// `"center"`
    Center,
    /// `"right"`
    Right,
    /// `"full"`
    Full,
}

/// `OverflowMethod`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    /// `"fold"`
    Fold,
    /// `"crop"`
    Crop,
    /// `"ellipsis"`
    Ellipsis,
    /// `"ignore"`
    Ignore,
}

/// `rich.control.STRIP_CONTROL_CODES`: bell, backspace, vertical tab, form feed, CR.
// Python reference: rich/control.py:15
fn strip_control_codes(text: &str) -> String {
    text.chars().filter(|c| !matches!(c, '\x07' | '\x08' | '\x0b' | '\x0c' | '\r')).collect()
}

fn clen(s: &str) -> usize {
    s.chars().count()
}

fn to_i(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// `Span(start, end, style)`
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Span {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) style: StyleRef,
}

/// `rich.text.Text`
#[derive(Clone, Debug)]
pub(crate) struct Text {
    plain: String,
    pub(crate) style: StyleRef,
    pub(crate) justify: Option<Justify>,
    pub(crate) overflow: Option<Overflow>,
    pub(crate) no_wrap: Option<bool>,
    pub(crate) end: String,
    pub(crate) spans: Vec<Span>,
}

impl Text {
    /// `Text(text, style)`
    pub(crate) fn new(text: &str, style: StyleRef) -> Text {
        Text {
            plain: strip_control_codes(text),
            style,
            justify: None,
            overflow: None,
            no_wrap: None,
            end: "\n".to_owned(),
            spans: Vec::new(),
        }
    }

    pub(crate) fn plain(&self) -> &str {
        &self.plain
    }

    /// `len(text)`
    pub(crate) fn len(&self) -> usize {
        clen(&self.plain)
    }

    /// `text.plain = new_text`
    fn set_plain(&mut self, new_text: &str) {
        if new_text != self.plain {
            let old_length = self.len();
            self.plain = strip_control_codes(new_text);
            if old_length > self.len() {
                self.trim_spans();
            }
        }
    }

    fn trim_spans(&mut self) {
        let max_offset = self.len();
        self.spans = self
            .spans
            .iter()
            .filter(|s| s.start < max_offset)
            .map(|s| {
                if s.end < max_offset {
                    s.clone()
                } else {
                    Span { start: s.start, end: s.end.min(max_offset), style: s.style.clone() }
                }
            })
            .collect();
    }

    /// `blank_copy(plain)`
    fn blank_copy(&self, plain: &str) -> Text {
        Text {
            plain: strip_control_codes(plain),
            style: self.style.clone(),
            justify: self.justify,
            overflow: self.overflow,
            no_wrap: self.no_wrap,
            end: self.end.clone(),
            spans: Vec::new(),
        }
    }

    /// `append(text: str, style)`
    pub(crate) fn append_str(&mut self, text: &str, style: Option<StyleRef>) {
        if text.is_empty() {
            return;
        }
        let sanitized = strip_control_codes(text);
        let offset = self.len();
        let text_length = clen(&sanitized);
        if let Some(style) = style
            && style.is_truthy()
        {
            self.spans.push(Span { start: offset, end: offset.saturating_add(text_length), style });
        }
        self.plain.push_str(&sanitized);
    }

    /// `separator.join(lines)`
    pub(crate) fn join(&self, lines: &[Text]) -> Text {
        let mut new_text = self.blank_copy("");
        let mut pieces: Vec<&Text> = Vec::new();
        if self.plain.is_empty() {
            pieces.extend(lines.iter());
        } else {
            for (i, line) in lines.iter().enumerate() {
                pieces.push(line);
                if i.saturating_add(1) < lines.len() {
                    pieces.push(self);
                }
            }
        }
        let mut offset: usize = 0;
        for text in pieces {
            new_text.plain.push_str(&text.plain);
            if text.style.is_truthy() {
                new_text.spans.push(Span {
                    start: offset,
                    end: offset.saturating_add(text.len()),
                    style: text.style.clone(),
                });
            }
            new_text.spans.extend(text.spans.iter().map(|s| Span {
                start: offset.saturating_add(s.start),
                end: offset.saturating_add(s.end),
                style: s.style.clone(),
            }));
            offset = offset.saturating_add(text.len());
        }
        new_text
    }

    /// `copy_styles(text)`
    pub(crate) fn copy_styles(&mut self, text: &Text) {
        self.spans.extend(text.spans.iter().cloned());
    }

    /// `split(separator, include_separator=False, allow_blank)`
    fn split(&self, separator: &str, allow_blank: bool) -> Vec<Text> {
        let text = &self.plain;
        if !text.contains(separator) {
            return vec![self.clone()];
        }
        let sep_len = clen(separator);
        let mut offsets = Vec::new();
        let mut ci: usize = 0;
        let mut rest = text.as_str();
        while let Some(pos) = rest.find(separator) {
            let start = ci.saturating_add(rest.get(..pos).map_or(0, clen));
            offsets.push(start);
            offsets.push(start.saturating_add(sep_len));
            ci = start.saturating_add(sep_len);
            rest = rest.get(pos.saturating_add(separator.len())..).unwrap_or("");
        }
        let mut lines: Vec<Text> = self.divide(&offsets).into_iter().filter(|l| l.plain != separator).collect();
        if !allow_blank && text.ends_with(separator) {
            lines.pop();
        }
        lines
    }

    /// `split("\n", include_separator=True)` offsets (`match.end()` of each separator).
    fn split_keep(&self, separator: char) -> Vec<Text> {
        if !self.plain.contains(separator) {
            return vec![self.clone()];
        }
        let offsets: Vec<usize> =
            self.plain.chars().enumerate().filter(|&(_, c)| c == separator).map(|(i, _)| i.saturating_add(1)).collect();
        let lines = self.divide(&offsets);
        // allow_blank=False: drop the blank line after a trailing separator
        let mut lines = lines;
        if self.plain.ends_with(separator) {
            lines.pop();
        }
        lines
    }

    /// `divide(offsets)`
    pub(crate) fn divide(&self, offsets: &[usize]) -> Vec<Text> {
        if offsets.is_empty() {
            return vec![self.clone()];
        }
        let text_length = self.len();
        let mut divide_offsets = vec![0usize];
        divide_offsets.extend_from_slice(offsets);
        divide_offsets.push(text_length);
        let line_ranges: Vec<(usize, usize)> = divide_offsets
            .windows(2)
            .filter_map(|w| match w {
                [a, b] => Some((*a, *b)),
                // CATCH-ALL: windows(2) always yields pairs.
                _ => None,
            })
            .collect();
        let mut new_lines: Vec<Text> = line_ranges
            .iter()
            .map(|&(start, end)| Text {
                plain: char_slice(&self.plain, start, end).to_owned(),
                style: self.style.clone(),
                justify: self.justify,
                overflow: self.overflow,
                no_wrap: None,
                end: "\n".to_owned(),
                spans: Vec::new(),
            })
            .collect();
        if self.spans.is_empty() {
            return new_lines;
        }
        let line_count = to_i(line_ranges.len());
        let range_at = |i: i64| -> Option<(i64, i64)> {
            usize::try_from(i).ok().and_then(|i| line_ranges.get(i)).map(|&(a, b)| (to_i(a), to_i(b)))
        };
        for span in &self.spans {
            let (span_start, span_end) = (to_i(span.start), to_i(span.end));
            let mut lower_bound: i64 = 0;
            let mut upper_bound: i64 = line_count;
            let mut start_line_no = lower_bound.saturating_add(upper_bound).div_euclid(2);
            while let Some((line_start, line_end)) = range_at(start_line_no) {
                if span_start < line_start {
                    upper_bound = start_line_no.saturating_sub(1);
                } else if span_start > line_end {
                    lower_bound = start_line_no.saturating_add(1);
                } else {
                    break;
                }
                start_line_no = lower_bound.saturating_add(upper_bound).div_euclid(2);
            }
            let line_end = range_at(start_line_no).map_or(0, |r| r.1);
            let end_line_no = if span_end < line_end {
                start_line_no
            } else {
                let mut end_line_no = start_line_no;
                lower_bound = start_line_no;
                upper_bound = line_count;
                while let Some((line_start, le)) = range_at(end_line_no) {
                    if span_end < line_start {
                        upper_bound = end_line_no.saturating_sub(1);
                    } else if span_end > le {
                        lower_bound = end_line_no.saturating_add(1);
                    } else {
                        break;
                    }
                    end_line_no = lower_bound.saturating_add(upper_bound).div_euclid(2);
                }
                end_line_no
            };
            let mut line_no = start_line_no;
            while line_no <= end_line_no {
                if let Some((line_start, le)) = range_at(line_no) {
                    let new_start = span_start.saturating_sub(line_start).max(0);
                    let new_end = span_end.saturating_sub(line_start).min(le.saturating_sub(line_start));
                    if new_end > new_start
                        && let Some(line) = usize::try_from(line_no).ok().and_then(|i| new_lines.get_mut(i))
                    {
                        line.spans.push(Span {
                            start: usize::try_from(new_start).unwrap_or(0),
                            end: usize::try_from(new_end).unwrap_or(0),
                            style: span.style.clone(),
                        });
                    }
                }
                line_no = line_no.saturating_add(1);
            }
        }
        new_lines
    }

    /// `right_crop(amount)`
    fn right_crop(&mut self, amount: usize) {
        let max_offset = self.len().saturating_sub(amount);
        self.spans = self
            .spans
            .iter()
            .filter(|s| s.start < max_offset)
            .map(|s| {
                if s.end < max_offset {
                    s.clone()
                } else {
                    Span { start: s.start, end: s.end.min(max_offset), style: s.style.clone() }
                }
            })
            .collect();
        // self.plain[:-amount] (an amount of 0 empties the text, as in Python)
        let neg = to_i(amount).saturating_neg();
        self.plain = py_str_slice(&self.plain, None, Some(neg)).to_owned();
    }

    /// `rstrip()`
    fn rstrip(&mut self) {
        let stripped = py_str::rstrip(&self.plain).to_owned();
        self.set_plain(&stripped);
    }

    /// `rstrip_end(size)`
    fn rstrip_end(&mut self, size: i64) {
        let text_length = to_i(self.len());
        if text_length > size {
            let excess = text_length.saturating_sub(size);
            // `\s+$`: the trailing run of whitespace
            let whitespace_count = to_i(self.plain.chars().rev().take_while(|&c| py_str::is_space(c)).count());
            if whitespace_count > 0 {
                self.right_crop(usize::try_from(whitespace_count.min(excess)).unwrap_or(0));
            }
        }
    }

    /// `truncate(max_width, overflow, pad)`
    pub(crate) fn truncate(&mut self, max_width: i64, overflow: Option<Overflow>, pad: bool) {
        let overflow = overflow.or(self.overflow).unwrap_or(Overflow::Fold);
        if overflow != Overflow::Ignore {
            let length = cell_len_i(&self.plain);
            if length > max_width {
                let new = if overflow == Overflow::Ellipsis {
                    format!("{}…", set_cell_size(&self.plain, max_width.saturating_sub(1)))
                } else {
                    set_cell_size(&self.plain, max_width)
                };
                self.set_plain(&new);
            }
            if pad && length < max_width {
                let spaces = usize::try_from(max_width.saturating_sub(length)).unwrap_or(0);
                self.plain.push_str(&" ".repeat(spaces));
            }
        }
    }

    /// `pad_left(count)`
    fn pad_left(&mut self, count: i64) {
        if count != 0 {
            let n = usize::try_from(count).unwrap_or(0);
            let new = format!("{}{}", " ".repeat(n), self.plain);
            self.set_plain(&new);
            for s in &mut self.spans {
                s.start = usize::try_from(to_i(s.start).saturating_add(count)).unwrap_or(0);
                s.end = usize::try_from(to_i(s.end).saturating_add(count)).unwrap_or(0);
            }
        }
    }

    /// `pad_right(count)`
    fn pad_right(&mut self, count: i64) {
        if count != 0 {
            let n = usize::try_from(count).unwrap_or(0);
            let new = format!("{}{}", self.plain, " ".repeat(n));
            self.set_plain(&new);
        }
    }

    /// `extend_style(spaces)`
    fn extend_style(&mut self, spaces: usize) {
        if spaces == 0 {
            return;
        }
        let end_offset = self.len();
        for s in &mut self.spans {
            if s.end >= end_offset {
                s.end = s.end.saturating_add(spaces);
            }
        }
        self.plain.push_str(&" ".repeat(spaces));
    }

    /// `expand_tabs(tab_size)`
    fn expand_tabs(&mut self, tab_size: usize) {
        if !self.plain.contains('\t') {
            return;
        }
        let mut new_text: Vec<Text> = Vec::new();
        for line in self.split_keep('\n') {
            if !line.plain.contains('\t') {
                new_text.push(line);
            } else {
                let mut cell_position: usize = 0;
                for mut part in line.split_keep('\t') {
                    if part.plain.ends_with('\t') {
                        part.plain.pop();
                        part.plain.push(' ');
                        cell_position = cell_position.saturating_add(cell_len(&part.plain));
                        let tab_remainder = cell_position.checked_rem(tab_size).unwrap_or(0);
                        if tab_remainder != 0 {
                            let spaces = tab_size.saturating_sub(tab_remainder);
                            part.extend_style(spaces);
                            cell_position = cell_position.saturating_add(spaces);
                        }
                    } else {
                        cell_position = cell_position.saturating_add(cell_len(&part.plain));
                    }
                    new_text.push(part);
                }
            }
        }
        let result = Text::new("", StyleRef::empty()).join(&new_text);
        self.plain = result.plain;
        self.spans = result.spans;
    }

    /// `get_style_at_offset(console, offset)`
    fn style_at_offset(&self, offset: i64) -> Result<Style, RichError> {
        let offset = if offset < 0 { to_i(self.len()).saturating_add(offset) } else { offset };
        let mut style = super::style::get_style(&self.style)?;
        for s in &self.spans {
            if to_i(s.end) > offset && offset >= to_i(s.start) {
                style = style.add(&get_style_or_null_default(&s.style)?);
            }
        }
        Ok(style)
    }

    /// `wrap(console, width, justify, overflow, tab_size, no_wrap)`
    pub(crate) fn wrap(
        &self,
        width: i64,
        justify: Option<Justify>,
        overflow: Option<Overflow>,
        tab_size: usize,
        no_wrap: Option<bool>,
    ) -> Result<Vec<Text>, RichError> {
        let wrap_justify = justify.or(self.justify).unwrap_or(Justify::Default);
        let wrap_overflow = overflow.or(self.overflow).unwrap_or(Overflow::Fold);
        let no_wrap = no_wrap.or(self.no_wrap).unwrap_or(false) || overflow == Some(Overflow::Ignore);
        let mut lines: Vec<Text> = Vec::new();
        for mut line in self.split("\n", true) {
            if line.plain.contains('\t') {
                line.expand_tabs(tab_size);
            }
            let mut new_lines = if no_wrap {
                vec![line]
            } else {
                let offsets = divide_line(&line.plain, width, wrap_overflow == Overflow::Fold);
                line.divide(&offsets)
            };
            for l in &mut new_lines {
                l.rstrip_end(width);
            }
            justify_lines(&mut new_lines, width, wrap_justify, wrap_overflow)?;
            for l in &mut new_lines {
                l.truncate(width, Some(wrap_overflow), false);
            }
            lines.extend(new_lines);
        }
        Ok(lines)
    }

    /// `render(console, end)`
    pub(crate) fn render(&self, end: &str) -> Result<Vec<Segment>, RichError> {
        let text = &self.plain;
        let mut out = Vec::new();
        if self.spans.is_empty() {
            out.push(Segment::plain(text.clone()));
            if !end.is_empty() {
                out.push(Segment::plain(end));
            }
            return Ok(out);
        }
        let mut style_map: Vec<Style> = Vec::with_capacity(self.spans.len().saturating_add(1));
        style_map.push(get_style_or_null(&self.style)?);
        for span in &self.spans {
            style_map.push(get_style_or_null(&span.style)?);
        }
        let mut events: Vec<(usize, bool, usize)> =
            Vec::with_capacity(self.spans.len().saturating_mul(2).saturating_add(2));
        events.push((0, false, 0));
        for (i, span) in self.spans.iter().enumerate() {
            events.push((span.start, false, i.saturating_add(1)));
        }
        for (i, span) in self.spans.iter().enumerate() {
            events.push((span.end, true, i.saturating_add(1)));
        }
        events.push((self.len(), true, 0));
        events.sort_by_key(|&(offset, leaving, _)| (offset, leaving));
        let mut stack: Vec<usize> = Vec::new();
        for pair in events.windows(2) {
            let [(offset, leaving, style_id), (next_offset, _, _)] = pair else { continue };
            if *leaving {
                if let Some(pos) = stack.iter().position(|s| s == style_id) {
                    stack.remove(pos);
                }
            } else {
                stack.push(*style_id);
            }
            if next_offset > offset {
                let mut ids = stack.clone();
                ids.sort_unstable();
                let mut current: Option<Style> = None;
                for id in ids {
                    let s = style_map.get(id).cloned().unwrap_or_else(Style::null);
                    current = Some(match current {
                        None => s,
                        Some(c) => c.add(&s),
                    });
                }
                out.push(Segment::new(char_slice(text, *offset, *next_offset), current.unwrap_or_else(Style::null)));
            }
        }
        if !end.is_empty() {
            out.push(Segment::plain(end));
        }
        Ok(out)
    }

    /// `__rich_measure__`: (min, max) cell widths.
    pub(crate) fn measure(&self) -> (i64, i64) {
        let lines = py_str::splitlines(&self.plain, false);
        let max_text_width = lines.iter().map(|l| cell_len_i(l)).max().unwrap_or(0);
        let words = py_str::split_whitespace(&self.plain);
        let min_text_width = words.iter().map(|w| cell_len_i(w)).max().unwrap_or(max_text_width);
        (min_text_width, max_text_width)
    }

    /// `highlight_regex(regex, style_prefix=prefix)`
    fn highlight_regex(&mut self, re: &Regex, prefix: &str) -> Result<(), RichError> {
        let plain = self.plain.clone();
        let names: Vec<(String, usize)> = re.groupindex().iter().map(|(k, &g)| (k.clone(), g)).collect();
        for m in re.finditer(&plain) {
            let m = m.map_err(RichError::from_re)?;
            for (name, g) in &names {
                if let Some((start, end)) = m.group_span(*g)
                    && end > start
                {
                    self.spans.push(Span { start, end, style: StyleRef::Name(format!("{prefix}{name}")) });
                }
            }
        }
        Ok(())
    }
}

fn get_style_or_null_default(style: &StyleRef) -> Result<Style, RichError> {
    // get_style(span_style, default="") → a syntax error falls back to get_style("") (null)
    get_style_or_null(style)
}

/// `Lines.justify(console, width, justify, overflow)`
fn justify_lines(lines: &mut [Text], width: i64, justify: Justify, overflow: Overflow) -> Result<(), RichError> {
    match justify {
        Justify::Left => {
            for line in lines.iter_mut() {
                line.truncate(width, Some(overflow), true);
            }
        }
        Justify::Center => {
            for line in lines.iter_mut() {
                line.rstrip();
                line.truncate(width, Some(overflow), false);
                line.pad_left(width.saturating_sub(cell_len_i(&line.plain)).div_euclid(2));
                line.pad_right(width.saturating_sub(cell_len_i(&line.plain)));
            }
        }
        Justify::Right => {
            for line in lines.iter_mut() {
                line.rstrip();
                line.truncate(width, Some(overflow), false);
                line.pad_left(width.saturating_sub(cell_len_i(&line.plain)));
            }
        }
        Justify::Full => {
            let n = lines.len();
            for line_index in 0..n {
                if line_index.saturating_add(1) == n {
                    break;
                }
                let Some(line) = lines.get(line_index) else { break };
                let words = line.split(" ", false);
                let words_size = words.iter().map(|w| cell_len_i(&w.plain)).fold(0i64, i64::saturating_add);
                let mut num_spaces = to_i(words.len()).saturating_sub(1);
                let mut spaces: Vec<i64> = vec![1; usize::try_from(num_spaces).unwrap_or(0)];
                let mut index: usize = 0;
                if !spaces.is_empty() {
                    while words_size.saturating_add(num_spaces) < width {
                        let at = spaces.len().saturating_sub(index).saturating_sub(1);
                        if let Some(s) = spaces.get_mut(at) {
                            *s = s.saturating_add(1);
                        }
                        num_spaces = num_spaces.saturating_add(1);
                        index = index.saturating_add(1).checked_rem(spaces.len()).unwrap_or(0);
                    }
                }
                let mut tokens: Vec<Text> = Vec::new();
                for (index, word) in words.iter().enumerate() {
                    tokens.push(word.clone());
                    if let Some(&count) = spaces.get(index) {
                        let style = word.style_at_offset(-1)?;
                        let next_style = match words.get(index.saturating_add(1)) {
                            Some(next) => next.style_at_offset(0)?,
                            None => Style::null(),
                        };
                        let space_style = if style == next_style { StyleRef::Style(style) } else { line.style.clone() };
                        tokens.push(Text::new(&" ".repeat(usize::try_from(count).unwrap_or(0)), space_style));
                    }
                }
                let joined = Text::new("", StyleRef::empty()).join(&tokens);
                if let Some(slot) = lines.get_mut(line_index) {
                    *slot = joined;
                }
            }
        }
        Justify::Default => {}
    }
    Ok(())
}

/// `rich._wrap.words`: `\s*\S+\s*` matches as (start, end, word) in code points.
fn words(text: &str) -> Vec<(usize, usize, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut pos: usize = 0;
    loop {
        let start = pos;
        let mut i = pos;
        while chars.get(i).is_some_and(|&c| py_str::is_space(c)) {
            i = i.saturating_add(1);
        }
        let word_start = i;
        while chars.get(i).is_some_and(|&c| !py_str::is_space(c)) {
            i = i.saturating_add(1);
        }
        if i == word_start {
            break;
        }
        while chars.get(i).is_some_and(|&c| py_str::is_space(c)) {
            i = i.saturating_add(1);
        }
        out.push((start, i, chars.get(start..i).map(|s| s.iter().collect()).unwrap_or_default()));
        pos = i;
    }
    out
}

/// `rich._wrap.divide_line(text, width, fold)`
pub(crate) fn divide_line(text: &str, width: i64, fold: bool) -> Vec<usize> {
    let mut break_positions = Vec::new();
    let mut cell_offset: i64 = 0;
    for (start, _end, word) in words(text) {
        let word_length = cell_len_i(py_str::rstrip(&word));
        let remaining_space = width.saturating_sub(cell_offset);
        if remaining_space >= word_length {
            cell_offset = cell_offset.saturating_add(cell_len_i(&word));
        } else if word_length > width {
            if fold {
                let folded = chop_cells(&word, width);
                let mut start = start;
                let n = folded.len();
                for (i, line) in folded.iter().enumerate() {
                    if start != 0 {
                        break_positions.push(start);
                    }
                    if i.saturating_add(1) == n {
                        cell_offset = cell_len_i(line);
                    } else {
                        start = start.saturating_add(clen(line));
                    }
                }
            } else {
                if start != 0 {
                    break_positions.push(start);
                }
                cell_offset = cell_len_i(&word);
            }
        } else if cell_offset != 0 && start != 0 {
            break_positions.push(start);
            cell_offset = cell_len_i(&word);
        }
    }
    break_positions
}

// ---------------------------------------------------------------------------
// emoji, markup, highlighter
// ---------------------------------------------------------------------------

fn compile(pattern: &str, flags: Flags) -> Result<Regex, py_re::ReError> {
    py_re::compile(pattern, flags)
}

/// `_emoji_replace`'s `_emoji_sub` pattern.
// Python reference: rich/_emoji_replace.py:15
static EMOJI_RE: LazyLock<Result<Regex, py_re::ReError>> =
    LazyLock::new(|| compile("(:(\\S*?)(?:(?:\\-)(emoji|text))?:)", Flags::NONE));

/// `markup.RE_TAGS` (`re.VERBOSE`).
// Python reference: rich/markup.py:12
static RE_TAGS: LazyLock<Result<Regex, py_re::ReError>> =
    LazyLock::new(|| compile("((\\\\*)\\[([a-z#/@][^[]*?)])", Flags::VERBOSE));

/// `ReprHighlighter.highlights`
// Python reference: rich/highlighter.py:80
const REPR_HIGHLIGHTS: [&str; 4] = [
    "(?P<tag_start><)(?P<tag_name>[-\\w.:|]*)(?P<tag_contents>[\\w\\W]*)(?P<tag_end>>)",
    "(?P<attrib_name>[\\w_]{1,50})=(?P<attrib_value>\"?[\\w_]+\"?)?",
    "(?P<brace>[][{}()])",
    concat!(
        "(?P<ipv4>[0-9]{1,3}\\.[0-9]{1,3}\\.[0-9]{1,3}\\.[0-9]{1,3})",
        "|(?P<ipv6>([A-Fa-f0-9]{1,4}::?){1,7}[A-Fa-f0-9]{1,4})",
        "|(?P<eui64>(?:[0-9A-Fa-f]{1,2}-){7}[0-9A-Fa-f]{1,2}|(?:[0-9A-Fa-f]{1,2}:){7}[0-9A-Fa-f]{1,2}|(?:[0-9A-Fa-f]{4}\\.){3}[0-9A-Fa-f]{4})",
        "|(?P<eui48>(?:[0-9A-Fa-f]{1,2}-){5}[0-9A-Fa-f]{1,2}|(?:[0-9A-Fa-f]{1,2}:){5}[0-9A-Fa-f]{1,2}|(?:[0-9A-Fa-f]{4}\\.){2}[0-9A-Fa-f]{4})",
        "|(?P<uuid>[a-fA-F0-9]{8}-[a-fA-F0-9]{4}-[a-fA-F0-9]{4}-[a-fA-F0-9]{4}-[a-fA-F0-9]{12})",
        "|(?P<call>[\\w.]*?)\\(",
        "|\\b(?P<bool_true>True)\\b|\\b(?P<bool_false>False)\\b|\\b(?P<none>None)\\b",
        "|(?P<ellipsis>\\.\\.\\.)",
        "|(?P<number_complex>(?<!\\w)(?:\\-?[0-9]+\\.?[0-9]*(?:e[-+]?\\d+?)?)(?:[-+](?:[0-9]+\\.?[0-9]*(?:e[-+]?\\d+)?))?j)",
        "|(?P<number>(?<!\\w)\\-?[0-9]+\\.?[0-9]*(e[-+]?\\d+?)?\\b|0x[0-9a-fA-F]*)",
        "|(?P<path>\\B(/[-\\w._+]+)*\\/)(?P<filename>[-\\w._+]*)?",
        "|(?<![\\\\\\w])(?P<str>b?'''.*?(?<!\\\\)'''|b?'.*?(?<!\\\\)'|b?\\\"\\\"\\\".*?(?<!\\\\)\\\"\\\"\\\"|b?\\\".*?(?<!\\\\)\\\")",
        "|(?P<url>(file|https|http|ws|wss)://[-0-9a-zA-Z$_+!`(),.?/;:&=%#~@]*)",
    ),
];

static REPR_RES: LazyLock<Vec<Result<Regex, py_re::ReError>>> =
    LazyLock::new(|| REPR_HIGHLIGHTS.iter().map(|p| compile(p, Flags::NONE)).collect());

fn regex(r: &'static LazyLock<Result<Regex, py_re::ReError>>) -> Result<&'static Regex, RichError> {
    r.as_ref().map_err(|e| RichError::from_re(e.clone()))
}

/// `_emoji_replace(text)` (no default variant).
pub(crate) fn emoji_replace(text: &str) -> Result<String, RichError> {
    let re = regex(&EMOJI_RE)?;
    re.sub_with(text, 0, |m| {
        let code = m.group(1).unwrap_or("");
        let name = py_str::lower(m.group(2).unwrap_or(""));
        let variant = match m.group(3) {
            Some("text") => "\u{FE0E}",
            Some("emoji") => "\u{FE0F}",
            // CATCH-ALL: no variant suffix.
            _ => "",
        };
        match EMOJI.binary_search_by(|(k, _)| (*k).cmp(name.as_str())).ok().and_then(|i| EMOJI.get(i)) {
            Some((_, emoji)) => format!("{emoji}{variant}"),
            None => code.to_owned(),
        }
    })
    .map_err(RichError::from_re)
}

/// A markup tag: `name`, optional `=parameters`.
#[derive(Clone, Debug)]
struct Tag {
    name: String,
    parameters: Option<String>,
}

impl Tag {
    /// `str(tag)`
    fn style_string(&self) -> String {
        match &self.parameters {
            None => self.name.clone(),
            Some(p) => format!("{} {p}", self.name),
        }
    }

    /// `tag.markup`
    fn markup(&self) -> String {
        match &self.parameters {
            None => format!("[{}]", self.name),
            Some(p) => format!("[{}={p}]", self.name),
        }
    }
}

enum Piece {
    Text(String),
    Tag(usize, Tag),
}

/// `markup._parse(markup)`
fn parse_markup(markup: &str) -> Result<Vec<Piece>, RichError> {
    let re = regex(&RE_TAGS)?;
    let mut out = Vec::new();
    let mut position: usize = 0;
    for m in re.finditer(markup) {
        let m = m.map_err(RichError::from_re)?;
        let full_text = m.group(1).unwrap_or("");
        let escapes = m.group(2).unwrap_or("");
        let tag_text = m.group(3).unwrap_or("");
        let (mut start, end) = m.span();
        if start > position {
            out.push(Piece::Text(char_slice(markup, position, start).to_owned()));
        }
        if !escapes.is_empty() {
            let n = clen(escapes);
            let (backslashes, escaped) = (n / 2, n % 2);
            if backslashes > 0 {
                out.push(Piece::Text("\\".repeat(backslashes)));
                start = start.saturating_add(backslashes.saturating_mul(2));
            }
            if escaped > 0 {
                out.push(Piece::Text(char_slice(full_text, n, usize::MAX).to_owned()));
                position = end;
                continue;
            }
        }
        let (name, parameters) = match tag_text.split_once('=') {
            Some((n, p)) => (n.to_owned(), Some(p.to_owned())),
            None => (tag_text.to_owned(), None),
        };
        out.push(Piece::Tag(start, Tag { name, parameters }));
        position = end;
    }
    if position < clen(markup) {
        out.push(Piece::Text(char_slice(markup, position, usize::MAX).to_owned()));
    }
    Ok(out)
}

/// `rich.markup.render(markup, style, emoji)`
pub(crate) fn render_markup(markup: &str, style: StyleRef, emoji: bool) -> Result<Text, RichError> {
    if !markup.contains('[') {
        let t = if emoji { emoji_replace(markup)? } else { markup.to_owned() };
        return Ok(Text::new(&t, style));
    }
    let mut text = Text::new("", style);
    let mut style_stack: Vec<(usize, Tag)> = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    for piece in parse_markup(markup)? {
        match piece {
            Piece::Text(plain) => {
                let plain = plain.replace("\\[", "[");
                let plain = if emoji { emoji_replace(&plain)? } else { plain };
                text.append_str(&plain, None);
            }
            Piece::Tag(position, tag) => {
                if let Some(rest) = tag.name.strip_prefix('/') {
                    let style_name = py_str::strip(rest);
                    let (start, open_tag) = if style_name.is_empty() {
                        style_stack.pop().ok_or_else(|| {
                            RichError::rich(
                                "MarkupError",
                                format!("closing tag '[/]' at position {position} has nothing to close"),
                            )
                        })?
                    } else {
                        let style_name = Style::normalize(style_name)?;
                        match style_stack.iter().rposition(|(_, t)| t.name == style_name) {
                            Some(i) => style_stack.remove(i),
                            None => {
                                return Err(RichError::rich(
                                    "MarkupError",
                                    format!(
                                        "closing tag '{}' at position {position} doesn't match any open tag",
                                        tag.markup()
                                    ),
                                ));
                            }
                        }
                    };
                    if open_tag.name.starts_with('@') {
                        // Meta handlers: no visible effect; the parameters are not
                        // evaluated (`literal_eval`), see the accepted differences.
                        spans.push(Span { start, end: text.len(), style: StyleRef::Style(Style::meta_only()) });
                    } else {
                        spans.push(Span { start, end: text.len(), style: StyleRef::Name(open_tag.style_string()) });
                    }
                } else {
                    let normalized = Tag { name: Style::normalize(&tag.name)?, parameters: tag.parameters };
                    style_stack.push((text.len(), normalized));
                }
            }
        }
    }
    let text_length = text.len();
    while let Some((start, tag)) = style_stack.pop() {
        let style = tag.style_string();
        if !style.is_empty() {
            spans.push(Span { start, end: text_length, style: StyleRef::Name(style) });
        }
    }
    spans.reverse();
    spans.sort_by_key(|s| s.start);
    text.spans = spans;
    Ok(text)
}

/// `ReprHighlighter()(text)`: a new `Text` with highlight spans.
pub(crate) fn repr_highlight(plain: &str) -> Result<Text, RichError> {
    let mut text = Text::new(plain, StyleRef::empty());
    for re in REPR_RES.iter() {
        let re = re.as_ref().map_err(|e| RichError::from_re(e.clone()))?;
        text.highlight_regex(re, "repr.")?;
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divide_line_matches_python() {
        assert_eq!(divide_line("hello world", 5, true), vec![6]);
        assert_eq!(divide_line("abcdefghij", 4, true), vec![4, 8]);
        assert!(divide_line("", 4, true).is_empty());
    }

    #[test]
    fn markup_spans() {
        let Ok(t) = render_markup("[bold]a[/bold] b", StyleRef::empty(), true) else { panic!("markup") };
        assert_eq!(t.plain(), "a b");
        assert_eq!(t.spans.len(), 1);
        let Err(e) = render_markup("x [/bold]", StyleRef::empty(), true) else { panic!("error expected") };
        assert_eq!(
            e.to_string(),
            "rich.errors.MarkupError: closing tag '[/bold]' at position 2 doesn't match any open tag"
        );
    }
}
