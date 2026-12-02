// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `rich.console.Console` (13.9.4): environment detection, `print()` of markup strings,
//! blank lines and tables, and the text written to the output file.

use cpact_pyshim::py_str;

use super::RichError;
use super::segment::{Segment, split_and_crop_lines};
use super::style::{ColorSystem, Style};
use super::table::Table;
use super::text::{Justify, Overflow, Text, render_markup, repr_highlight};

/// `rich._win32_console` writes at most this many characters per `write()` call
/// (`MAX_WRITE = 32 * 1024 // 4`).
// Python reference: rich/console.py:2056
const MAX_WRITE: usize = 32 * 1024 / 4;

/// What rich appends to `UnicodeEncodeError.reason` when the standard (non-legacy) write
/// path fails to encode.
// Python reference: rich/console.py:2083
pub const ENCODE_ERROR_HINT: &str = "\n*** You may need to add PYTHONIOENCODING=utf-8 to your environment ***";

/// The inputs `Console()` reads when every argument is left at its default: the
/// environment, and probes of `sys.stdout` and the terminal. The probes are OS calls
/// (`isatty`, `os.get_terminal_size` on the std streams, `GetConsoleMode` for
/// `ENABLE_VIRTUAL_TERMINAL_PROCESSING`), which the caller performs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConsoleEnvironment {
    /// `sys.platform == "win32"`
    pub windows: bool,
    /// `os.environ` (only `COLUMNS`, `LINES`, `FORCE_COLOR`, `NO_COLOR`, `TERM`,
    /// `COLORTERM` are read).
    pub env: Vec<(String, String)>,
    /// `sys.stdout.isatty()`
    pub stdout_isatty: bool,
    /// The first successful `os.get_terminal_size(fd)` over stdout, stderr (Windows) or
    /// stdin, stdout, stderr (POSIX); `None` if all fail.
    pub terminal_size: Option<(i64, i64)>,
    /// Windows: `GetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE))` succeeded with
    /// `ENABLE_VIRTUAL_TERMINAL_PROCESSING` set.
    pub windows_vt: bool,
    /// Windows: `windows_vt` and Windows 10 build >= 15063 (or newer major version).
    pub windows_truecolor: bool,
    /// `sys.stdout.encoding`
    pub stdout_encoding: String,
}

