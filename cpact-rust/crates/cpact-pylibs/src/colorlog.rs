// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of `colorlog` 6.10.1 `ColoredFormatter` as configured by `cpact/utils/logger_utils.py`.
//!
//! Python reference: `colorlog/{formatter,escape_codes}.py` 6.10.1 (oracle
//! `.oracle/python311/Lib/site-packages/colorlog`).
//!
//! CPACT's console handler (`cpact/utils/logger_utils.py:144`):
//! `ColoredFormatter("[%(log_color)s%(levelname)s%(reset)s] %(message)s", log_colors={...})`
//! with no `stream`, so colouring depends only on the environment: `FORCE_COLOR` set →
//! colours; else `NO_COLOR` set → none; else colours. The escape codes are then removed
//! (redirected stream) or kept (console) by colorama's wrapper around `sys.stderr`.

use cpact_pyshim::py_logging::{Format, Formatter, LogRecord};
use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_sys::TextStream;
use cpact_pyshim::value::PyValue;
use std::sync::{Arc, Once};

/// `import colorlog`: `colorlog.formatter` imports `logging` first, then
/// `colorlog.escape_codes` runs `colorama.init(strip=False)` on Windows. Runs once, like a
/// module import.
pub fn import() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        cpact_pyshim::py_logging::import();
        if cfg!(windows) {
            // init(strip=False) cannot raise (wrap=True).
            let _ = crate::colorama::init(false, None, Some(false), true);
        }
    });
}

/// `esc(*codes)`.
fn esc(codes: &[u32]) -> String {
    let joined: Vec<String> = codes.iter().map(u32::to_string).collect();
    format!("\x1b[{}m", joined.join(";"))
}

const FOREGROUND: [(&str, u32); 16] = [
    ("black", 30),
    ("red", 31),
    ("green", 32),
    ("yellow", 33),
    ("blue", 34),
    ("purple", 35),
    ("cyan", 36),
    ("white", 37),
    ("light_black", 90),
    ("light_red", 91),
    ("light_green", 92),
    ("light_yellow", 93),
    ("light_blue", 94),
    ("light_purple", 95),
    ("light_cyan", 96),
    ("light_white", 97),
];

const BACKGROUND: [(&str, u32); 24] = [
    ("black", 40),
    ("red", 41),
    ("green", 42),
    ("yellow", 43),
    ("blue", 44),
    ("purple", 45),
    ("cyan", 46),
    ("white", 47),
    ("light_black", 100),
    ("light_red", 101),
    ("light_green", 102),
    ("light_yellow", 103),
    ("light_blue", 104),
    ("light_purple", 105),
    ("light_cyan", 106),
    ("light_white", 107),
    ("bold_black", 100),
    ("bold_red", 101),
    ("bold_green", 102),
    ("bold_yellow", 103),
    ("bold_blue", 104),
    ("bold_purple", 105),
    ("bold_cyan", 106),
    ("bold_white", 107),
];

fn fg(name: &str) -> Option<u32> {
    FOREGROUND.iter().find(|(n, _)| *n == name).map(|&(_, c)| c)
}

/// `"%d" % code` for `0..=255` (exact decimal spelling only).
fn color_256(digits: &str) -> Option<u32> {
    digits.parse::<u32>().ok().filter(|&n| n < 256 && n.to_string() == digits)
}

