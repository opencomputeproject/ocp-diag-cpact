// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of `tabulate` 0.10.0 (`tabulate/__init__.py`), the subset CPACT calls.
//!
//! CPACT's call sites (`result_builder.py` 528/686/717, `schema_reports.py` 208,
//! `schema_report.py` 157, `score_result.py` 214/248/369/469, `test_discovery.py`
//! 142/148/259) use `tablefmt="grid"` or `"fancy_grid"`, headers given as a list or
//! `"keys"` (list-of-dicts rows), `stralign`, `numalign` and `maxcolwidths`; `floatfmt`,
//! `intfmt`, `colalign`, `showindex` and `rowalign` stay at their defaults, so only the
//! default behaviour of those is ported.
//!
//! The oracle has no `wcwidth` installed, so tabulate measures text with `len()` (code
//! points) after stripping ANSI escape codes; wide characters and emoji count as 1.
//!
//! Python exceptions tabulate lets escape (for example `int("1,000")` while wrapping a
//! cell to `maxcolwidths`) are returned as [`TabulateError`] with Python's type and text.

pub mod textwrap;


use std::sync::LazyLock;

use cpact_pyshim::py_re::{self, Flags, Regex};
use cpact_pyshim::py_builtins::float_from_str;
use cpact_pyshim::py_ops::int_from_str;
use cpact_pyshim::{PyValue, py_builtins, py_fmt, py_ops, py_str};

pub use cpact_pyshim::py_fmt::format_g;

/// `SEPARATING_LINE`: a row whose first or second cell is this string (after `strip()`)
/// becomes a separator line.
// Python reference: tabulate/__init__.py:68
pub const SEPARATING_LINE: &str = "\u{1}";

/// `MIN_PADDING`: minimum extra space in headers.
// Python reference: tabulate/__init__.py:44
const MIN_PADDING: usize = 2;

/// `_ansi_escape_pat`, compiled with `re.VERBOSE`.
// Python reference: tabulate/__init__.py:815
const ANSI_ESCAPE_PATTERN: &str = "\n    (\n        # terminal colors, etc\n        \\x1b\\[        # CSI\n        [\\x30-\\x3f]*  # parameter bytes\n        [\\x20-\\x2f]*  # intermediate bytes\n        [\\x40-\\x7e]   # final byte\n    |\n        # terminal hyperlinks\n        \\x1b\\]8;        # OSC opening\n        (\\w+=\\w+:?)*    # key=value params list (submatch 2)\n        ;               # delimiter\n        ([^\\x1b]+)    # URI - anything but ESC (submatch 3)\n        \\x1b\\\\           # ST\n        ([^\\x1b]+)    # link text - anything but ESC (submatch 4)\n        \\x1b\\]8;;\\x1b\\\\  # \"closing\" OSC sequence\n    )\n";

static ANSI_CODES: LazyLock<Result<Regex, py_re::ReError>> =
    LazyLock::new(|| py_re::compile(ANSI_ESCAPE_PATTERN, Flags::VERBOSE));

/// The colored-integer pattern in `_format` (searched in the `unicode_escape` form).
// Python reference: tabulate/__init__.py:1346
static COLORED_INT: LazyLock<Result<Regex, py_re::ReError>> =
    LazyLock::new(|| py_re::compile("(\\\\[xX]+[0-9a-fA-F]+\\[\\d+[mM]+)([0-9.]+)(\\\\.*)$", Flags::NONE));

/// A Python exception raised inside tabulate (or `textwrap`), with CPython's type name and
/// `str(exc)`. `Display` is the traceback's last line, `"{type}: {message}"`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{python_type}: {message}")]
pub struct TabulateError {
    /// `type(exc).__name__`, e.g. `"ValueError"`.
    pub python_type: &'static str,
    /// `str(exc)`.
    pub message: String,
}

impl TabulateError {
    pub(crate) fn new(python_type: &'static str, message: impl Into<String>) -> Self {
        Self { python_type, message: message.into() }
    }

    pub(crate) fn from_re(err: py_re::ReError) -> Self {
        Self { python_type: err.python_type().unwrap_or("RegexLimitError"), message: err.to_string() }
    }
}

impl cpact_pyshim::py_exception::ToPyException for TabulateError {
    /// The Python exception: `re.error` for `"error"`, `RuntimeError` for an engine limit
    /// (`"RegexLimitError"`, no CPython counterpart: UNVERIFIED), else the built-in class.
    /// Moved from `cpact_schema::pycompat`.
    fn to_py_exception(&self) -> cpact_pyshim::py_exception::PyException {
        use cpact_pyshim::py_exception::PyException;
        match self.python_type {
            "error" => PyException::new("re", "error", self.message.clone()),
            "RegexLimitError" => PyException::builtin("RuntimeError", self.message.clone()),
            ty => PyException::builtin(ty, self.message.clone()),
        }
    }
}

pub(crate) fn ansi_codes() -> Result<&'static Regex, TabulateError> {
    ANSI_CODES.as_ref().map_err(|e| TabulateError::from_re(e.clone()))
}

/// `_strip_ansi(s)`: CSI sequences removed, OSC 8 hyperlinks replaced by their text.
///
/// # Errors
/// Only a regex engine limit (never hit by realistic cells).
pub fn strip_ansi(s: &str) -> Result<String, TabulateError> {
    ansi_codes()?.sub("\\4", s, 0).map_err(TabulateError::from_re)
}

fn has_ansi(s: &str) -> Result<bool, TabulateError> {
    Ok(ansi_codes()?.search(s).map_err(TabulateError::from_re)?.is_some())
}

/// `len(s)` (code points).
pub(crate) fn char_len(s: &str) -> usize {
    py_str::len(s)
}

fn byte_at(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map_or(s.len(), |(b, _)| b)
}

/// `s[start:end]` in code points for `0 <= start`, clamped like Python.
pub(crate) fn char_slice(s: &str, start: usize, end: usize) -> &str {
    if end <= start {
        return "";
    }
    let b0 = byte_at(s, start);
    let b1 = byte_at(s, end);
    s.get(b0..b1).unwrap_or("")
}

