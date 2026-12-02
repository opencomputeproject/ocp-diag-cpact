// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `rich.box`, `rich.table`, `rich.padding`, `rich.measure` and `rich._ratio` (13.9.4):
//! the table layout CPACT's `ScorePrinter.build_table` uses (`Table(box=HEAVY_HEAD)`,
//! string cells, column `style`/`justify`/`no_wrap`), plus the column and table options
//! that change layout (`width`, `min_width`, `max_width`, `overflow`, `vertical`, `ratio`,
//! `expand`, `show_lines`, `show_header`, `show_edge`, `padding`, `pad_edge`,
//! `collapse_padding`, `leading`). Titles, captions, footers and row styles are not used
//! by CPACT and are not ported.

use super::RichError;
use super::console::{Console, Options};
use super::segment::{Segment, VerticalAlign, align_lines, apply_style, set_shape, split_and_crop_lines};
use super::style::{Style, StyleRef, get_style};
use super::text::{Justify, Overflow};

/// The `rich.box` constants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoxKind {
    /// `box.ASCII`
    Ascii,
    /// `box.ASCII2`
    Ascii2,
    /// `box.ASCII_DOUBLE_HEAD`
    AsciiDoubleHead,
    /// `box.SQUARE`
    Square,
    /// `box.SQUARE_DOUBLE_HEAD`
    SquareDoubleHead,
    /// `box.MINIMAL`
    Minimal,
    /// `box.MINIMAL_HEAVY_HEAD`
    MinimalHeavyHead,
    /// `box.MINIMAL_DOUBLE_HEAD`
    MinimalDoubleHead,
    /// `box.SIMPLE`
    Simple,
    /// `box.SIMPLE_HEAD`
    SimpleHead,
    /// `box.SIMPLE_HEAVY`
    SimpleHeavy,
    /// `box.HORIZONTALS`
    Horizontals,
    /// `box.ROUNDED`
    Rounded,
    /// `box.HEAVY`
    Heavy,
    /// `box.HEAVY_EDGE`
    HeavyEdge,
    /// `box.HEAVY_HEAD`
    HeavyHead,
    /// `box.DOUBLE`
    Double,
    /// `box.DOUBLE_EDGE`
    DoubleEdge,
    /// `box.MARKDOWN`
    Markdown,
}