/// `colorlog.escape_codes.escape_codes[name]`.
#[must_use]
pub fn escape_code(name: &str) -> Option<String> {
    match name {
        "reset" => return Some(esc(&[0])),
        "bold" => return Some(esc(&[1])),
        "thin" => return Some(esc(&[2])),
        // CATCH-ALL: the generated names below.
        _ => {}
    }
    if let Some(c) = fg(name) {
        return Some(esc(&[c]));
    }
    for (prefix, lead) in [("bold_", 1), ("thin_", 2)] {
        if let Some(c) = name.strip_prefix(prefix).and_then(fg) {
            return Some(esc(&[lead, c]));
        }
    }
    if let Some(rest) = name.strip_prefix("fg_") {
        if let Some(c) = fg(rest) {
            return Some(esc(&[c]));
        }
        for (prefix, lead) in [("bold_", 1), ("thin_", 2)] {
            if let Some(c) = rest.strip_prefix(prefix).and_then(fg) {
                return Some(esc(&[lead, c]));
            }
        }
        if let Some(n) = color_256(rest) {
            return Some(esc(&[38, 5, n]));
        }
    }
    if let Some(rest) = name.strip_prefix("bg_") {
        if let Some(&(_, c)) = BACKGROUND.iter().find(|(n, _)| *n == rest) {
            return Some(esc(&[c]));
        }
        if let Some(n) = color_256(rest) {
            return Some(esc(&[48, 5, n]));
        }
    }
    None
}

/// `parse_colors(string)`.
///
/// # Errors
/// `KeyError: 'name'` for an unknown colour name.
pub fn parse_colors(string: &str) -> Result<String, PyException> {
    let mut out = String::new();
    for n in string.split(',').filter(|n| !n.is_empty()) {
        let code =
            escape_code(n).ok_or_else(|| PyException::builtin("KeyError", cpact_pyshim::py_fmt::str_repr(n)))?;
        out.push_str(&code);
    }
    Ok(out)
}

/// `colorlog.formatter.default_log_colors`.
pub const DEFAULT_LOG_COLORS: [(&str, &str); 5] =
    [("DEBUG", "white"), ("INFO", "green"), ("WARNING", "yellow"), ("ERROR", "red"), ("CRITICAL", "bold_red")];

/// `default_formats["%"]`.
pub const DEFAULT_FORMAT: &str = "%(log_color)s%(levelname)s:%(name)s:%(message)s";

/// Keyword arguments of `ColoredFormatter(...)` (style `'%'`, `validate=True`).
#[derive(Default, Clone)]
pub struct ColoredFormatterOptions {
    pub fmt: Option<String>,
    pub datefmt: Option<String>,
    /// `None` = `default_log_colors`.
    pub log_colors: Option<Vec<(String, String)>>,
    /// `reset=True` unless `Some(false)`.
    pub reset: Option<bool>,
    pub secondary_log_colors: Vec<(String, Vec<(String, String)>)>,
    pub stream: Option<Arc<dyn TextStream>>,
    pub no_color: bool,
    pub force_color: bool,
}

/// `colorlog.ColoredFormatter`.
pub struct ColoredFormatter {
    base: Formatter,
    log_colors: Vec<(String, String)>,
    secondary_log_colors: Vec<(String, Vec<(String, String)>)>,
    reset: bool,
    stream: Option<Arc<dyn TextStream>>,
    no_color: bool,
    force_color: bool,
}

impl std::fmt::Debug for ColoredFormatter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColoredFormatter")
            .field("fmt", &self.base.fmt())
            .field("log_colors", &self.log_colors)
            .field("reset", &self.reset)
            .finish_non_exhaustive()
    }
}

/// `dict.get(item, "")` on an ordered (key, value) list.
fn get_color<'a>(colors: &'a [(String, String)], item: &str) -> &'a str {
    colors.iter().rev().find(|(k, _)| k == item).map_or("", |(_, v)| v.as_str())
}