/// Table formats CPACT uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableFmt {
    /// `"grid"`
    Grid,
    /// `"fancy_grid"`
    FancyGrid,
}

struct Line {
    begin: &'static str,
    hline: &'static str,
    sep: &'static str,
    end: &'static str,
}

struct DataRow {
    begin: &'static str,
    sep: &'static str,
    end: &'static str,
}

struct Format {
    lineabove: Line,
    linebelowheader: Line,
    linebetweenrows: Line,
    linebelow: Line,
    headerrow: DataRow,
    datarow: DataRow,
    padding: usize,
}

impl TableFmt {
    fn format(self) -> Format {
        match self {
            // Python reference: tabulate/__init__.py:383
            TableFmt::Grid => Format {
                lineabove: Line { begin: "+", hline: "-", sep: "+", end: "+" },
                linebelowheader: Line { begin: "+", hline: "=", sep: "+", end: "+" },
                linebetweenrows: Line { begin: "+", hline: "-", sep: "+", end: "+" },
                linebelow: Line { begin: "+", hline: "-", sep: "+", end: "+" },
                headerrow: DataRow { begin: "|", sep: "|", end: "|" },
                datarow: DataRow { begin: "|", sep: "|", end: "|" },
                padding: 1,
            },
            // Python reference: tabulate/__init__.py:443
            TableFmt::FancyGrid => Format {
                lineabove: Line { begin: "╒", hline: "═", sep: "╤", end: "╕" },
                linebelowheader: Line { begin: "╞", hline: "═", sep: "╪", end: "╡" },
                linebetweenrows: Line { begin: "├", hline: "─", sep: "┼", end: "┤" },
                linebelow: Line { begin: "╘", hline: "═", sep: "╧", end: "╛" },
                headerrow: DataRow { begin: "│", sep: "│", end: "│" },
                datarow: DataRow { begin: "│", sep: "│", end: "│" },
                padding: 1,
            },
        }
    }
}

/// The `headers` argument.
#[derive(Clone, Debug, PartialEq)]
pub enum Headers {
    /// An explicit sequence (the default `()` is an empty one); items go through `str()`.
    Values(Vec<PyValue>),
    /// `"keys"`
    Keys,
    /// `"firstrow"`
    FirstRow,
}

impl Headers {
    /// Headers from `str` values.
    #[must_use]
    pub fn strs<S: AsRef<str>>(items: &[S]) -> Self {
        Headers::Values(items.iter().map(|s| PyValue::Str(s.as_ref().to_owned())).collect())
    }
}

/// An alignment argument (`numalign`, `stralign`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    /// `"default"` (`numalign` → `"decimal"`, `stralign` → `"left"`).
    Default,
    /// `"left"`
    Left,
    /// `"right"`
    Right,
    /// `"center"`
    Center,
    /// `"decimal"`
    Decimal,
    /// `None` / `""`: no padding.
    NoAlign,
}

/// The `maxcolwidths` argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaxColWidths {
    /// An `int`: every column.
    All(i64),
    /// A list (or tuple); `None` entries and missing trailing entries do not wrap.
    Columns(Vec<Option<i64>>),
}

/// Keyword arguments of `tabulate()` CPACT passes; everything else is at its default.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// `tablefmt`
    pub tablefmt: TableFmt,
    /// `numalign` (default `"default"`)
    pub numalign: Align,
    /// `stralign` (default `"default"`)
    pub stralign: Align,
    /// `missingval` (default `""`)
    pub missingval: String,
    /// `maxcolwidths` (default `None`)
    pub maxcolwidths: Option<MaxColWidths>,
    /// `disable_numparse` (default `False`)
    pub disable_numparse: bool,
    /// `preserve_whitespace` (default `False`)
    pub preserve_whitespace: bool,
}

impl Options {
    /// Defaults with the given `tablefmt`.
    #[must_use]
    pub fn new(tablefmt: TableFmt) -> Self {
        Self {
            tablefmt,
            numalign: Align::Default,
            stralign: Align::Default,
            missingval: String::new(),
            maxcolwidths: None,
            disable_numparse: false,
            preserve_whitespace: false,
        }
    }
}

/// tabulate's deduced column/value types (`_more_generic` order).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Ty {
    NoneType = 0,
    Bool = 1,
    Int = 2,
    Float = 3,
    Str = 5,
}

/// A normalized row: a list of cells, or a separating line kept as a `str` row.
enum NRow {
    Cells(Vec<PyValue>),
    SepStr(String),
}

impl NRow {
    fn len(&self) -> usize {
        match self {
            NRow::Cells(c) => c.len(),
            NRow::SepStr(s) => char_len(s),
        }
    }
}