impl ConsoleEnvironment {
    fn get(&self, key: &str) -> Option<&str> {
        self.env.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// The console properties that affect output (`Console.width`, `legacy_windows`,
/// `is_terminal`, `color_system`, `encoding`, `no_color`) plus the write path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleState {
    /// `Console.width`
    pub width: i64,
    /// `Console.legacy_windows`
    pub legacy_windows: bool,
    /// `Console.is_terminal`
    pub is_terminal: bool,
    /// `Console._color_system`
    pub color_system: Option<ColorSystem>,
    /// `Console.encoding` (lower case)
    pub encoding: String,
    /// `Console.no_color`
    pub no_color: bool,
    /// Writes go through `LegacyWindowsTerm` (Windows, legacy console, and the file is
    /// `sys.stdout`/`sys.stderr`): one write per segment, no escape codes.
    pub legacy_render: bool,
    /// `sys.platform == "win32"` (long outputs are written in batches of 8192 characters).
    pub windows: bool,
}

/// `str.isdigit()` for `COLUMNS`/`LINES` (Unicode decimal digits; see the accepted
/// differences for other numeric characters).
fn is_digit_str(s: &str) -> bool {
    !s.is_empty() && s.chars().all(py_str::is_decimal)
}

fn py_int(s: &str) -> i64 {
    cpact_pyshim::py_ops::int_from_str(s).and_then(|i| i.to_c_long().ok()).unwrap_or(i64::MAX)
}

/// What `Console()` (all defaults, writing to `sys.stdout`) detects.
#[must_use]
pub fn detect(env: &ConsoleEnvironment) -> ConsoleState {
    let legacy_windows = env.windows && !env.windows_vt;
    let legacy = i64::from(legacy_windows);
    let init_width = env.get("COLUMNS").filter(|c| is_digit_str(c)).map(|c| py_int(c).saturating_sub(legacy));
    let init_height = env.get("LINES").filter(|l| is_digit_str(l)).map(py_int);
    let no_color = env.get("NO_COLOR").is_some();
    let is_terminal = env.get("FORCE_COLOR").is_some() || env.stdout_isatty;
    let term = py_str::lower(env.get("TERM").unwrap_or(""));
    let is_dumb = is_terminal && (term == "dumb" || term == "unknown");
    let color_system = if !is_terminal || is_dumb {
        None
    } else if env.windows {
        Some(if legacy_windows {
            ColorSystem::Windows
        } else if env.windows_truecolor {
            ColorSystem::TrueColor
        } else {
            ColorSystem::EightBit
        })
    } else {
        let colorterm = py_str::lower(py_str::strip(env.get("COLORTERM").unwrap_or("")));
        if colorterm == "truecolor" || colorterm == "24bit" {
            Some(ColorSystem::TrueColor)
        } else {
            let term = py_str::lower(py_str::strip(env.get("TERM").unwrap_or("")));
            let colors = term.rsplit_once('-').map_or(term.as_str(), |(_, c)| c);
            Some(match colors {
                "kitty" | "256color" => ColorSystem::EightBit,
                // CATCH-ALL: `_TERM_COLORS.get(colors, ColorSystem.STANDARD)`
                _ => ColorSystem::Standard,
            })
        }
    };
    let width = if let (Some(w), Some(_)) = (init_width, init_height) {
        w.saturating_sub(legacy)
    } else if is_dumb {
        80
    } else {
        let mut width = env.terminal_size.map_or(0, |(w, _)| w);
        if let Some(c) = env.get("COLUMNS").filter(|c| is_digit_str(c)) {
            width = py_int(c);
        }
        if width == 0 {
            width = 80;
        }
        init_width.unwrap_or(width.saturating_sub(legacy))
    };
    let encoding = if env.stdout_encoding.is_empty() { "utf-8".to_owned() } else { py_str::lower(&env.stdout_encoding) };
    ConsoleState {
        width,
        legacy_windows,
        is_terminal,
        color_system,
        encoding,
        no_color,
        legacy_render: env.windows && legacy_windows,
        windows: env.windows,
    }
}

/// `ConsoleOptions`
#[derive(Clone, Debug)]
pub(crate) struct Options {
    pub(crate) max_width: i64,
    pub(crate) legacy_windows: bool,
    encoding: String,
    pub(crate) justify: Option<Justify>,
    pub(crate) overflow: Option<Overflow>,
    pub(crate) no_wrap: Option<bool>,
    pub(crate) highlight: Option<bool>,
    pub(crate) height: Option<i64>,
}

impl Options {
    /// `ConsoleOptions.ascii_only`
    pub(crate) fn ascii_only(&self) -> bool {
        !self.encoding.starts_with("utf")
    }

    /// `update_width(width)`
    pub(crate) fn update_width(&self, width: i64) -> Options {
        let mut o = self.clone();
        o.max_width = width.max(0);
        o
    }
}

/// What one `console.print(...)` call writes, in write order. Concatenated, the pieces
/// are the output text; they matter only when the stream cannot encode a piece (Python
/// writes the pieces before it).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// The `file.write()` arguments.
    pub pieces: Vec<String>,
    /// The standard write path: a `UnicodeEncodeError` gets [`ENCODE_ERROR_HINT`]
    /// appended to its reason (the legacy Windows path does not).
    pub adds_encode_hint: bool,
}

impl Output {
    /// All pieces joined.
    #[must_use]
    pub fn text(&self) -> String {
        self.pieces.concat()
    }
}

/// `rich.console.Console` with the defaults CPACT uses (`markup`, `emoji`, `highlight`
/// on; `ReprHighlighter`; default theme; `soft_wrap` off; `tab_size` 8).
#[derive(Clone, Debug)]
pub struct Console {
    state: ConsoleState,
}

impl Console {
    /// A console with the given (detected or explicit) state.
    #[must_use]
    pub fn new(state: ConsoleState) -> Self {
        Self { state }
    }

    /// `Console()` for the given environment.
    #[must_use]
    pub fn from_environment(env: &ConsoleEnvironment) -> Self {
        Self::new(detect(env))
    }

    /// The console state.
    #[must_use]
    pub fn state(&self) -> &ConsoleState {
        &self.state
    }

    /// `Console.options`
    pub(crate) fn options(&self) -> Options {
        Options {
            max_width: self.state.width,
            legacy_windows: self.state.legacy_windows,
            encoding: self.state.encoding.clone(),
            justify: None,
            overflow: None,
            no_wrap: Some(false),
            highlight: None,
            height: None,
        }
    }