impl ColoredFormatter {
    /// `ColoredFormatter(fmt, datefmt, style='%', log_colors, reset, secondary_log_colors,
    /// validate=True, stream, no_color, force_color)`.
    ///
    /// # Errors
    /// `logging.Formatter` validation (`ValueError`).
    pub fn new(opts: ColoredFormatterOptions) -> Result<Self, PyException> {
        let fmt = opts.fmt.unwrap_or_else(|| DEFAULT_FORMAT.to_owned());
        let base = Formatter::new(Some(&fmt), opts.datefmt.as_deref())?;
        let log_colors = opts
            .log_colors
            .unwrap_or_else(|| DEFAULT_LOG_COLORS.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())).collect());
        Ok(Self {
            base,
            log_colors,
            secondary_log_colors: opts.secondary_log_colors,
            reset: opts.reset.unwrap_or(true),
            stream: opts.stream,
            no_color: opts.no_color,
            force_color: opts.force_color,
        })
    }

    /// CPACT's console formatter (`cpact/utils/logger_utils.py:144-153`).
    ///
    /// # Errors
    /// None in practice (the format is valid); kept for the constructor's signature.
    pub fn cpact_console() -> Result<Self, PyException> {
        // Python reference: cpact/utils/logger_utils.py:144
        Self::new(ColoredFormatterOptions {
            fmt: Some("[%(log_color)s%(levelname)s%(reset)s] %(message)s".to_owned()),
            log_colors: Some(
                [("DEBUG", "cyan"), ("INFO", "green"), ("WARNING", "yellow"), ("ERROR", "red"), ("CRITICAL", "bold_red")]
                    .iter()
                    .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                    .collect(),
            ),
            ..ColoredFormatterOptions::default()
        })
    }

    /// `_colorize()`.
    #[must_use]
    pub fn colorize(&self) -> bool {
        if self.force_color || std::env::var_os("FORCE_COLOR").is_some() {
            return true;
        }
        if self.no_color || std::env::var_os("NO_COLOR").is_some() {
            return false;
        }
        if let Some(s) = &self.stream
            && !s.isatty()
        {
            return false;
        }
        true
    }
}

/// `_escape_code_map(item)`: the record's extra attributes (escape codes, `log_color`,
/// `<name>_log_color`), blanked when colour is off.
struct EscapeMap {
    log_color: String,
    secondary: Vec<(String, String)>,
    colorize: bool,
}

impl EscapeMap {
    fn get(&self, key: &str) -> Option<String> {
        let blank = |s: String| if self.colorize { s } else { String::new() };
        if let Some(c) = escape_code(key) {
            return Some(blank(c));
        }
        if key == "log_color" {
            return Some(blank(self.log_color.clone()));
        }
        self.secondary.iter().find(|(k, _)| k == key).map(|(_, v)| blank(v.clone()))
    }
}

impl Format for ColoredFormatter {
    fn base(&self) -> &Formatter {
        &self.base
    }

    /// `ColoredFormatter.formatMessage(record)`.
    fn format_message(&self, record: &LogRecord) -> Result<String, PyException> {
        let item = record.levelname.as_str();
        let log_color = parse_colors(get_color(&self.log_colors, item))?;
        let mut secondary = Vec::with_capacity(self.secondary_log_colors.len());
        for (name, colors) in &self.secondary_log_colors {
            let key = format!("{name}_log_color");
            // codes.setdefault(key, ...): the value is computed (and may raise) first.
            let value = parse_colors(get_color(colors, item))?;
            if escape_code(&key).is_none() && key != "log_color" && !secondary.iter().any(|(k, _): &(String, String)| *k == key) {
                secondary.push((key, value));
            }
        }
        let escapes = EscapeMap { log_color, secondary, colorize: self.colorize() };
        let lookup = |k: &str| escapes.get(k).map(PyValue::Str);
        let mut message = self.base.style_format(record, Some(&lookup))?;
        // _append_reset
        let reset = escapes.get("reset").unwrap_or_default();
        if self.reset && !message.ends_with(&reset) {
            message.push_str(&reset);
        }
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_table() {
        assert_eq!(escape_code("bold_red").as_deref(), Some("\x1b[1;31m"));
        assert_eq!(escape_code("fg_thin_light_blue").as_deref(), Some("\x1b[2;94m"));
        assert_eq!(escape_code("bg_bold_red").as_deref(), Some("\x1b[101m"));
        assert_eq!(escape_code("fg_200").as_deref(), Some("\x1b[38;5;200m"));
        assert_eq!(escape_code("bg_07"), None);
        assert_eq!(parse_colors("red,,bg_white").unwrap(), "\x1b[31m\x1b[47m");
        assert_eq!(parse_colors("nope").unwrap_err().final_line(), "KeyError: 'nope'");
    }
}