/// `tabulate(tabular_data, headers, **options)`: `rows` is the `tabular_data` list.
///
/// # Errors
/// The Python exception tabulate would raise for this input (see [`TabulateError`]).
pub fn tabulate(rows: &[PyValue], headers: &Headers, options: &Options) -> Result<String, TabulateError> {
    // `headers_pad` only feeds `headersalign`, which CPACT never passes.
    let (list_of_lists, headers, _headers_pad) = normalize_tabular_data(rows, headers)?;
    let (mut list_of_lists, separating_lines) = remove_separating_lines(list_of_lists);

    if let Some(maxcolwidths) = &options.maxcolwidths {
        let num_cols = list_of_lists.first().map_or(0, Vec::len);
        let widths: Vec<Option<i64>> = match maxcolwidths {
            MaxColWidths::All(w) => vec![Some(*w); num_cols],
            MaxColWidths::Columns(v) => {
                let mut v = v.clone();
                while v.len() < num_cols {
                    v.push(None);
                }
                v
            }
        };
        let numparses = vec![!options.disable_numparse; num_cols];
        list_of_lists = wrap_text_to_colwidths(&list_of_lists, &widths, &numparses, &options.missingval)?;
    }

    let numalign = if options.numalign == Align::Default { Align::Decimal } else { options.numalign };
    let stralign = if options.stralign == Align::Default { Align::Left } else { options.stralign };

    let mut plain_parts: Vec<String> = headers.clone();
    for row in &list_of_lists {
        plain_parts.extend(row.iter().map(py_fmt::str));
    }
    let plain_text = plain_parts.join("\t");
    let has_invisible = has_ansi(&plain_text)?;
    let is_multiline = plain_text.contains(['\r', '\n']);
    let width_fn = |s: &str| width_fn(s, has_invisible, is_multiline);

    // cols = list(izip_longest(*list_of_lists))
    let ncols = list_of_lists.iter().map(Vec::len).max().unwrap_or(0);
    let cols: Vec<Vec<PyValue>> = (0..ncols)
        .map(|j| list_of_lists.iter().map(|r| r.get(j).cloned().unwrap_or(PyValue::None)).collect())
        .collect();
    let numparse = !options.disable_numparse;
    let mut coltypes = Vec::with_capacity(cols.len());
    for col in &cols {
        coltypes.push(column_type(col, numparse)?);
    }
    let mut fcols: Vec<Vec<String>> = Vec::with_capacity(cols.len());
    for (col, &ct) in cols.iter().zip(&coltypes) {
        let mut out = Vec::with_capacity(col.len());
        for v in col {
            out.push(format_value(v, ct, &options.missingval, has_invisible)?);
        }
        fcols.push(out);
    }

    let aligns: Vec<Align> =
        coltypes.iter().map(|&ct| if matches!(ct, Ty::Int | Ty::Float) { numalign } else { stralign }).collect();
    let mut minwidths: Vec<usize> = if headers.is_empty() {
        vec![0; fcols.len()]
    } else {
        let mut v = Vec::with_capacity(headers.len());
        for h in &headers {
            v.push(width_fn(h)?.saturating_add(MIN_PADDING));
        }
        v
    };
    let mut acols: Vec<Vec<String>> = Vec::new();
    for ((c, &a), &minw) in fcols.into_iter().zip(&aligns).zip(&minwidths) {
        acols.push(align_column(c, a, minw, has_invisible, is_multiline, options.preserve_whitespace)?);
    }

    let mut aligns_headers: Vec<Align> = Vec::new();
    let mut out_headers: Vec<String> = Vec::new();
    if headers.is_empty() {
        let mut v = Vec::with_capacity(acols.len());
        for c in &acols {
            v.push(max_width(c, &width_fn)?);
        }
        minwidths = v;
    } else {
        let blank = vec![vec![String::new()]; headers.len()];
        let t_cols: &[Vec<String>] = if acols.is_empty() { &blank } else { &acols };
        aligns_headers = if aligns.is_empty() { vec![stralign; headers.len()] } else { aligns.clone() };
        let mut v = Vec::new();
        for (&minw, c) in minwidths.iter().zip(t_cols) {
            v.push(minw.max(max_width(c, &width_fn)?));
        }
        minwidths = v;
        for ((h, &a), &minw) in headers.iter().zip(&aligns_headers).zip(&minwidths) {
            out_headers.push(align_header(h, a, minw, width_fn(h)?, is_multiline, &width_fn)?);
        }
    }
    let nrows = acols.iter().map(Vec::len).min().unwrap_or(0);
    let mut table_rows: Vec<TRow> = (0..nrows)
        .map(|i| TRow::Cells(acols.iter().map(|c| c.get(i).cloned().unwrap_or_default()).collect()))
        .collect();
    let rowaligns_len = table_rows.len();
    for &index in &separating_lines {
        let at = index.min(table_rows.len());
        table_rows.insert(at, TRow::Sep);
    }
    let fmt = options.tablefmt.format();
    format_table(&fmt, &out_headers, &aligns_headers, &table_rows, &minwidths, is_multiline, rowaligns_len)
}

fn max_width(c: &[String], width_fn: &impl Fn(&str) -> Result<usize, TabulateError>) -> Result<usize, TabulateError> {
    let mut m: Option<usize> = None;
    for cl in c {
        let w = width_fn(cl)?;
        m = Some(m.map_or(w, |x| x.max(w)));
    }
    m.ok_or_else(|| TabulateError::new("ValueError", "max() arg is an empty sequence"))
}

/// A table row after alignment.
enum TRow {
    Cells(Vec<String>),
    Sep,
}

/// `_is_separating_line_value`
fn is_separating_line_value(v: &PyValue) -> bool {
    matches!(v, PyValue::Str(s) if py_str::strip(s) == SEPARATING_LINE)
}

/// `_is_separating_line` for a `list` row.
fn is_separating_cells(row: &[PyValue]) -> bool {
    row.first().is_some_and(is_separating_line_value) || row.get(1).is_some_and(is_separating_line_value)
}

/// `_is_separating_line` for a `str` row.
fn is_separating_str(row: &str) -> bool {
    let mut it = row.chars();
    let c0 = it.next();
    let c1 = it.next();
    let sep = |c: Option<char>| c.is_some_and(|c| py_str::strip(c.encode_utf8(&mut [0; 4])) == SEPARATING_LINE);
    sep(c0) || sep(c1)
}

fn not_iterable(v: &PyValue) -> TabulateError {
    TabulateError::new("TypeError", format!("'{}' object is not iterable", v.type_name()))
}

/// `list(r)`.
fn list_of(v: &PyValue) -> Result<Vec<PyValue>, TabulateError> {
    match v {
        PyValue::List(items) | PyValue::Tuple(items) => Ok(items.clone()),
        PyValue::Str(s) => Ok(s.chars().map(|c| PyValue::Str(c.to_string())).collect()),
        PyValue::Dict(d) => Ok(d.keys().map(|k| k.0.clone()).collect()),
        // CATCH-ALL: every other value type is not iterable in Python.
        _ => Err(not_iterable(v)),
    }
}