impl BoxKind {
    /// Parse a `rich.box` constant name (`"HEAVY_HEAD"`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "ASCII" => BoxKind::Ascii,
            "ASCII2" => BoxKind::Ascii2,
            "ASCII_DOUBLE_HEAD" => BoxKind::AsciiDoubleHead,
            "SQUARE" => BoxKind::Square,
            "SQUARE_DOUBLE_HEAD" => BoxKind::SquareDoubleHead,
            "MINIMAL" => BoxKind::Minimal,
            "MINIMAL_HEAVY_HEAD" => BoxKind::MinimalHeavyHead,
            "MINIMAL_DOUBLE_HEAD" => BoxKind::MinimalDoubleHead,
            "SIMPLE" => BoxKind::Simple,
            "SIMPLE_HEAD" => BoxKind::SimpleHead,
            "SIMPLE_HEAVY" => BoxKind::SimpleHeavy,
            "HORIZONTALS" => BoxKind::Horizontals,
            "ROUNDED" => BoxKind::Rounded,
            "HEAVY" => BoxKind::Heavy,
            "HEAVY_EDGE" => BoxKind::HeavyEdge,
            "HEAVY_HEAD" => BoxKind::HeavyHead,
            "DOUBLE" => BoxKind::Double,
            "DOUBLE_EDGE" => BoxKind::DoubleEdge,
            "MARKDOWN" => BoxKind::Markdown,
            _ => return None,
        })
    }

    /// The box definition (8 lines of 4 characters) and its `ascii` flag.
    // Python reference: rich/box.py:197
    fn definition(self) -> (&'static str, bool) {
        match self {
            BoxKind::Ascii => ("+--+\n| ||\n|-+|\n| ||\n|-+|\n|-+|\n| ||\n+--+\n", true),
            BoxKind::Ascii2 => ("+-++\n| ||\n+-++\n| ||\n+-++\n+-++\n| ||\n+-++\n", true),
            BoxKind::AsciiDoubleHead => ("+-++\n| ||\n+=++\n| ||\n+-++\n+-++\n| ||\n+-++\n", true),
            BoxKind::Square => ("┌─┬┐\n│ ││\n├─┼┤\n│ ││\n├─┼┤\n├─┼┤\n│ ││\n└─┴┘\n", false),
            BoxKind::SquareDoubleHead => ("┌─┬┐\n│ ││\n╞═╪╡\n│ ││\n├─┼┤\n├─┼┤\n│ ││\n└─┴┘\n", false),
            BoxKind::Minimal => ("  ╷ \n  │ \n╶─┼╴\n  │ \n╶─┼╴\n╶─┼╴\n  │ \n  ╵ \n", false),
            BoxKind::MinimalHeavyHead => ("  ╷ \n  │ \n╺━┿╸\n  │ \n╶─┼╴\n╶─┼╴\n  │ \n  ╵ \n", false),
            BoxKind::MinimalDoubleHead => ("  ╷ \n  │ \n ═╪ \n  │ \n ─┼ \n ─┼ \n  │ \n  ╵ \n", false),
            BoxKind::Simple => ("    \n    \n ── \n    \n    \n ── \n    \n    \n", false),
            BoxKind::SimpleHead => ("    \n    \n ── \n    \n    \n    \n    \n    \n", false),
            BoxKind::SimpleHeavy => ("    \n    \n ━━ \n    \n    \n ━━ \n    \n    \n", false),
            BoxKind::Horizontals => (" ── \n    \n ── \n    \n ── \n ── \n    \n ── \n", false),
            BoxKind::Rounded => ("╭─┬╮\n│ ││\n├─┼┤\n│ ││\n├─┼┤\n├─┼┤\n│ ││\n╰─┴╯\n", false),
            BoxKind::Heavy => ("┏━┳┓\n┃ ┃┃\n┣━╋┫\n┃ ┃┃\n┣━╋┫\n┣━╋┫\n┃ ┃┃\n┗━┻┛\n", false),
            BoxKind::HeavyEdge => ("┏━┯┓\n┃ │┃\n┠─┼┨\n┃ │┃\n┠─┼┨\n┠─┼┨\n┃ │┃\n┗━┷┛\n", false),
            BoxKind::HeavyHead => ("┏━┳┓\n┃ ┃┃\n┡━╇┩\n│ ││\n├─┼┤\n├─┼┤\n│ ││\n└─┴┘\n", false),
            BoxKind::Double => ("╔═╦╗\n║ ║║\n╠═╬╣\n║ ║║\n╠═╬╣\n╠═╬╣\n║ ║║\n╚═╩╝\n", false),
            BoxKind::DoubleEdge => ("╔═╤╗\n║ │║\n╟─┼╢\n║ │║\n╟─┼╢\n╟─┼╢\n║ │║\n╚═╧╝\n", false),
            BoxKind::Markdown => ("    \n| ||\n|-||\n| ||\n|-||\n|-||\n| ||\n    \n", true),
        }
    }

    /// `Box.substitute(options, safe)`
    fn substitute(self, legacy_windows: bool, ascii_only: bool, safe: bool) -> BoxKind {
        let mut b = self;
        if legacy_windows && safe {
            // LEGACY_WINDOWS_SUBSTITUTIONS
            b = match b {
                BoxKind::Rounded | BoxKind::Heavy | BoxKind::HeavyEdge | BoxKind::HeavyHead => BoxKind::Square,
                BoxKind::MinimalHeavyHead => BoxKind::Minimal,
                BoxKind::SimpleHeavy => BoxKind::Simple,
                other => other,
            };
        }
        if ascii_only && !b.definition().1 {
            b = BoxKind::Ascii;
        }
        b
    }

    /// `Box.get_plain_headed_box()`
    fn plain_headed(self) -> BoxKind {
        match self {
            BoxKind::HeavyHead | BoxKind::SquareDoubleHead => BoxKind::Square,
            BoxKind::MinimalDoubleHead | BoxKind::MinimalHeavyHead => BoxKind::Minimal,
            BoxKind::AsciiDoubleHead => BoxKind::Ascii2,
            other => other,
        }
    }

    fn chars(self) -> BoxChars {
        let (def, _) = self.definition();
        let lines: Vec<Vec<char>> = def.lines().map(|l| l.chars().collect()).collect();
        let at = |line: usize, i: usize| -> String {
            lines.get(line).and_then(|l| l.get(i)).map_or_else(String::new, char::to_string)
        };
        BoxChars {
            top_left: at(0, 0),
            top: at(0, 1),
            top_divider: at(0, 2),
            top_right: at(0, 3),
            head_left: at(1, 0),
            head_vertical: at(1, 2),
            head_right: at(1, 3),
            head_row: [at(2, 0), at(2, 1), at(2, 2), at(2, 3)],
            mid_left: at(3, 0),
            mid_vertical: at(3, 2),
            mid_right: at(3, 3),
            row: [at(4, 0), at(4, 1), at(4, 2), at(4, 3)],
            foot_left: at(6, 0),
            foot_vertical: at(6, 2),
            foot_right: at(6, 3),
            bottom_left: at(7, 0),
            bottom: at(7, 1),
            bottom_divider: at(7, 2),
            bottom_right: at(7, 3),
        }
    }
}

struct BoxChars {
    top_left: String,
    top: String,
    top_divider: String,
    top_right: String,
    head_left: String,
    head_vertical: String,
    head_right: String,
    head_row: [String; 4],
    mid_left: String,
    mid_vertical: String,
    mid_right: String,
    row: [String; 4],
    foot_left: String,
    foot_vertical: String,
    foot_right: String,
    bottom_left: String,
    bottom: String,
    bottom_divider: String,
    bottom_right: String,
}

