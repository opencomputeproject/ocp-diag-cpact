// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The `csv` module's writer as CPACT uses it: `csv.writer(fh)` / `csv.DictWriter(fh, ...)`
//! with the default `excel` dialect (`delimiter=","`, `quotechar='"'`, `doublequote=True`,
//! `lineterminator="\r\n"`, `quoting=QUOTE_MINIMAL`).
//!
//! Moved here from `cpact_results::result_builder::report` (consolidation pass 2).
//!
//! Python reference: CPython v3.11.9 `Modules/_csv.c` (`csv_writerow`, `join_append`,
//! `join_check_rec_size`: a row of a single empty field is written as `""`).

use crate::py_fmt;
use crate::value::PyValue;

/// One field as `csv.writer` writes it: `None` → empty, floats with `repr()`, everything
/// else with `str()`; quoted (with `"` doubled) when it contains the delimiter, the quote
/// character or a line break.
#[must_use]
pub fn format_field(value: &PyValue) -> String {
    let text = match value {
        PyValue::None => String::new(),
        // csv uses repr() for floats and str() for everything else.
        PyValue::Float(f) => py_fmt::float_repr(*f),
        other => py_fmt::str(other),
    };
    if text.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

/// `writer.writerow(fields)` appended to `out`: fields joined by `,`, terminated by
/// `\r\n`; a row of one empty field is written as `""`.
pub fn writerow(out: &mut String, fields: &[PyValue]) {
    if let [only] = fields
        && format_field(only).is_empty()
    {
        out.push_str("\"\"\r\n");
        return;
    }
    let cells: Vec<String> = fields.iter().map(format_field).collect();
    out.push_str(&cells.join(","));
    out.push_str("\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_matches_python() {
        let s = |x: &str| PyValue::Str(x.into());
        let mut out = String::new();
        writerow(&mut out, &[s("")]);
        writerow(&mut out, &[s("x,y"), s("q\"z")]);
        writerow(&mut out, &[s("l\nm"), s(" s ")]);
        writerow(&mut out, &[PyValue::List(vec![s("x"), s("y")]), PyValue::None, PyValue::Float(1.5)]);
        writerow(&mut out, &[]);
        writerow(&mut out, &[s("\r")]);
        assert_eq!(out, "\"\"\r\n\"x,y\",\"q\"\"z\"\r\n\"l\nm\", s \r\n\"['x', 'y']\",,1.5\r\n\r\n\"\r\"\r\n");
    }
}