/// `len(r)`.
fn len_of(v: &PyValue) -> Result<usize, TabulateError> {
    match v {
        PyValue::List(items) | PyValue::Tuple(items) => Ok(items.len()),
        PyValue::Str(s) => Ok(char_len(s)),
        PyValue::Dict(d) => Ok(d.len()),
        // CATCH-ALL: every other value type has no len() in Python.
        _ => Err(TabulateError::new("TypeError", format!("object of type '{}' has no len()", v.type_name()))),
    }
}

/// `_normalize_tabular_data(tabular_data, headers)` for a list (`showindex="default"`).
fn normalize_tabular_data(
    data: &[PyValue],
    headers: &Headers,
) -> Result<(Vec<NRow>, Vec<String>, usize), TabulateError> {
    let mut rows: Vec<PyValue> = data.to_vec();
    let mut hdrs: Headers = headers.clone();

    if hdrs == Headers::Keys && rows.is_empty() {
        hdrs = Headers::Values(Vec::new());
    } else if let Some(PyValue::Dict(first)) = rows.first() {
        let first = first.clone();
        let mut keys: Vec<PyValue> = Vec::new();
        let mut uniq: Vec<PyValue> = Vec::new();
        let firstdict = if hdrs == Headers::FirstRow {
            keys.extend(first.keys().map(|k| k.0.clone()));
            uniq.extend(keys.iter().cloned());
            rows.remove(0);
            Some(first)
        } else {
            None
        };
        for row in &rows {
            let PyValue::Dict(d) = row else {
                return Err(TabulateError::new(
                    "AttributeError",
                    format!("'{}' object has no attribute 'keys'", row.type_name()),
                ));
            };
            for k in d.keys() {
                if !uniq.contains(&k.0) {
                    keys.push(k.0.clone());
                    uniq.push(k.0.clone());
                }
            }
        }
        match &hdrs {
            Headers::Keys => hdrs = Headers::Values(keys.clone()),
            Headers::FirstRow => {
                let fd = firstdict.unwrap_or_default();
                hdrs = if rows.is_empty() {
                    Headers::Values(Vec::new())
                } else {
                    Headers::Values(
                        keys.iter()
                            .map(|k| {
                                let v = fd.get(&cpact_pyshim::PyKey(k.clone())).cloned().unwrap_or_else(|| k.clone());
                                PyValue::Str(py_fmt::str(&v))
                            })
                            .collect(),
                    )
                };
            }
            Headers::Values(v) if !v.is_empty() => {
                return Err(TabulateError::new("ValueError", "headers for a list of dicts is not a dict or a keyword"));
            }
            Headers::Values(_) => {}
        }
        rows = rows
            .iter()
            .map(|row| match row {
                PyValue::Dict(d) => PyValue::List(
                    keys.iter()
                        .map(|k| d.get(&cpact_pyshim::PyKey(k.clone())).cloned().unwrap_or(PyValue::None))
                        .collect(),
                ),
                // CATCH-ALL: non-dict rows were rejected above.
                other => other.clone(),
            })
            .collect();
    } else if hdrs == Headers::Keys
        && let Some(first) = rows.first()
    {
        let n = len_of(first)?;
        hdrs = Headers::Values((0..n).map(|i| PyValue::Str(i.to_string())).collect());
    }

    let header_values: Vec<PyValue> = match hdrs {
        Headers::FirstRow => {
            if rows.is_empty() {
                Vec::new()
            } else {
                let first = rows.remove(0);
                list_of(&first)?.iter().map(|v| PyValue::Str(py_fmt::str(v))).collect()
            }
        }
        Headers::Keys => Vec::new(),
        Headers::Values(v) => v,
    };
    let mut headers: Vec<String> = header_values.iter().map(py_fmt::str).collect();

    let mut nrows: Vec<NRow> = Vec::with_capacity(rows.len());
    for r in &rows {
        let sep = match r {
            PyValue::List(items) => is_separating_cells(items),
            PyValue::Str(s) => is_separating_str(s),
            // CATCH-ALL: only `list` and `str` rows can be separating lines.
            _ => false,
        };
        nrows.push(match (sep, r) {
            (true, PyValue::Str(s)) => NRow::SepStr(s.clone()),
            (true, PyValue::List(items)) => NRow::Cells(items.clone()),
            // CATCH-ALL: everything else becomes list(r).
            _ => NRow::Cells(list_of(r)?),
        });
    }

    let mut headers_pad = 0;
    if !headers.is_empty()
        && let Some(first) = nrows.first()
    {
        headers_pad = first.len().saturating_sub(headers.len());
        let mut padded = vec![String::new(); headers_pad];
        padded.append(&mut headers);
        headers = padded;
    }
    Ok((nrows, headers, headers_pad))
}

/// `_remove_separating_lines(rows)`.
fn remove_separating_lines(rows: Vec<NRow>) -> (Vec<Vec<PyValue>>, Vec<usize>) {
    let mut sans = Vec::with_capacity(rows.len());
    let mut seps = Vec::new();
    for (index, row) in rows.into_iter().enumerate() {
        match row {
            NRow::SepStr(_) => seps.push(index),
            NRow::Cells(cells) if is_separating_cells(&cells) => seps.push(index),
            NRow::Cells(cells) => sans.push(cells),
        }
    }
    (sans, seps)
}