#[derive(Clone, Copy)]
enum RowLevel {
    Head,
    Row,
    Mid,
}

fn repeat(s: &str, n: i64) -> String {
    s.repeat(usize::try_from(n).unwrap_or(0))
}

impl BoxChars {
    fn edge_line(left: &str, fill: &str, divider: &str, right: &str, widths: &[i64]) -> String {
        let mut out = String::from(left);
        for (i, &w) in widths.iter().enumerate() {
            out.push_str(&repeat(fill, w));
            if i.saturating_add(1) < widths.len() {
                out.push_str(divider);
            }
        }
        out.push_str(right);
        out
    }

    /// `Box.get_top(widths)`
    fn top(&self, widths: &[i64]) -> String {
        Self::edge_line(&self.top_left, &self.top, &self.top_divider, &self.top_right, widths)
    }

    /// `Box.get_bottom(widths)`
    fn bottom(&self, widths: &[i64]) -> String {
        Self::edge_line(&self.bottom_left, &self.bottom, &self.bottom_divider, &self.bottom_right, widths)
    }

    /// `Box.get_row(widths, level, edge)`
    fn row(&self, widths: &[i64], level: RowLevel, edge: bool) -> String {
        let (left, horizontal, cross, right) = match level {
            RowLevel::Head => (&self.head_row[0], &self.head_row[1], &self.head_row[2], &self.head_row[3]),
            RowLevel::Row => (&self.row[0], &self.row[1], &self.row[2], &self.row[3]),
            RowLevel::Mid => (&self.mid_left, &" ".to_owned(), &self.mid_vertical, &self.mid_right),
        };
        let mut out = String::new();
        if edge {
            out.push_str(left);
        }
        for (i, &w) in widths.iter().enumerate() {
            out.push_str(&repeat(horizontal, w));
            if i.saturating_add(1) < widths.len() {
                out.push_str(cross);
            }
        }
        if edge {
            out.push_str(right);
        }
        out
    }
}

/// `Measurement(minimum, maximum)`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Measurement {
    minimum: i64,
    maximum: i64,
}

impl Measurement {
    fn normalize(self) -> Self {
        let minimum = self.minimum.max(0).min(self.maximum);
        Measurement { minimum: minimum.max(0), maximum: minimum.max(self.maximum).max(0) }
    }

    fn with_maximum(self, width: i64) -> Self {
        Measurement { minimum: self.minimum.min(width), maximum: self.maximum.min(width) }
    }

    fn with_minimum(self, width: i64) -> Self {
        let width = width.max(0);
        Measurement { minimum: self.minimum.max(width), maximum: self.maximum.max(width) }
    }

    fn clamp(self, min_width: Option<i64>, max_width: Option<i64>) -> Self {
        let mut m = self;
        if let Some(w) = min_width {
            m = m.with_minimum(w);
        }
        if let Some(w) = max_width {
            m = m.with_maximum(w);
        }
        m
    }
}

/// `ratio_reduce(total, ratios, maximums, values)`
fn ratio_reduce(total: i64, ratios: &[i64], maximums: &[i64], values: &[i64]) -> Vec<i64> {
    let ratios: Vec<i64> = ratios.iter().zip(maximums).map(|(&r, &m)| if m != 0 { r } else { 0 }).collect();
    let mut total_ratio: i64 = ratios.iter().fold(0, |a, &b| a.saturating_add(b));
    if total_ratio == 0 {
        return values.to_vec();
    }
    let mut total_remaining = total;
    let mut result = Vec::with_capacity(values.len());
    for ((&ratio, &maximum), &value) in ratios.iter().zip(maximums).zip(values) {
        if ratio != 0 && total_ratio > 0 {
            let distributed = maximum.min(round_div_half_even(ratio.saturating_mul(total_remaining), total_ratio));
            result.push(value.saturating_sub(distributed));
            total_remaining = total_remaining.saturating_sub(distributed);
            total_ratio = total_ratio.saturating_sub(ratio);
        } else {
            result.push(value);
        }
    }
    result
}

/// `round(num / den)` (ties to even) for `den > 0`.
fn round_div_half_even(num: i64, den: i64) -> i64 {
    let q = num.div_euclid(den);
    let r = num.rem_euclid(den);
    let twice = r.saturating_mul(2);
    if twice > den || (twice == den && q.rem_euclid(2) == 1) { q.saturating_add(1) } else { q }
}