    /// `render_str(text, markup=None, highlight=highlight)` with the console defaults.
    pub(crate) fn render_str_markup(&self, text: &str, highlight: bool) -> Result<Text, RichError> {
        let rich_text = render_markup(text, super::style::StyleRef::empty(), true)?;
        if highlight {
            let mut highlighted = repr_highlight(rich_text.plain())?;
            highlighted.copy_styles(&rich_text);
            return Ok(highlighted);
        }
        Ok(rich_text)
    }

    /// `console.render(text_str, options)`
    pub(crate) fn render_str_segments(&self, text: &str, options: &Options) -> Result<Vec<Segment>, RichError> {
        if options.max_width < 1 {
            return Ok(Vec::new());
        }
        let rich_text = self.render_str_markup(text, options.highlight.unwrap_or(true))?;
        render_text(&rich_text, options)
    }

    /// `console.print(text)` for a `str` (markup, emoji codes and highlighting applied).
    ///
    /// # Errors
    /// `rich.errors.MarkupError` for unbalanced closing tags, and the Python exceptions a
    /// style definition can raise.
    pub fn print_str(&self, text: &str) -> Result<Output, RichError> {
        let rich_text = self.render_str_markup(text, true)?;
        let joined = Text::new(" ", super::style::StyleRef::empty()).join(std::slice::from_ref(&rich_text));
        let options = self.print_options();
        let segments = if options.max_width < 1 { Vec::new() } else { render_text(&joined, &options)? };
        Ok(self.write(segments))
    }

    /// `console.print()`: a blank line.
    #[must_use]
    pub fn print_newline(&self) -> Output {
        let options = self.print_options();
        let segments = if options.max_width < 1 { Vec::new() } else { vec![Segment::line()] };
        self.write(segments)
    }

    /// `console.print(table)`
    ///
    /// # Errors
    /// As [`Console::print_str`], for the cells' markup and the column styles.
    pub fn print_table(&self, table: &Table) -> Result<Output, RichError> {
        let options = self.print_options();
        let segments = if options.max_width < 1 { Vec::new() } else { table.render(self, &options)? };
        Ok(self.write(segments))
    }

    /// The options `print()` renders with (`update(justify=None, no_wrap=None, ...)`).
    fn print_options(&self) -> Options {
        let mut o = self.options();
        o.no_wrap = None;
        o
    }

    /// `print`'s crop to `self.width` and `_write_buffer`.
    fn write(&self, segments: Vec<Segment>) -> Output {
        let buffer: Vec<Segment> = split_and_crop_lines(segments, self.state.width, &Style::null(), false, true)
            .into_iter()
            .flatten()
            .collect();
        if self.state.legacy_render {
            return Output { pieces: buffer.into_iter().map(|s| s.text).collect(), adds_encode_hint: false };
        }
        let text = self.render_buffer(&buffer);
        let pieces = if !self.state.windows || text.chars().count() <= MAX_WRITE {
            vec![text]
        } else {
            let mut pieces = Vec::new();
            let mut batch = String::new();
            let mut size: usize = 0;
            for line in py_str::splitlines(&text, true) {
                let n = line.chars().count();
                if size.saturating_add(n) > MAX_WRITE && !batch.is_empty() {
                    pieces.push(std::mem::take(&mut batch));
                    size = 0;
                }
                batch.push_str(line);
                size = size.saturating_add(n);
            }
            if !batch.is_empty() {
                pieces.push(batch);
            }
            pieces
        };
        Output { pieces, adds_encode_hint: true }
    }

    /// `Console._render_buffer(buffer)`
    fn render_buffer(&self, buffer: &[Segment]) -> String {
        let color_system = self.state.color_system;
        let remove_color = self.state.no_color && color_system.is_some();
        let mut out = String::new();
        for seg in buffer {
            let style =
                if remove_color && seg.style.is_truthy() { seg.style.without_color() } else { seg.style.clone() };
            if style.is_truthy() {
                out.push_str(&style.render(&seg.text, color_system, self.state.legacy_windows));
            } else {
                out.push_str(&seg.text);
            }
        }
        out
    }
}

/// `Text.__rich_console__(console, options)`
pub(crate) fn render_text(text: &Text, options: &Options) -> Result<Vec<Segment>, RichError> {
    let justify = text.justify.or(options.justify).unwrap_or(Justify::Default);
    let overflow = text.overflow.or(options.overflow).unwrap_or(Overflow::Fold);
    let no_wrap = text.no_wrap.or(options.no_wrap).unwrap_or(false);
    let lines = text.wrap(options.max_width, Some(justify), Some(overflow), 8, Some(no_wrap))?;
    let all_lines = Text::new("\n", super::style::StyleRef::empty()).join(&lines);
    all_lines.render(&text.end)
}