/// `_isnumber_with_thousands_separator` for a `str` (`re.match` of
/// `^(([+-]?[0-9]{1,3})(?:,([0-9]{3}))*)?(?(1)\.[0-9]*|\.[0-9]+)?$`).
fn is_number_with_thousands_separator(s: &str) -> bool {
    fn full(t: &str) -> bool {
        // Alternative without group 1: "" or "." digits+
        if t.is_empty() {
            return true;
        }
        if let Some(frac) = t.strip_prefix('.')
            && !frac.is_empty()
            && frac.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
        // Alternative with group 1: sign? d{1,3} (,ddd)* (. d*)?
        let body = t.strip_prefix(['+', '-']).unwrap_or(t);
        let (int_part, frac) = match body.split_once('.') {
            Some((i, f)) => (i, Some(f)),
            None => (body, None),
        };
        if frac.is_some_and(|f| !f.bytes().all(|b| b.is_ascii_digit())) {
            return false;
        }
        let mut groups = int_part.split(',');
        let Some(first) = groups.next() else { return false };
        (1..=3).contains(&first.len())
            && first.bytes().all(|b| b.is_ascii_digit())
            && groups.all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()))
    }
    // `$` also matches before a final "\n".
    full(s) || s.strip_suffix('\n').is_some_and(full)
}

/// `_isnumber(x)`.
fn is_number(v: &PyValue) -> bool {
    match v {
        PyValue::Int(_) | PyValue::BigInt(_) | PyValue::Float(_) | PyValue::Bool(_) => true,
        PyValue::Str(s) => is_number_str(s),
        // CATCH-ALL: float() raises TypeError for every other type.
        _ => false,
    }
}

fn is_number_str(s: &str) -> bool {
    match float_from_str(s) {
        Some(f) => !(f.is_infinite() || f.is_nan()) || matches!(py_str::lower(s).as_str(), "inf" | "-inf" | "nan"),
        None => false,
    }
}

/// `_type(x, has_invisible=True, numparse)`.
fn value_type(v: &PyValue, has_invisible: bool, numparse: bool) -> Result<Ty, TabulateError> {
    Ok(match v {
        PyValue::None => Ty::NoneType,
        PyValue::Str(raw) => {
            let s = if has_invisible { strip_ansi(raw)? } else { raw.clone() };
            if s.is_empty() {
                Ty::NoneType
            } else if s == "True" || s == "False" {
                Ty::Bool
            } else if numparse
                && (int_from_str(&s).is_some() || (is_number_with_thousands_separator(&s) && !s.contains('.')))
            {
                Ty::Int
            } else if numparse && (is_number_str(&s) || is_number_with_thousands_separator(&s)) {
                Ty::Float
            } else {
                Ty::Str
            }
        }
        PyValue::Bool(_) => Ty::Bool,
        PyValue::Int(_) | PyValue::BigInt(_) => {
            if numparse {
                Ty::Int
            } else {
                Ty::Str
            }
        }
        PyValue::Float(_) => {
            if numparse {
                Ty::Float
            } else {
                Ty::Str
            }
        }
        // date/datetime (`isoformat`), containers: str
        PyValue::Date(_) | PyValue::DateTime(_) | PyValue::List(_) | PyValue::Tuple(_) | PyValue::Dict(_) => Ty::Str,
    })
}

/// `_column_type(strings, numparse=numparse)`: `reduce(_more_generic, types, bool)`.
fn column_type(col: &[PyValue], numparse: bool) -> Result<Ty, TabulateError> {
    let mut t = Ty::Bool;
    for v in col {
        t = t.max(value_type(v, true, numparse)?);
    }
    Ok(t)
}

/// `float(x)` for a value in a float column; `Ok(None)` where Python raises
/// `ValueError`/`TypeError` (caught by `_format`).
fn to_float(v: &PyValue) -> Result<Option<f64>, TabulateError> {
    Ok(match v {
        PyValue::Float(_) | PyValue::Int(_) | PyValue::BigInt(_) | PyValue::Bool(_) => Some(
            py_builtins::float(v).map_err(|e| TabulateError::new(e.python_type(), e.to_string()))?,
        ),
        PyValue::Str(s) => float_from_str(s),
        // CATCH-ALL: TypeError, caught by `_format`.
        _ => None,
    })
}

/// `str(int(s))`.
///
/// # Errors
/// `int()`'s `ValueError` (invalid literal, 4300-digit limit).
fn int_str(s: &str) -> Result<String, TabulateError> {
    py_ops::int(&PyValue::Str(s.to_owned()))
        .map(|i| i.to_string())
        .map_err(|e| TabulateError::new("ValueError", e.message))
}

/// `_format(val, valtype, floatfmt="g", intfmt="", missingval, has_invisible)`.
fn format_value(v: &PyValue, ty: Ty, missingval: &str, has_invisible: bool) -> Result<String, TabulateError> {
    if matches!(v, PyValue::None) {
        return Ok(missingval.to_owned());
    }
    if matches!(v, PyValue::Str(s) if s.is_empty()) {
        return Ok(String::new());
    }
    match ty {
        Ty::Str => Ok(py_fmt::str(v)),
        Ty::Int => {
            if let PyValue::Str(s) = v {
                return format_colored_int(s);
            }
            Ok(py_fmt::str(v))
        }
        Ty::Float => {
            if has_invisible && let PyValue::Str(val) = v {
                let raw = strip_ansi(val)?;
                return Ok(match float_from_str(&raw) {
                    Some(f) => val.replace(&raw, &format_g(f)),
                    None => val.clone(),
                });
            }
            let value = match v {
                PyValue::Str(s) if s.contains(',') => PyValue::Str(s.replace(',', "")),
                // CATCH-ALL: no thousands separators to drop.
                _ => v.clone(),
            };
            Ok(match to_float(&value)? {
                Some(f) => format_g(f),
                None => py_fmt::str(&value),
            })
        }
        Ty::Bool | Ty::NoneType => Ok(py_fmt::str(v)),
    }
}

/// The `valtype is int` branch for a `str`: an ANSI-coloured integer is rebuilt from its
/// `unicode_escape` form (leading zeros dropped, text before the match dropped).
fn format_colored_int(val: &str) -> Result<String, TabulateError> {
    let escaped = unicode_escape_encode(val);
    let re = COLORED_INT.as_ref().map_err(|e| TabulateError::from_re(e.clone()))?;
    let Some(m) = re.search(&escaped).map_err(TabulateError::from_re)? else {
        return Ok(val.to_owned());
    };
    let (Some(g1), Some(digits), Some(g3)) = (m.group(1), m.group(2), m.group(3)) else {
        return Ok(val.to_owned());
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(val.to_owned());
    }
    let rebuilt = format!("{g1}{}{g3}", int_str(digits)?);
    unicode_escape_decode(&rebuilt)
}