/// `ratio_distribute(total, ratios, minimums)`
fn ratio_distribute(total: i64, ratios: &[i64], minimums: Option<&[i64]>) -> Result<Vec<i64>, RichError> {
    let ratios: Vec<i64> = match minimums {
        Some(m) if !m.is_empty() => ratios.iter().zip(m).map(|(&r, &mn)| if mn != 0 { r } else { 0 }).collect(),
        // CATCH-ALL: no (or empty) minimums leave the ratios unchanged.
        _ => ratios.to_vec(),
    };
    let mut total_ratio: i64 = ratios.iter().fold(0, |a, &b| a.saturating_add(b));
    if total_ratio <= 0 {
        return Err(RichError::builtin("AssertionError", "Sum of ratios must be > 0"));
    }
    let zeros = vec![0i64; ratios.len()];
    let minimums = minimums.unwrap_or(&zeros);
    let mut total_remaining = total;
    let mut out = Vec::with_capacity(ratios.len());
    for (&ratio, &minimum) in ratios.iter().zip(minimums) {
        let distributed = if total_ratio > 0 {
            let num = ratio.saturating_mul(total_remaining);
            // ceil(num / total_ratio)
            minimum.max(num.div_euclid(total_ratio).saturating_add(i64::from(num.rem_euclid(total_ratio) != 0)))
        } else {
            total_remaining
        };
        out.push(distributed);
        total_ratio = total_ratio.saturating_sub(ratio);
        total_remaining = total_remaining.saturating_sub(distributed);
    }
    Ok(out)
}

/// Options of `Table.add_column` (defaults as in rich).
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnOptions {
    /// `header_style`
    pub header_style: Option<String>,
    /// `style`
    pub style: Option<String>,
    /// `justify` (default `"left"`)
    pub justify: Justify,
    /// `vertical` (default `"top"`)
    pub vertical: VerticalAlign,
    /// `overflow` (default `"ellipsis"`)
    pub overflow: Overflow,
    /// `width`
    pub width: Option<i64>,
    /// `min_width`
    pub min_width: Option<i64>,
    /// `max_width`
    pub max_width: Option<i64>,
    /// `ratio`
    pub ratio: Option<i64>,
    /// `no_wrap`
    pub no_wrap: bool,
    /// `highlight` (`None`: the table's)
    pub highlight: Option<bool>,
}

impl Default for ColumnOptions {
    fn default() -> Self {
        Self {
            header_style: None,
            style: None,
            justify: Justify::Left,
            vertical: VerticalAlign::Top,
            overflow: Overflow::Ellipsis,
            width: None,
            min_width: None,
            max_width: None,
            ratio: None,
            no_wrap: false,
            highlight: None,
        }
    }
}

#[derive(Clone, Debug)]
struct Column {
    header: String,
    header_style: String,
    style: String,
    justify: Justify,
    vertical: VerticalAlign,
    overflow: Overflow,
    width: Option<i64>,
    min_width: Option<i64>,
    max_width: Option<i64>,
    ratio: Option<i64>,
    no_wrap: bool,
    highlight: bool,
    index: usize,
    cells: Vec<String>,
}

/// `rich.table.Table` with string cells.
#[derive(Clone, Debug)]
pub struct Table {
    columns: Vec<Column>,
    rows: usize,
    /// `box` (default `HEAVY_HEAD`; `None` for no lines)
    pub box_kind: Option<BoxKind>,
    /// `safe_box` (`None`: the console's, `True`)
    pub safe_box: Option<bool>,
    /// `padding` as (top, right, bottom, left); default `(0, 1)`.
    pub padding: (i64, i64, i64, i64),
    /// `collapse_padding`
    pub collapse_padding: bool,
    /// `pad_edge`
    pub pad_edge: bool,
    /// `expand`
    pub expand: bool,
    /// `width`
    pub width: Option<i64>,
    /// `min_width`
    pub min_width: Option<i64>,
    /// `show_header`
    pub show_header: bool,
    /// `show_edge`
    pub show_edge: bool,
    /// `show_lines`
    pub show_lines: bool,
    /// `leading`
    pub leading: i64,
    /// `style` (default `"none"`)
    pub style: String,
    /// `header_style` (default `"table.header"`)
    pub header_style: String,
    /// `border_style`
    pub border_style: Option<String>,
    /// `highlight`
    pub highlight: bool,
}

impl Default for Table {
    fn default() -> Self {
        Self::new()
    }
}

/// A rendered table cell: its style and the string renderable (wrapped in `Padding`).
struct Cell {
    style: Style,
    text: String,
    padding: Option<(i64, i64, i64, i64)>,
    vertical: VerticalAlign,
}

