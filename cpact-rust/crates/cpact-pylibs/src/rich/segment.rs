// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `rich.segment.Segment` (13.9.4): styled text pieces and the line operations the
//! table and console use. Control segments never occur in CPACT's output.

use super::cells::{cell_len_i, set_cell_size};
use super::style::Style;

/// `Segment(text, style)`; a null style stands for `None`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Segment {
    pub(crate) text: String,
    pub(crate) style: Style,
}

impl Segment {
    pub(crate) fn new(text: impl Into<String>, style: Style) -> Self {
        Segment { text: text.into(), style }
    }

    pub(crate) fn plain(text: impl Into<String>) -> Self {
        Segment { text: text.into(), style: Style::null() }
    }

    /// `Segment.line()`
    pub(crate) fn line() -> Self {
        Segment::plain("\n")
    }

    /// `Segment.cell_length`
    pub(crate) fn cell_length(&self) -> i64 {
        cell_len_i(&self.text)
    }
}

/// `Segment.apply_style(segments, style)`: `style + segment.style` when `style` is truthy.
pub(crate) fn apply_style(segments: Vec<Segment>, style: &Style) -> Vec<Segment> {
    if !style.is_truthy() {
        return segments;
    }
    segments.into_iter().map(|s| Segment { style: style.add(&s.style), text: s.text }).collect()
}

/// `Segment.split_and_crop_lines(segments, length, style, pad, include_new_lines)`
pub(crate) fn split_and_crop_lines(
    segments: Vec<Segment>,
    length: i64,
    style: &Style,
    pad: bool,
    include_new_lines: bool,
) -> Vec<Vec<Segment>> {
    let mut out = Vec::new();
    let mut line: Vec<Segment> = Vec::new();
    for segment in segments {
        if segment.text.contains('\n') {
            let mut text = segment.text.as_str();
            while !text.is_empty() {
                let (part, rest, had_newline) = match text.split_once('\n') {
                    Some((a, b)) => (a, b, true),
                    None => (text, "", false),
                };
                if !part.is_empty() {
                    line.push(Segment::new(part, segment.style.clone()));
                }
                if had_newline {
                    let mut cropped = adjust_line_length(&line, length, style, pad);
                    if include_new_lines {
                        cropped.push(Segment::line());
                    }
                    out.push(cropped);
                    line.clear();
                }
                text = rest;
            }
        } else {
            line.push(segment);
        }
    }
    if !line.is_empty() {
        out.push(adjust_line_length(&line, length, style, pad));
    }
    out
}

/// `Segment.adjust_line_length(line, length, style, pad)`
pub(crate) fn adjust_line_length(line: &[Segment], length: i64, style: &Style, pad: bool) -> Vec<Segment> {
    let line_length = line.iter().map(Segment::cell_length).fold(0i64, i64::saturating_add);
    if line_length < length {
        let mut new_line = line.to_vec();
        if pad {
            let n = usize::try_from(length.saturating_sub(line_length)).unwrap_or(0);
            new_line.push(Segment::new(" ".repeat(n), style.clone()));
        }
        new_line
    } else if line_length > length {
        let mut new_line = Vec::new();
        let mut line_length: i64 = 0;
        for segment in line {
            let segment_length = segment.cell_length();
            if line_length.saturating_add(segment_length) < length {
                new_line.push(segment.clone());
                line_length = line_length.saturating_add(segment_length);
            } else {
                let text = set_cell_size(&segment.text, length.saturating_sub(line_length));
                new_line.push(Segment::new(text, segment.style.clone()));
                break;
            }
        }
        new_line
    } else {
        line.to_vec()
    }
}

/// `Segment.set_shape(lines, width, height)`: never drops lines (rich overwrites its
/// own `lines[:height]` slice with every line).
pub(crate) fn set_shape(lines: &[Vec<Segment>], width: i64, height: i64) -> Vec<Vec<Segment>> {
    let height = if height == 0 { i64::try_from(lines.len()).unwrap_or(i64::MAX) } else { height };
    let blank = vec![Segment::plain(" ".repeat(usize::try_from(width).unwrap_or(0)))];
    let mut shaped: Vec<Vec<Segment>> =
        lines.iter().map(|l| adjust_line_length(l, width, &Style::null(), true)).collect();
    while i64::try_from(shaped.len()).unwrap_or(i64::MAX) < height {
        shaped.push(blank.clone());
    }
    shaped
}

/// Vertical alignment for `align_top` / `align_middle` / `align_bottom`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerticalAlign {
    /// `"top"`
    Top,
    /// `"middle"`
    Middle,
    /// `"bottom"`
    Bottom,
}

/// `Segment.align_top/align_middle/align_bottom(lines, width, height, style)`
pub(crate) fn align_lines(
    lines: &[Vec<Segment>],
    vertical: VerticalAlign,
    width: i64,
    height: i64,
    style: &Style,
) -> Vec<Vec<Segment>> {
    let len = i64::try_from(lines.len()).unwrap_or(i64::MAX);
    let extra_lines = height.saturating_sub(len);
    if extra_lines == 0 {
        return lines.to_vec();
    }
    let keep = usize::try_from(height.max(0)).unwrap_or(0);
    let kept: Vec<Vec<Segment>> = lines.iter().take(keep).cloned().collect();
    let blank = vec![Segment::new(" ".repeat(usize::try_from(width).unwrap_or(0)), style.clone())];
    let extra = usize::try_from(extra_lines).unwrap_or(0);
    let (top, bottom) = match vertical {
        VerticalAlign::Top => (0, extra),
        VerticalAlign::Bottom => (extra, 0),
        VerticalAlign::Middle => (extra / 2, extra.saturating_sub(extra / 2)),
    };
    let mut out = vec![blank.clone(); top];
    out.extend(kept);
    out.extend(std::iter::repeat_n(blank, bottom));
    out
}