/// `s.encode("unicode_escape").decode("utf-8")`.
fn unicode_escape_encode(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let cp = u32::from(c);
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            ' '..='~' => out.push(c),
            _ if cp < 0x100 => {
                let _ = write!(out, "\\x{cp:02x}");
            }
            _ if cp < 0x10000 => {
                let _ = write!(out, "\\u{cp:04x}");
            }
            _ => {
                let _ = write!(out, "\\U{cp:08x}");
            }
        }
    }
    out
}

/// `s.encode("utf-8").decode("unicode_escape")` for text produced by
/// [`unicode_escape_encode`] (plus digits).
fn unicode_escape_decode(s: &str) -> Result<String, TabulateError> {
    let bad = || TabulateError::new("UnicodeDecodeError", "'unicodeescape' codec can't decode bytes");
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(e) = it.next() else { return Err(bad()) };
        let hex = |n: usize, it: &mut std::iter::Peekable<std::str::Chars<'_>>| -> Option<char> {
            let digits: String = (0..n).filter_map(|_| it.next()).collect();
            if digits.len() != n {
                return None;
            }
            u32::from_str_radix(&digits, 16).ok().and_then(char::from_u32)
        };
        match e {
            '\\' => out.push('\\'),
            't' => out.push('\t'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            'x' => out.push(hex(2, &mut it).ok_or_else(bad)?),
            'u' => out.push(hex(4, &mut it).ok_or_else(bad)?),
            'U' => out.push(hex(8, &mut it).ok_or_else(bad)?),
            other => {
                // Unknown escapes are kept verbatim by Python's decoder.
                out.push('\\');
                out.push(other);
            }
        }
    }
    Ok(out)
}

/// `_choose_width_fn(has_invisible, enable_widechars=False, is_multiline)`.
fn width_fn(s: &str, has_invisible: bool, is_multiline: bool) -> Result<usize, TabulateError> {
    let line_width = |l: &str| -> Result<usize, TabulateError> {
        Ok(if has_invisible { char_len(&strip_ansi(l)?) } else { char_len(l) })
    };
    if is_multiline {
        let mut m = 0usize;
        for piece in s.split(['\r', '\n']) {
            m = m.max(line_width(piece)?);
        }
        Ok(m)
    } else {
        line_width(s)
    }
}

/// `_afterpoint(string)`.
fn afterpoint(s: &str) -> i64 {
    if is_number_str(s) || is_number_with_thousands_separator(s) {
        if int_from_str(s).is_some() {
            return -1;
        }
        let chars: Vec<char> = s.chars().collect();
        let mut pos = chars.iter().rposition(|&c| c == '.');
        if pos.is_none() {
            let lower: Vec<char> = py_str::lower(s).chars().collect();
            pos = lower.iter().rposition(|&c| c == 'e');
        }
        match pos {
            Some(p) => i64::try_from(chars.len().saturating_sub(p).saturating_sub(1)).unwrap_or(0),
            None => -1,
        }
    } else {
        -1
    }
}

#[derive(Clone, Copy)]
enum Pad {
    Left,
    Right,
    Both,
    Unchanged,
}

/// `_padleft` / `_padright` / `_padboth` / `_padnone` (`"{0:>Ns}".format(s)` etc.).
fn pad(p: Pad, width: usize, s: &str) -> String {
    let len = char_len(s);
    let fill = width.saturating_sub(len);
    match p {
        Pad::Unchanged => s.to_owned(),
        Pad::Left => format!("{}{s}", " ".repeat(fill)),
        Pad::Right => format!("{s}{}", " ".repeat(fill)),
        Pad::Both => {
            let left = fill / 2;
            format!("{}{s}{}", " ".repeat(left), " ".repeat(fill.saturating_sub(left)))
        }
    }
}

/// `_align_column(strings, alignment, minwidth, has_invisible, False, is_multiline, preserve_whitespace)`.
fn align_column(
    strings: Vec<String>,
    alignment: Align,
    minwidth: usize,
    has_invisible: bool,
    is_multiline: bool,
    preserve_whitespace: bool,
) -> Result<Vec<String>, TabulateError> {
    let strip_all = |v: Vec<String>| -> Vec<String> {
        if preserve_whitespace { v } else { v.into_iter().map(|s| py_str::strip(&s).to_owned()).collect() }
    };
    let (strings, padfn) = match alignment {
        Align::Right => (strip_all(strings), Pad::Left),
        Align::Center => (strip_all(strings), Pad::Both),
        Align::Decimal => {
            let mut decimals = Vec::with_capacity(strings.len());
            for s in &strings {
                decimals.push(if has_invisible { afterpoint(&strip_ansi(s)?) } else { afterpoint(s) });
            }
            let maxdecimals = decimals.iter().copied().max().unwrap_or(-1);
            let padded = strings
                .into_iter()
                .zip(decimals)
                .map(|(s, d)| {
                    let n = usize::try_from(maxdecimals.saturating_sub(d)).unwrap_or(0);
                    format!("{s}{}", " ".repeat(n))
                })
                .collect();
            (padded, Pad::Left)
        }
        Align::NoAlign => (strings, Pad::Unchanged),
        Align::Left | Align::Default => (strip_all(strings), Pad::Right),
    };
    let line_width = |l: &str| -> Result<usize, TabulateError> {
        Ok(if has_invisible { char_len(&strip_ansi(l)?) } else { char_len(l) })
    };
    // s_widths: one width per string, or (multiline) one per `[\r\n]` piece.
    let mut s_widths: Vec<Vec<usize>> = Vec::with_capacity(strings.len());
    for s in &strings {
        if is_multiline {
            let mut w = Vec::new();
            for piece in s.split(['\r', '\n']) {
                w.push(line_width(piece)?);
            }
            s_widths.push(w);
        } else {
            s_widths.push(vec![line_width(s)?]);
        }
    }
    let maxwidth = s_widths
        .iter()
        .flatten()
        .copied()
        .max()
        .ok_or_else(|| TabulateError::new("ValueError", "max() arg is an empty sequence"))?
        .max(minwidth);
    let corrected = |w: usize, l: usize| -> usize { maxwidth.saturating_add(l).saturating_sub(w) };
    let mut out = Vec::with_capacity(strings.len());
    if is_multiline {
        for (ms, mw) in strings.iter().zip(&s_widths) {
            let lines = py_str::splitlines(ms, false);
            let padded: Vec<String> = if has_invisible {
                let lens: Vec<usize> = ms.split(['\r', '\n']).map(char_len).collect();
                lines.iter().zip(mw.iter().zip(&lens)).map(|(s, (&w, &l))| pad(padfn, corrected(w, l), s)).collect()
            } else {
                lines.iter().map(|s| pad(padfn, maxwidth, s)).collect()
            };
            out.push(padded.join("\n"));
        }
    } else {
        for (s, w) in strings.iter().zip(&s_widths) {
            if has_invisible {
                let w = w.first().copied().unwrap_or(0);
                out.push(pad(padfn, corrected(w, char_len(s)), s));
            } else {
                out.push(pad(padfn, maxwidth, s));
            }
        }
    }
    Ok(out)
}