impl Table {
    /// `Table()` with rich's defaults (`box=HEAVY_HEAD`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            columns: Vec::new(),
            rows: 0,
            box_kind: Some(BoxKind::HeavyHead),
            safe_box: None,
            padding: (0, 1, 0, 1),
            collapse_padding: false,
            pad_edge: true,
            expand: false,
            width: None,
            min_width: None,
            show_header: true,
            show_edge: true,
            show_lines: false,
            leading: 0,
            style: "none".to_owned(),
            header_style: "table.header".to_owned(),
            border_style: None,
            highlight: false,
        }
    }

    /// `Table.add_column(header, **options)`
    pub fn add_column(&mut self, header: &str, options: ColumnOptions) {
        self.columns.push(Column {
            header: header.to_owned(),
            header_style: options.header_style.unwrap_or_default(),
            style: options.style.unwrap_or_default(),
            justify: options.justify,
            vertical: options.vertical,
            overflow: options.overflow,
            width: options.width,
            min_width: options.min_width,
            max_width: options.max_width,
            ratio: options.ratio,
            no_wrap: options.no_wrap,
            highlight: options.highlight.unwrap_or(self.highlight),
            index: self.columns.len(),
            cells: Vec::new(),
        });
    }

    /// `Table.add_row(*renderables)`: `None` cells are blank; extra cells add columns.
    pub fn add_row<S: AsRef<str>>(&mut self, cells: &[Option<S>]) {
        let mut cell_values: Vec<String> =
            cells.iter().map(|c| c.as_ref().map_or_else(String::new, |s| s.as_ref().to_owned())).collect();
        while cell_values.len() < self.columns.len() {
            cell_values.push(String::new());
        }
        for (index, value) in cell_values.into_iter().enumerate() {
            if index == self.columns.len() {
                self.columns.push(Column {
                    header: String::new(),
                    header_style: String::new(),
                    style: String::new(),
                    justify: Justify::Left,
                    vertical: VerticalAlign::Top,
                    overflow: Overflow::Ellipsis,
                    width: None,
                    min_width: None,
                    max_width: None,
                    ratio: None,
                    no_wrap: false,
                    highlight: self.highlight,
                    index,
                    cells: vec![String::new(); self.rows],
                });
            }
            if let Some(column) = self.columns.get_mut(index) {
                column.cells.push(value);
            }
        }
        self.rows = self.rows.saturating_add(1);
    }

    fn effective_expand(&self) -> bool {
        self.expand || self.width.is_some()
    }

    /// `Table._extra_width`
    fn extra_width(&self) -> i64 {
        let mut width: i64 = 0;
        if self.box_kind.is_some() && self.show_edge {
            width = width.saturating_add(2);
        }
        if self.box_kind.is_some() {
            width = width.saturating_add(i64::try_from(self.columns.len()).unwrap_or(0).saturating_sub(1));
        }
        width
    }

    /// `Table._get_padding_width(column_index)`
    fn padding_width(&self, column_index: usize) -> i64 {
        let (_, pad_right, _, mut pad_left) = self.padding;
        if self.collapse_padding && column_index > 0 {
            pad_left = pad_left.saturating_sub(pad_right).max(0);
        }
        pad_left.saturating_add(pad_right)
    }

    /// `Table._get_cells(console, column_index, column)`
    fn get_cells(&self, column: &Column) -> Result<Vec<Cell>, RichError> {
        let (top, right, bottom, left) = self.padding;
        let any_padding = top != 0 || right != 0 || bottom != 0 || left != 0;
        let first_column = column.index == 0;
        let last_column = column.index.saturating_add(1) == self.columns.len();
        let get_padding = |first_row: bool, last_row: bool| -> (i64, i64, i64, i64) {
            let (mut top, mut right, mut bottom, mut left) = self.padding;
            if self.collapse_padding {
                if !first_column {
                    left = left.saturating_sub(right).max(0);
                }
                if !last_row {
                    bottom = top.saturating_sub(bottom).max(0);
                }
            }
            if !self.pad_edge {
                if first_column {
                    left = 0;
                }
                if last_column {
                    right = 0;
                }
                if first_row {
                    top = 0;
                }
                if last_row {
                    bottom = 0;
                }
            }
            (top, right, bottom, left)
        };
        let mut raw: Vec<(Style, &str)> = Vec::new();
        if self.show_header {
            let header_style = get_style(&StyleRef::Name(self.header_style.clone()))?
                .add(&get_style(&StyleRef::Name(column.header_style.clone()))?);
            raw.push((header_style, column.header.as_str()));
        }
        let cell_style = get_style(&StyleRef::Name(column.style.clone()))?;
        for c in &column.cells {
            raw.push((cell_style.clone(), c.as_str()));
        }
        let n = raw.len();
        Ok(raw
            .into_iter()
            .enumerate()
            .map(|(i, (style, text))| Cell {
                style,
                text: text.to_owned(),
                padding: any_padding.then(|| get_padding(i == 0, i.saturating_add(1) == n)),
                vertical: column.vertical,
            })
            .collect())
    }

    /// `Measurement.get(console, options, cell.renderable)`
    fn measure_cell(console: &Console, options: &Options, cell: &Cell) -> Result<Measurement, RichError> {
        let max_width = options.max_width;
        if max_width < 1 {
            return Ok(Measurement { minimum: 0, maximum: 0 });
        }
        let Some((_, right, _, left)) = cell.padding else {
            return measure_str(console, options, &cell.text);
        };
        // Padding.__rich_measure__
        let extra = left.saturating_add(right);
        let raw = if max_width.saturating_sub(extra) < 1 {
            Measurement { minimum: max_width, maximum: max_width }
        } else {
            let inner = measure_str(console, options, &cell.text)?;
            Measurement { minimum: inner.minimum.saturating_add(extra), maximum: inner.maximum.saturating_add(extra) }
                .with_maximum(max_width)
        };
        let m = raw.normalize().with_maximum(max_width);
        if m.maximum < 1 {
            return Ok(Measurement { minimum: 0, maximum: 0 });
        }
        Ok(m.normalize())
    }

    /// `Table._measure_column(console, options, column)`
    fn measure_column(&self, console: &Console, options: &Options, column: &Column) -> Result<Measurement, RichError> {
        let max_width = options.max_width;
        if max_width < 1 {
            return Ok(Measurement { minimum: 0, maximum: 0 });
        }
        let padding_width = self.padding_width(column.index);
        if let Some(w) = column.width {
            let w = w.saturating_add(padding_width);
            return Ok(Measurement { minimum: w, maximum: w }.with_maximum(max_width));
        }
        let mut min_widths = Vec::new();
        let mut max_widths = Vec::new();
        for cell in self.get_cells(column)? {
            let m = Self::measure_cell(console, options, &cell)?;
            min_widths.push(m.minimum);
            max_widths.push(m.maximum);
        }
        let measurement = Measurement {
            minimum: min_widths.iter().copied().max().unwrap_or(1),
            maximum: max_widths.iter().copied().max().unwrap_or(max_width),
        }
        .with_maximum(max_width);
        Ok(measurement.clamp(
            column.min_width.map(|w| w.saturating_add(padding_width)),
            column.max_width.map(|w| w.saturating_add(padding_width)),
        ))
    }

    /// `Table._collapse_widths(widths, wrapable, max_width)`
    fn collapse_widths(widths: Vec<i64>, wrapable: &[bool], max_width: i64) -> Vec<i64> {
        let mut widths = widths;
        let mut total_width: i64 = widths.iter().fold(0, |a, &b| a.saturating_add(b));
        let mut excess_width = total_width.saturating_sub(max_width);
        if wrapable.iter().any(|&w| w) {
            while total_width != 0 && excess_width > 0 {
                let max_column = widths.iter().zip(wrapable).filter(|(_, w)| **w).map(|(&x, _)| x).max().unwrap_or(0);
                let second_max_column = widths
                    .iter()
                    .zip(wrapable)
                    .map(|(&x, &w)| if w && x != max_column { x } else { 0 })
                    .max()
                    .unwrap_or(0);
                let column_difference = max_column.saturating_sub(second_max_column);
                let ratios: Vec<i64> =
                    widths.iter().zip(wrapable).map(|(&x, &w)| i64::from(x == max_column && w)).collect();
                if !ratios.iter().any(|&r| r != 0) || column_difference == 0 {
                    break;
                }
                let max_reduce = vec![excess_width.min(column_difference); widths.len()];
                widths = ratio_reduce(excess_width, &ratios, &max_reduce, &widths);
                total_width = widths.iter().fold(0, |a, &b| a.saturating_add(b));
                excess_width = total_width.saturating_sub(max_width);
            }
        }
        widths
    }

    /// `Table._calculate_column_widths(console, options)`
    fn calculate_column_widths(&self, console: &Console, options: &Options) -> Result<Vec<i64>, RichError> {
        let max_width = options.max_width;
        let mut width_ranges = Vec::with_capacity(self.columns.len());
        for column in &self.columns {
            width_ranges.push(self.measure_column(console, options, column)?);
        }
        let mut widths: Vec<i64> = width_ranges.iter().map(|r| if r.maximum == 0 { 1 } else { r.maximum }).collect();
        let extra_width = self.extra_width();
        if self.effective_expand() {
            let ratios: Vec<i64> = self.columns.iter().filter_map(|c| c.ratio).collect();
            if ratios.iter().any(|&r| r != 0) {
                let fixed_widths: Vec<i64> = width_ranges
                    .iter()
                    .zip(&self.columns)
                    .map(|(r, c)| if c.ratio.is_some() { 0 } else { r.maximum })
                    .collect();
                let flex_minimum: Vec<i64> = self
                    .columns
                    .iter()
                    .filter(|c| c.ratio.is_some())
                    .map(|c| c.width.unwrap_or(1).saturating_add(self.padding_width(c.index)))
                    .collect();
                let flexible_width = max_width.saturating_sub(fixed_widths.iter().fold(0, |a, &b| a.saturating_add(b)));
                let flex_widths = ratio_distribute(flexible_width, &ratios, Some(&flex_minimum))?;
                let mut it = flex_widths.into_iter();
                for (index, column) in self.columns.iter().enumerate() {
                    if column.ratio.is_some()
                        && let (Some(slot), Some(fixed), Some(flex)) =
                            (widths.get_mut(index), fixed_widths.get(index), it.next())
                    {
                        *slot = fixed.saturating_add(flex);
                    }
                }
            }
        }
        let mut table_width: i64 = widths.iter().fold(0, |a, &b| a.saturating_add(b));
        if table_width > max_width {
            let wrapable: Vec<bool> = self.columns.iter().map(|c| c.width.is_none() && !c.no_wrap).collect();
            widths = Self::collapse_widths(widths, &wrapable, max_width);
            table_width = widths.iter().fold(0, |a, &b| a.saturating_add(b));
            if table_width > max_width {
                let excess_width = table_width.saturating_sub(max_width);
                let ones = vec![1i64; widths.len()];
                widths = ratio_reduce(excess_width, &ones, &widths, &widths);
                table_width = widths.iter().fold(0, |a, &b| a.saturating_add(b));
            }
            let mut new_widths = Vec::with_capacity(widths.len());
            for (&width, column) in widths.iter().zip(&self.columns) {
                let r = self.measure_column(console, &options.update_width(width), column)?;
                new_widths.push(r.maximum);
            }
            widths = new_widths;
        }
        if (table_width < max_width && self.effective_expand())
            || self.min_width.is_some_and(|mw| table_width < mw.saturating_sub(extra_width))
        {
            let target = match self.min_width {
                None => max_width,
                Some(mw) => mw.saturating_sub(extra_width).min(max_width),
            };
            let pad_widths = ratio_distribute(target.saturating_sub(table_width), &widths, None)?;
            widths = widths.iter().zip(pad_widths).map(|(&w, p)| w.saturating_add(p)).collect();
        }
        Ok(widths)
    }

    /// `Table.__rich_console__` (no title or caption).
    pub(crate) fn render(&self, console: &Console, options: &Options) -> Result<Vec<Segment>, RichError> {
        if self.columns.is_empty() {
            return Ok(vec![Segment::line()]);
        }
        let max_width = self.width.unwrap_or(options.max_width);
        let extra_width = self.extra_width();
        let widths =
            self.calculate_column_widths(console, &options.update_width(max_width.saturating_sub(extra_width)))?;
        let table_width = widths.iter().fold(0i64, |a, &b| a.saturating_add(b)).saturating_add(extra_width);
        let mut render_options = options.update_width(table_width);
        render_options.highlight = Some(self.highlight);
        render_options.height = None;
        self.render_rows(console, &render_options, &widths)
    }

    /// `Table._render(console, options, widths)`
    fn render_rows(&self, console: &Console, options: &Options, widths: &[i64]) -> Result<Vec<Segment>, RichError> {
        let table_style = get_style(&StyleRef::Name(self.style.clone()))?;
        let border_style = table_style.add(&get_style(&StyleRef::Name(self.border_style.clone().unwrap_or_default()))?);
        let mut column_cells: Vec<Vec<Cell>> = Vec::with_capacity(self.columns.len());
        for column in &self.columns {
            column_cells.push(self.get_cells(column)?);
        }
        let nrows = column_cells.iter().map(Vec::len).min().unwrap_or(0);
        let safe = self.safe_box.unwrap_or(true);
        let box_kind = self.box_kind.map(|b| b.substitute(options.legacy_windows, options.ascii_only(), safe));
        let box_kind = box_kind.map(|b| if self.show_header { b } else { b.plain_headed() });
        let chars = box_kind.map(BoxKind::chars);
        let mut out: Vec<Segment> = Vec::new();
        let seg = |s: &str| Segment::new(s, border_style.clone());

        if let Some(b) = &chars
            && self.show_edge
        {
            out.push(seg(&b.top(widths)));
            out.push(Segment::line());
        }
        for index in 0..nrows {
            let first = index == 0;
            let last = index.saturating_add(1) == nrows;
            let header_row = first && self.show_header;
            let is_data_row = !header_row;
            let row_style = Style::null();
            let mut max_height: usize = 1;
            let mut cells: Vec<Vec<Vec<Segment>>> = Vec::with_capacity(self.columns.len());
            let mut row_cells: Vec<&Cell> = Vec::with_capacity(self.columns.len());
            for ((&width, column), cells_of_column) in widths.iter().zip(&self.columns).zip(&column_cells) {
                let Some(cell) = cells_of_column.get(index) else { continue };
                row_cells.push(cell);
                let mut render_options = options.update_width(width);
                render_options.justify = Some(column.justify);
                render_options.no_wrap = Some(column.no_wrap);
                render_options.overflow = Some(column.overflow);
                render_options.height = None;
                render_options.highlight = Some(column.highlight);
                let style = cell.style.add(&row_style);
                let lines = render_cell_lines(console, &render_options, cell, &style)?;
                max_height = max_height.max(lines.len());
                cells.push(lines);
            }
            let row_height = cells.iter().map(Vec::len).max().unwrap_or(0);
            let row_height_i = i64::try_from(row_height).unwrap_or(i64::MAX);
            let max_height_i = i64::try_from(max_height).unwrap_or(i64::MAX);
            let shaped: Vec<Vec<Vec<Segment>>> = widths
                .iter()
                .zip(&row_cells)
                .zip(&cells)
                .map(|((&width, cell), lines)| {
                    let vertical = if header_row { VerticalAlign::Bottom } else { cell.vertical };
                    let style = cell.style.add(&row_style);
                    set_shape(&align_lines(lines, vertical, width, row_height_i, &style), width, max_height_i)
                })
                .collect();
            if let Some(b) = &chars {
                let (left, right, divider) = if first {
                    (&b.head_left, &b.head_right, &b.head_vertical)
                } else if last {
                    (&b.foot_left, &b.foot_right, &b.foot_vertical)
                } else {
                    (&b.mid_left, &b.mid_right, &b.mid_vertical)
                };
                let divider_seg = if cpact_pyshim::py_str::strip(divider).is_empty() {
                    Segment::new(divider.clone(), row_style.background_style().add(&border_style))
                } else {
                    seg(divider)
                };
                for line_no in 0..max_height {
                    if self.show_edge {
                        out.push(seg(left));
                    }
                    for (ci, rendered) in shaped.iter().enumerate() {
                        if let Some(line) = rendered.get(line_no) {
                            out.extend(line.iter().cloned());
                        }
                        if ci.saturating_add(1) < shaped.len() {
                            out.push(divider_seg.clone());
                        }
                    }
                    if self.show_edge {
                        out.push(seg(right));
                    }
                    out.push(Segment::line());
                }
            } else {
                for line_no in 0..max_height {
                    for rendered in &shaped {
                        if let Some(line) = rendered.get(line_no) {
                            out.extend(line.iter().cloned());
                        }
                    }
                    out.push(Segment::line());
                }
            }
            if let Some(b) = &chars
                && first
                && self.show_header
            {
                out.push(seg(&b.row(widths, RowLevel::Head, self.show_edge)));
                out.push(Segment::line());
            }
            let end_section = false;
            if let Some(b) = &chars
                && (self.show_lines || self.leading != 0 || (is_data_row && end_section))
                && !last
                && !(self.show_header && header_row)
            {
                if self.leading != 0 {
                    out.push(seg(&repeat(&b.row(widths, RowLevel::Mid, self.show_edge), self.leading)));
                } else {
                    out.push(seg(&b.row(widths, RowLevel::Row, self.show_edge)));
                }
                out.push(Segment::line());
            }
        }
        if let Some(b) = &chars
            && self.show_edge
        {
            out.push(seg(&b.bottom(widths)));
            out.push(Segment::line());
        }
        Ok(out)
    }
}