/// `_align_header(header, alignment, width, visible_width, is_multiline, width_fn)`.
fn align_header(
    header: &str,
    alignment: Align,
    width: usize,
    visible_width: usize,
    is_multiline: bool,
    width_fn: &impl Fn(&str) -> Result<usize, TabulateError>,
) -> Result<String, TabulateError> {
    if is_multiline {
        let mut padded = Vec::new();
        // re.split(_multiline_codes, header): `\r|\n|\r\n` splits "\r\n" twice.
        for h in header.split(['\r', '\n']) {
            padded.push(align_header(h, alignment, width, width_fn(h)?, false, width_fn)?);
        }
        return Ok(padded.join("\n"));
    }
    let ninvisible = char_len(header).saturating_sub(visible_width);
    let width = width.saturating_add(ninvisible);
    Ok(match alignment {
        Align::Left => pad(Pad::Right, width, header),
        Align::Center => pad(Pad::Both, width, header),
        Align::NoAlign => header.to_owned(),
        // CATCH-ALL: "right", "decimal" (and any other value) pad on the left.
        _ => pad(Pad::Left, width, header),
    })
}

/// `_wrap_text_to_colwidths(list_of_lists, colwidths, numparses, missingval)`.
fn wrap_text_to_colwidths(
    rows: &[Vec<PyValue>],
    colwidths: &[Option<i64>],
    numparses: &[bool],
    missingval: &str,
) -> Result<Vec<Vec<PyValue>>, TabulateError> {
    let mut numparses = numparses.to_vec();
    let num_cols = rows.first().map_or(0, Vec::len);
    while numparses.len() < num_cols {
        numparses.push(true);
    }
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let mut new_row = Vec::with_capacity(row.len());
        for ((cell, width), &numparse) in row.iter().zip(colwidths).zip(&numparses) {
            if is_number(cell) && numparse {
                new_row.push(cell.clone());
                continue;
            }
            let Some(width) = *width else {
                new_row.push(cell.clone());
                continue;
            };
            let mut wrapper = textwrap::TextWrapper::new(width, textwrap::Kind::Tabulate);
            let casted = if matches!(cell, PyValue::None) {
                missingval.to_owned()
            } else if matches!(cell, PyValue::Str(s) if s.is_empty()) || is_number(cell) {
                py_fmt::str(cell)
            } else {
                cast_cell(cell, numparse)?
            };
            let mut wrapped = Vec::new();
            for line in py_str::splitlines(&casted, false) {
                if py_str::strip(line).is_empty() {
                    continue;
                }
                wrapped.push(wrapper.wrap(line)?.join("\n"));
            }
            new_row.push(PyValue::Str(wrapped.join("\n")));
        }
        result.push(new_row);
    }
    Ok(result)
}

/// `str(_type(cell, numparse)(cell))` (note `numparse` lands in `has_invisible`).
fn cast_cell(cell: &PyValue, numparse: bool) -> Result<String, TabulateError> {
    let ty = value_type(cell, numparse, true)?;
    match ty {
        Ty::Str => Ok(py_fmt::str(cell)),
        Ty::NoneType => Err(TabulateError::new("TypeError", "NoneType takes no arguments")),
        Ty::Bool => Ok(py_fmt::str(&PyValue::Bool(cell.is_truthy()))),
        Ty::Int => match cell {
            PyValue::Str(s) => int_str(s),
            PyValue::Bool(b) => Ok(if *b { "1" } else { "0" }.to_owned()),
            // CATCH-ALL: int values (only `str`, `bool` and `int` reach an int type).
            other => Ok(py_fmt::str(other)),
        },
        Ty::Float => match cell {
            PyValue::Str(_) => py_builtins::float(cell)
                .map(py_fmt::float_repr)
                .map_err(|e| TabulateError::new(e.python_type(), e.to_string())),
            // CATCH-ALL: numbers were kept by the caller.
            other => Ok(match to_float(other)? {
                Some(f) => py_fmt::float_repr(f),
                None => py_fmt::str(other),
            }),
        },
    }
}

fn pad_cells(cells: &[String], padding: usize) -> Vec<String> {
    let p = " ".repeat(padding);
    cells.iter().map(|c| format!("{p}{c}{p}")).collect()
}

fn build_simple_row(cells: &[String], begin: &str, sep: &str, end: &str) -> String {
    let s = format!("{begin}{}{end}", cells.join(sep));
    py_str::rstrip(&s).to_owned()
}