/// `Measurement.get(console, options, str)`
fn measure_str(console: &Console, options: &Options, text: &str) -> Result<Measurement, RichError> {
    let max_width = options.max_width;
    if max_width < 1 {
        return Ok(Measurement { minimum: 0, maximum: 0 });
    }
    let (min, max) = console.render_str_markup(text, false)?.measure();
    let m = Measurement { minimum: min, maximum: max }.normalize().with_maximum(max_width);
    if m.maximum < 1 {
        return Ok(Measurement { minimum: 0, maximum: 0 });
    }
    Ok(m.normalize())
}

/// `console.render_lines(cell.renderable, options, style=style)` where the renderable is
/// `Padding(str, pad)` (or the bare `str` without padding).
fn render_cell_lines(
    console: &Console,
    options: &Options,
    cell: &Cell,
    style: &Style,
) -> Result<Vec<Vec<Segment>>, RichError> {
    let segments = if options.max_width < 1 {
        Vec::new()
    } else {
        match cell.padding {
            Some(pad) => render_padding(console, options, &cell.text, pad)?,
            None => console.render_str_segments(&cell.text, options)?,
        }
    };
    let segments = apply_style(segments, style);
    Ok(split_and_crop_lines(segments, options.max_width, style, true, false))
}

/// `Padding.__rich_console__` for a `str` renderable (`style="none"`, `expand=True`).
fn render_padding(
    console: &Console,
    options: &Options,
    text: &str,
    (top, right, bottom, left): (i64, i64, i64, i64),
) -> Result<Vec<Segment>, RichError> {
    let width = options.max_width;
    let inner_options = options.update_width(width.saturating_sub(left).saturating_sub(right));
    let inner =
        if inner_options.max_width < 1 { Vec::new() } else { console.render_str_segments(text, &inner_options)? };
    let lines = split_and_crop_lines(inner, inner_options.max_width, &Style::null(), true, false);
    let mut out = Vec::new();
    let blank = format!("{}\n", repeat(" ", width));
    for _ in 0..top.max(0) {
        out.push(Segment::plain(blank.clone()));
    }
    for line in lines {
        if left != 0 {
            out.push(Segment::plain(repeat(" ", left)));
        }
        out.extend(line);
        if right != 0 {
            out.push(Segment::plain(repeat(" ", right)));
        }
        out.push(Segment::line());
    }
    for _ in 0..bottom.max(0) {
        out.push(Segment::plain(blank.clone()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_helpers() {
        assert_eq!(ratio_reduce(3, &[1, 1, 1], &[5, 5, 5], &[10, 10, 10]), vec![9, 9, 9]);
        assert_eq!(round_div_half_even(5, 2), 2);
        assert_eq!(round_div_half_even(7, 2), 4);
        assert_eq!(ratio_distribute(10, &[1, 1, 1], None).ok(), Some(vec![4, 3, 3]));
    }
}