fn build_line(colwidths: &[usize], line: &Line) -> String {
    let cells: Vec<String> = colwidths.iter().map(|&w| line.hline.repeat(w)).collect();
    build_simple_row(&cells, line.begin, line.sep, line.end)
}

/// `_append_multiline_row` (`rowalign=None`: top).
fn append_multiline_row(
    lines: &mut Vec<String>,
    cells: &[String],
    padded_widths: &[usize],
    rowfmt: &DataRow,
    pad: usize,
) -> Result<(), TabulateError> {
    let colwidths: Vec<usize> = padded_widths.iter().map(|w| w.saturating_sub(pad.saturating_mul(2))).collect();
    let cells_lines: Vec<Vec<&str>> = cells.iter().map(|c| py_str::splitlines(c, false)).collect();
    let nlines = cells_lines
        .iter()
        .map(Vec::len)
        .max()
        .ok_or_else(|| TabulateError::new("ValueError", "max() arg is an empty sequence"))?;
    let aligned: Vec<Vec<String>> = cells_lines
        .iter()
        .zip(&colwidths)
        .map(|(cl, &w)| {
            let mut v: Vec<String> = cl.iter().map(|s| (*s).to_owned()).collect();
            while v.len() < nlines {
                v.push(" ".repeat(w));
            }
            v
        })
        .collect();
    for i in 0..nlines {
        let ln: Vec<String> = aligned.iter().map(|cl| cl.get(i).cloned().unwrap_or_default()).collect();
        let padded = if ln.is_empty() { ln } else { pad_cells(&ln, pad) };
        lines.push(build_simple_row(&padded, rowfmt.begin, rowfmt.sep, rowfmt.end));
    }
    Ok(())
}

fn append_row(
    lines: &mut Vec<String>,
    row: &TRow,
    padded_widths: &[usize],
    rowfmt: &DataRow,
    pad: usize,
    is_multiline: bool,
) -> Result<(), TabulateError> {
    match (row, is_multiline) {
        (TRow::Cells(cells), false) => {
            let padded = if cells.is_empty() { cells.clone() } else { pad_cells(cells, pad) };
            lines.push(build_simple_row(&padded, rowfmt.begin, rowfmt.sep, rowfmt.end));
        }
        (TRow::Cells(cells), true) => append_multiline_row(lines, cells, padded_widths, rowfmt, pad)?,
        // `_pad_row(SEPARATING_LINE)` returns the string; `sep.join("\x01")` is "\x01".
        (TRow::Sep, false) => {
            lines.push(build_simple_row(&[SEPARATING_LINE.to_owned()], rowfmt.begin, rowfmt.sep, rowfmt.end));
        }
        // Multiline: the string is iterated as one cell "\x01".
        (TRow::Sep, true) => {
            append_multiline_row(lines, &[SEPARATING_LINE.to_owned()], padded_widths, rowfmt, pad)?;
        }
    }
    Ok(())
}

/// `_format_table(fmt, headers, headersaligns, rows, colwidths, colaligns, is_multiline, rowaligns)`.
fn format_table(
    fmt: &Format,
    headers: &[String],
    _headersaligns: &[Align],
    rows: &[TRow],
    colwidths: &[usize],
    is_multiline: bool,
    rowaligns_len: usize,
) -> Result<String, TabulateError> {
    let mut lines: Vec<String> = Vec::new();
    let pad = fmt.padding;
    let padded_widths: Vec<usize> = colwidths.iter().map(|w| w.saturating_add(pad.saturating_mul(2))).collect();

    lines.push(build_line(&padded_widths, &fmt.lineabove));
    if !headers.is_empty() {
        append_row(&mut lines, &TRow::Cells(headers.to_vec()), &padded_widths, &fmt.headerrow, pad, is_multiline)?;
        lines.push(build_line(&padded_widths, &fmt.linebelowheader));
    }
    if let Some((last, init)) = rows.split_last() {
        // zip(rows[:-1], rowaligns): rowaligns has one entry per non-separator row.
        for row in init.iter().take(rowaligns_len) {
            if !matches!(row, TRow::Sep) {
                append_row(&mut lines, row, &padded_widths, &fmt.datarow, pad, is_multiline)?;
            }
            lines.push(build_line(&padded_widths, &fmt.linebetweenrows));
        }
        if rowaligns_len == 0 {
            return Err(TabulateError::new("IndexError", "list index out of range"));
        }
        append_row(&mut lines, last, &padded_widths, &fmt.datarow, pad, is_multiline)?;
    }
    lines.push(build_line(&padded_widths, &fmt.linebelow));
    if !headers.is_empty() || !rows.is_empty() { Ok(lines.join("\n")) } else { Ok(String::new()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> PyValue {
        PyValue::Str(v.to_owned())
    }

    #[test]
    fn grid_table_basic() {
        let rows = vec![PyValue::List(vec![s("a"), PyValue::Int(1)]), PyValue::List(vec![s("bb"), PyValue::Int(22)])];
        let out = tabulate(&rows, &Headers::strs(&["Name", "N"]), &Options::new(TableFmt::Grid)).unwrap();
        assert_eq!(
            out,
            "+--------+-----+\n| Name   |   N |\n+========+=====+\n| a      |   1 |\n+--------+-----+\n| bb     |  22 |\n+--------+-----+"
        );
    }

    #[test]
    fn empty_table_is_empty_string() {
        assert_eq!(tabulate(&[], &Headers::Keys, &Options::new(TableFmt::Grid)).unwrap(), "");
    }

    #[test]
    fn thousands_separator_regex() {
        for (t, want) in [
            (".", false),
            ("1", true),
            ("1.", true),
            (".1", true),
            ("1000", false),
            ("1,000", true),
            ("1,0000", false),
            ("1,000.1234", true),
            ("+1,000.1234", true),
            ("-1,000.1234", true),
            ("", true),
            ("1,000\n", true),
            ("-.5", false),
        ] {
            assert_eq!(is_number_with_thousands_separator(t), want, "{t:?}");
        }
    }
}
