// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of `colorama` 0.4.6 behaviour CPACT relies on (`init()` stream wrapping on Windows, `Fore`/`Style` codes).
//!
//! Python reference: `colorama/{ansi,ansitowin32,initialise}.py` 0.4.6 (oracle
//! `.oracle/python311/Lib/site-packages/colorama`).
//!
//! CPACT calls `init()` twice, both at import time of `cpact.main` (before `main()` runs):
//! 1. `colorlog.escape_codes` (imported by `cpact.utils.logger_utils`) runs
//!    `colorama.init(strip=False)` on Windows ([`crate::colorlog::import`]). With redirected
//!    streams nothing is wrapped (no conversion, no strip, no autoreset).
//! 2. `cpact.result_builder.result_builder` runs `init(autoreset=True)` on every platform.
//!    A redirected stream gets `strip=True`: `sys.stdout`/`sys.stderr` become a
//!    [`StreamWrapper`] that removes ANSI sequences and flushes after every piece of text,
//!    so a `UnicodeEncodeError` (D1) is raised from `write_plain_text` for the piece
//!    between escape sequences, at that piece's position. On a VT console the stream is
//!    wrapped for autoreset only (`ESC[0m` after every write).
//!
//! The Win32 console API (`winapi_test`, `enable_vt_processing`, legacy-console
//! conversion, `SetConsoleTitle`) needs FFI, which this crate cannot use: it goes through
//! the [`Win32Console`] hook. The default hook decides from `IsTerminal` alone (Windows 10+
//! behaviour, where `SetConsoleMode(ENABLE_VIRTUAL_TERMINAL_PROCESSING)` succeeds on a
//! console) and performs no console calls.

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_sys::{self, StreamError, TextStream};
use std::io::IsTerminal as _;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------
// ansi.py
// ---------------------------------------------------------------------------------------

/// `colorama.ansi.CSI`.
pub const CSI: &str = "\x1b[";
/// `colorama.ansi.OSC`.
pub const OSC: &str = "\x1b]";
/// `colorama.ansi.BEL`.
pub const BEL: &str = "\x07";

/// `code_to_chars(code)`.
#[must_use]
pub fn code_to_chars(code: u32) -> String {
    format!("{CSI}{code}m")
}

/// `set_title(title)`.
#[must_use]
pub fn set_title(title: &str) -> String {
    format!("{OSC}2;{title}{BEL}")
}

/// `clear_screen(mode=2)`.
#[must_use]
pub fn clear_screen(mode: u32) -> String {
    format!("{CSI}{mode}J")
}

/// `clear_line(mode=2)`.
#[must_use]
pub fn clear_line(mode: u32) -> String {
    format!("{CSI}{mode}K")
}

/// `colorama.Fore`.
#[derive(Debug, Clone, Copy)]
pub struct Fore;

impl Fore {
    pub const BLACK: &'static str = "\x1b[30m";
    pub const RED: &'static str = "\x1b[31m";
    pub const GREEN: &'static str = "\x1b[32m";
    pub const YELLOW: &'static str = "\x1b[33m";
    pub const BLUE: &'static str = "\x1b[34m";
    pub const MAGENTA: &'static str = "\x1b[35m";
    pub const CYAN: &'static str = "\x1b[36m";
    pub const WHITE: &'static str = "\x1b[37m";
    pub const RESET: &'static str = "\x1b[39m";
    pub const LIGHTBLACK_EX: &'static str = "\x1b[90m";
    pub const LIGHTRED_EX: &'static str = "\x1b[91m";
    pub const LIGHTGREEN_EX: &'static str = "\x1b[92m";
    pub const LIGHTYELLOW_EX: &'static str = "\x1b[93m";
    pub const LIGHTBLUE_EX: &'static str = "\x1b[94m";
    pub const LIGHTMAGENTA_EX: &'static str = "\x1b[95m";
    pub const LIGHTCYAN_EX: &'static str = "\x1b[96m";
    pub const LIGHTWHITE_EX: &'static str = "\x1b[97m";
}

/// `colorama.Back`.
#[derive(Debug, Clone, Copy)]
pub struct Back;

impl Back {
    pub const BLACK: &'static str = "\x1b[40m";
    pub const RED: &'static str = "\x1b[41m";
    pub const GREEN: &'static str = "\x1b[42m";
    pub const YELLOW: &'static str = "\x1b[43m";
    pub const BLUE: &'static str = "\x1b[44m";
    pub const MAGENTA: &'static str = "\x1b[45m";
    pub const CYAN: &'static str = "\x1b[46m";
    pub const WHITE: &'static str = "\x1b[47m";
    pub const RESET: &'static str = "\x1b[49m";
    pub const LIGHTBLACK_EX: &'static str = "\x1b[100m";
    pub const LIGHTRED_EX: &'static str = "\x1b[101m";
    pub const LIGHTGREEN_EX: &'static str = "\x1b[102m";
    pub const LIGHTYELLOW_EX: &'static str = "\x1b[103m";
    pub const LIGHTBLUE_EX: &'static str = "\x1b[104m";
    pub const LIGHTMAGENTA_EX: &'static str = "\x1b[105m";
    pub const LIGHTCYAN_EX: &'static str = "\x1b[106m";
    pub const LIGHTWHITE_EX: &'static str = "\x1b[107m";
}

/// `colorama.Style`.
#[derive(Debug, Clone, Copy)]
pub struct Style;

impl Style {
    pub const BRIGHT: &'static str = "\x1b[1m";
    pub const DIM: &'static str = "\x1b[2m";
    pub const NORMAL: &'static str = "\x1b[22m";
    pub const RESET_ALL: &'static str = "\x1b[0m";
}

/// `colorama.Cursor`.
#[derive(Debug, Clone, Copy)]
pub struct Cursor;

impl Cursor {
    #[must_use]
    pub fn up(n: u32) -> String {
        format!("{CSI}{n}A")
    }

    #[must_use]
    pub fn down(n: u32) -> String {
        format!("{CSI}{n}B")
    }

    #[must_use]
    pub fn forward(n: u32) -> String {
        format!("{CSI}{n}C")
    }

    #[must_use]
    pub fn back(n: u32) -> String {
        format!("{CSI}{n}D")
    }

    #[must_use]
    pub fn pos(x: u32, y: u32) -> String {
        format!("{CSI}{y};{x}H")
    }
}

// ---------------------------------------------------------------------------------------
// win32.py / winterm.py (hook)
// ---------------------------------------------------------------------------------------

/// The Win32 console calls colorama makes through `ctypes`.
pub trait Win32Console: Send + Sync {
    /// `win32.windll is not None`.
    fn windll(&self) -> bool {
        cfg!(windows)
    }

    /// `win32.winapi_test()`: `GetConsoleScreenBufferInfo` succeeds on the process's
    /// STD_OUTPUT or STD_ERROR handle.
    fn winapi_test(&self) -> bool;

    /// `winterm.enable_vt_processing(fd)` (`None` = `fileno()` raised).
    fn enable_vt_processing(&self, fd: Option<i32>) -> bool;

    /// `AnsiToWin32.call_win32(command, params)` on a legacy console (`convert=True`).
    fn call_win32(&self, _command: char, _params: &[i64], _on_stderr: bool) {}

    /// `winterm.set_title(title)`.
    fn set_title(&self, _title: &str) {}
}

/// Default hook: console detection by `IsTerminal`, no console calls.
#[derive(Debug, Clone, Copy, Default)]
pub struct StdConsole;

impl Win32Console for StdConsole {
    fn winapi_test(&self) -> bool {
        std::io::stdout().is_terminal() || std::io::stderr().is_terminal()
    }

    fn enable_vt_processing(&self, fd: Option<i32>) -> bool {
        if !self.windll() || !self.winapi_test() {
            return false;
        }
        match fd {
            Some(1) => std::io::stdout().is_terminal(),
            Some(2) => std::io::stderr().is_terminal(),
            // CATCH-ALL: GetConsoleMode fails on anything but a console handle.
            _ => false,
        }
    }
}

fn console_slot() -> &'static RwLock<Arc<dyn Win32Console>> {
    static SLOT: OnceLock<RwLock<Arc<dyn Win32Console>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(Arc::new(StdConsole)))
}

/// Install the Win32 console implementation (the `cpact` binary may provide a real one).
pub fn set_win32_console(console: Arc<dyn Win32Console>) {
    *console_slot().write().unwrap_or_else(PoisonError::into_inner) = console;
}

fn console() -> Arc<dyn Win32Console> {
    Arc::clone(&console_slot().read().unwrap_or_else(PoisonError::into_inner))
}

// ---------------------------------------------------------------------------------------
// ansitowin32.py
// ---------------------------------------------------------------------------------------

/// `ANSI_CSI_RE = '\001?\033\[((?:\d|;)*)([a-zA-Z])\002?'`: (start, end, params, command)
/// of every match, as `finditer` returns them (code-point indices).
fn find_csi(text: &[char]) -> Vec<(usize, usize, String, char)> {
    let core = |j: usize| -> Option<(usize, String, char)> {
        if text.get(j) != Some(&'\x1b') || text.get(j.saturating_add(1)) != Some(&'[') {
            return None;
        }
        let mut k = j.saturating_add(2);
        let mut params = String::new();
        while let Some(&c) = text.get(k) {
            if c == ';' || cpact_pyshim::py_str::is_decimal(c) {
                params.push(c);
                k = k.saturating_add(1);
            } else {
                break;
            }
        }
        let cmd = text.get(k).copied().filter(char::is_ascii_alphabetic)?;
        k = k.saturating_add(1);
        if text.get(k) == Some(&'\x02') {
            k = k.saturating_add(1);
        }
        Some((k, params, cmd))
    };
    let mut out = Vec::new();
    let mut p = 0;
    while p < text.len() {
        let m = if text.get(p) == Some(&'\x01') { core(p.saturating_add(1)) } else { core(p) };
        match m {
            Some((end, params, cmd)) => {
                out.push((p, end, params, cmd));
                p = end;
            }
            None => p = p.saturating_add(1),
        }
    }
    out
}

/// `ANSI_OSC_RE = '\001?\033\]([^\a]*)(\a)\002?'`: (start, end, paramstring).
fn find_osc(text: &[char]) -> Vec<(usize, usize, String)> {
    let core = |j: usize| -> Option<(usize, String)> {
        if text.get(j) != Some(&'\x1b') || text.get(j.saturating_add(1)) != Some(&']') {
            return None;
        }
        let mut k = j.saturating_add(2);
        let mut params = String::new();
        loop {
            match text.get(k) {
                Some('\x07') => break,
                Some(&c) => {
                    params.push(c);
                    k = k.saturating_add(1);
                }
                None => return None,
            }
        }
        k = k.saturating_add(1);
        if text.get(k) == Some(&'\x02') {
            k = k.saturating_add(1);
        }
        Some((k, params))
    };
    let mut out = Vec::new();
    let mut p = 0;
    while p < text.len() {
        let m = if text.get(p) == Some(&'\x01') { core(p.saturating_add(1)) } else { core(p) };
        match m {
            Some((end, params)) => {
                out.push((p, end, params));
                p = end;
            }
            None => p = p.saturating_add(1),
        }
    }
    out
}

/// `text[start:end]` on code points, clamped like Python.
fn slice(text: &[char], start: usize, end: usize) -> &[char] {
    let end = end.min(text.len());
    text.get(start.min(end)..end).unwrap_or_default()
}

/// `StreamWrapper.isatty()` of a wrapped stream.
fn wrapper_isatty(stream: &Arc<dyn TextStream>) -> bool {
    if std::env::var_os("PYCHARM_HOSTED").is_some() && py_sys::is_dunder_std(stream) {
        return true;
    }
    stream.isatty()
}

/// `colorama.AnsiToWin32`: strips (and on a legacy console converts) ANSI sequences on
/// their way to the wrapped stream.
pub struct AnsiToWin32 {
    wrapped: Arc<dyn TextStream>,
    autoreset: bool,
    strip: bool,
    convert: bool,
    on_stderr: bool,
}

impl std::fmt::Debug for AnsiToWin32 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnsiToWin32")
            .field("wrapped", &self.wrapped.repr())
            .field("autoreset", &self.autoreset)
            .field("strip", &self.strip)
            .field("convert", &self.convert)
            .field("on_stderr", &self.on_stderr)
            .finish()
    }
}

impl AnsiToWin32 {
    /// `AnsiToWin32(wrapped, convert=None, strip=None, autoreset=False)`.
    #[must_use]
    pub fn new(wrapped: Arc<dyn TextStream>, convert: Option<bool>, strip: Option<bool>, autoreset: bool) -> Self {
        let con = console();
        let on_windows = cfg!(windows);
        let conversion_supported = on_windows && con.winapi_test();
        let fd = wrapped.fileno();
        let system_has_native_ansi = !on_windows || con.enable_vt_processing(fd);
        let have_tty = !wrapped.closed() && wrapper_isatty(&wrapped);
        let need_conversion = conversion_supported && !system_has_native_ansi;
        let strip = strip.unwrap_or(need_conversion || !have_tty);
        let convert = convert.unwrap_or(need_conversion && have_tty);
        let on_stderr = py_sys::same_stream(&wrapped, &py_sys::stderr());
        Self { wrapped, autoreset, strip, convert, on_stderr }
    }

    /// `self.strip`.
    #[must_use]
    pub fn strip(&self) -> bool {
        self.strip
    }

    /// `self.convert`.
    #[must_use]
    pub fn convert(&self) -> bool {
        self.convert
    }

    /// `self.autoreset`.
    #[must_use]
    pub fn autoreset(&self) -> bool {
        self.autoreset
    }

    /// `should_wrap()`.
    #[must_use]
    pub fn should_wrap(&self) -> bool {
        self.convert || self.strip || self.autoreset
    }

    /// `self.stream`: the proxy that routes `write()` through this converter.
    #[must_use]
    pub fn into_stream(self) -> Arc<StreamWrapper> {
        Arc::new(StreamWrapper { converter: self })
    }

    /// `write(text)`.
    ///
    /// # Errors
    /// What the wrapped stream raises (e.g. `UnicodeEncodeError` for one plain piece).
    pub fn write(&self, text: &str) -> Result<(), StreamError> {
        if self.strip || self.convert {
            self.write_and_convert(text)?;
        } else {
            self.wrapped.write(text)?;
            self.wrapped.flush()?;
        }
        if self.autoreset {
            self.reset_all()?;
        }
        Ok(())
    }

    /// `reset_all()`.
    ///
    /// # Errors
    /// What the wrapped stream raises.
    pub fn reset_all(&self) -> Result<(), StreamError> {
        if self.convert {
            self.call_win32('m', &[0])?;
        } else if !self.strip && !self.wrapped.closed() {
            self.wrapped.write(Style::RESET_ALL)?;
        }
        Ok(())
    }

    /// `write_and_convert(text)`.
    fn write_and_convert(&self, text: &str) -> Result<(), StreamError> {
        let text = self.convert_osc(text)?;
        let mut cursor = 0;
        for (start, end, params, command) in find_csi(&text) {
            self.write_plain_text(&text, cursor, start)?;
            self.convert_ansi(&params, command)?;
            cursor = end;
        }
        self.write_plain_text(&text, cursor, text.len())
    }

    /// `write_plain_text(text, start, end)`: one write and one flush per piece.
    fn write_plain_text(&self, text: &[char], start: usize, end: usize) -> Result<(), StreamError> {
        if start < end {
            let piece: String = slice(text, start, end).iter().collect();
            self.wrapped.write(&piece)?;
            self.wrapped.flush()?;
        }
        Ok(())
    }

    fn convert_ansi(&self, paramstring: &str, command: char) -> Result<(), StreamError> {
        if self.convert {
            let params = extract_params(command, paramstring);
            self.call_win32(command, &params)?;
        }
        Ok(())
    }

    /// `call_win32(command, params)`. Off Windows `winterm` is `None` (and `win32_calls`
    /// empty): `m` and unknown commands do nothing, the others raise `AttributeError`
    /// looking up their `winterm` method.
    fn call_win32(&self, command: char, params: &[i64]) -> Result<(), StreamError> {
        let con = console();
        if !con.windll() {
            // Python reference: colorama/ansitowin32.py `call_win32` (0.4.6).
            let method = match command {
                'J' => Some("erase_screen"),
                'K' => Some("erase_line"),
                'H' | 'f' => Some("set_cursor_position"),
                'A' | 'B' | 'C' | 'D' => Some("cursor_adjust"),
                // CATCH-ALL: 'm' (empty `win32_calls`) and commands without a branch.
                _ => None,
            };
            if let Some(method) = method {
                return Err(StreamError::Other(PyException::builtin(
                    "AttributeError",
                    format!("'NoneType' object has no attribute '{method}'"),
                )));
            }
        }
        con.call_win32(command, params, self.on_stderr);
        Ok(())
    }

    /// `convert_osc(text)`: removes OSC sequences. Spans come from the original text and
    /// are applied to the already shortened one, exactly as colorama 0.4.6 does.
    fn convert_osc(&self, text: &str) -> Result<Vec<char>, StreamError> {
        let original: Vec<char> = text.chars().collect();
        let mut text = original.clone();
        for (start, end, paramstring) in find_osc(&original) {
            let mut next: Vec<char> = slice(&text, 0, start).to_vec();
            next.extend_from_slice(slice(&text, end, text.len()));
            text = next;
            // command == BEL always (the pattern's second group).
            if paramstring.matches(';').count() == 1 {
                let (first, second) = paramstring.split_once(';').unwrap_or((paramstring.as_str(), ""));
                if "02".contains(first) {
                    if console().windll() {
                        console().set_title(second);
                    } else {
                        // `winterm` is None off Windows.
                        return Err(StreamError::Other(PyException::builtin(
                            "AttributeError",
                            "'NoneType' object has no attribute 'set_title'",
                        )));
                    }
                }
            }
        }
        Ok(text)
    }

    /// `flush()`.
    ///
    /// # Errors
    /// The wrapped stream's flush error.
    pub fn flush(&self) -> Result<(), StreamError> {
        self.wrapped.flush()
    }
}

/// `extract_params(command, paramstring)` (only used with `convert=True`). Parameters
/// are ASCII digits in practice; other Unicode digits count as 0 (UNVERIFIED).
fn extract_params(command: char, paramstring: &str) -> Vec<i64> {
    let int = |p: &str| p.parse::<i64>().unwrap_or(0);
    if "Hf".contains(command) {
        let mut params: Vec<i64> = paramstring.split(';').map(|p| if p.is_empty() { 1 } else { int(p) }).collect();
        while params.len() < 2 {
            params.push(1);
        }
        params
    } else {
        let mut params: Vec<i64> = paramstring.split(';').filter(|p| !p.is_empty()).map(int).collect();
        if params.is_empty() {
            if "JKm".contains(command) {
                params.push(0);
            } else if "ABCD".contains(command) {
                params.push(1);
            }
        }
        params
    }
}

/// `colorama.ansitowin32.StreamWrapper`: proxies the wrapped stream, `write()` goes
/// through the converter.
pub struct StreamWrapper {
    converter: AnsiToWin32,
}

impl std::fmt::Debug for StreamWrapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.repr())
    }
}

impl StreamWrapper {
    /// The converter (`self._StreamWrapper__convertor`).
    #[must_use]
    pub fn converter(&self) -> &AnsiToWin32 {
        &self.converter
    }
}

impl TextStream for StreamWrapper {
    fn write(&self, text: &str) -> Result<(), StreamError> {
        self.converter.write(text)
    }

    fn flush(&self) -> Result<(), StreamError> {
        self.converter.wrapped.flush()
    }

    fn isatty(&self) -> bool {
        wrapper_isatty(&self.converter.wrapped)
    }

    fn closed(&self) -> bool {
        self.converter.wrapped.closed()
    }

    fn fileno(&self) -> Option<i32> {
        self.converter.wrapped.fileno()
    }

    fn close(&self) -> Result<(), StreamError> {
        self.converter.wrapped.close()
    }

    fn repr(&self) -> String {
        format!("<colorama.ansitowin32.StreamWrapper object at {}>", py_sys::object_address(self))
    }

    fn name(&self) -> String {
        self.converter.wrapped.name()
    }
}

// ---------------------------------------------------------------------------------------
// initialise.py
// ---------------------------------------------------------------------------------------

#[derive(Default)]
struct InitState {
    orig_stdout: Option<Arc<dyn TextStream>>,
    orig_stderr: Option<Arc<dyn TextStream>>,
    wrapped_stdout: Option<Arc<dyn TextStream>>,
    wrapped_stderr: Option<Arc<dyn TextStream>>,
    atexit_done: bool,
    fixed_windows_console: bool,
}

fn state() -> &'static Mutex<InitState> {
    static STATE: OnceLock<Mutex<InitState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(InitState::default()))
}

/// `colorama.initialise.reset_all()` (registered with `atexit` by the first `init()`).
///
/// # Errors
/// What writing `Style.RESET_ALL` to the original stdout raises.
pub fn reset_all() -> Result<(), StreamError> {
    let orig = lock(state()).orig_stdout.clone();
    match orig {
        Some(s) => AnsiToWin32::new(s, None, None, false).reset_all(),
        // `AnsiToWin32(None)` cannot happen: reset_all is registered by init().
        None => Ok(()),
    }
}

/// `wrap_stream(stream, convert, strip, autoreset, wrap)`.
fn wrap_stream(
    stream: Arc<dyn TextStream>,
    convert: Option<bool>,
    strip: Option<bool>,
    autoreset: bool,
    wrap: bool,
) -> Arc<dyn TextStream> {
    if wrap {
        let wrapper = AnsiToWin32::new(Arc::clone(&stream), convert, strip, autoreset);
        if wrapper.should_wrap() {
            return wrapper.into_stream();
        }
    }
    stream
}

/// `colorama.init(autoreset=False, convert=None, strip=None, wrap=True)`.
///
/// # Errors
/// `ValueError: wrap=False conflicts with any other arg=True`.
pub fn init(autoreset: bool, convert: Option<bool>, strip: Option<bool>, wrap: bool) -> Result<(), PyException> {
    if !wrap && (autoreset || convert == Some(true) || strip == Some(true)) {
        return Err(PyException::builtin("ValueError", "wrap=False conflicts with any other arg=True"));
    }
    let orig_stdout = py_sys::stdout();
    let orig_stderr = py_sys::stderr();
    {
        let mut st = lock(state());
        st.orig_stdout = Some(Arc::clone(&orig_stdout));
        st.orig_stderr = Some(Arc::clone(&orig_stderr));
    }
    let wrapped_stdout = wrap_stream(orig_stdout, convert, strip, autoreset, wrap);
    py_sys::set_stdout(Arc::clone(&wrapped_stdout));
    let wrapped_stderr = wrap_stream(orig_stderr, convert, strip, autoreset, wrap);
    py_sys::set_stderr(Arc::clone(&wrapped_stderr));
    let register = {
        let mut st = lock(state());
        st.wrapped_stdout = Some(wrapped_stdout);
        st.wrapped_stderr = Some(wrapped_stderr);
        let first = !st.atexit_done;
        st.atexit_done = true;
        first
    };
    if register {
        let f: fn() -> Result<(), StreamError> = reset_all;
        let repr = format!("<function reset_all at {}>", py_sys::format_address((f as *const ()).addr()));
        py_sys::atexit_register(repr, Box::new(|| reset_all().map_err(PyException::from)));
    }
    Ok(())
}

/// `colorama.deinit()`.
pub fn deinit() {
    let st = lock(state());
    if let Some(s) = &st.orig_stdout {
        py_sys::set_stdout(Arc::clone(s));
    }
    if let Some(s) = &st.orig_stderr {
        py_sys::set_stderr(Arc::clone(s));
    }
}

/// `colorama.reinit()`.
pub fn reinit() {
    let st = lock(state());
    if let Some(s) = &st.wrapped_stdout {
        py_sys::set_stdout(Arc::clone(s));
    }
    if let Some(s) = &st.wrapped_stderr {
        py_sys::set_stderr(Arc::clone(s));
    }
}

/// `colorama.just_fix_windows_console()`.
pub fn just_fix_windows_console() {
    if !cfg!(windows) {
        return;
    }
    {
        let st = lock(state());
        if st.fixed_windows_console || st.wrapped_stdout.is_some() || st.wrapped_stderr.is_some() {
            return;
        }
    }
    let new_stdout = AnsiToWin32::new(py_sys::stdout(), None, None, false);
    if new_stdout.convert {
        py_sys::set_stdout(new_stdout.into_stream());
    }
    let new_stderr = AnsiToWin32::new(py_sys::stderr(), None, None, false);
    if new_stderr.convert {
        py_sys::set_stderr(new_stderr.into_stream());
    }
    lock(state()).fixed_windows_console = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csi_and_osc_scanners_follow_the_regexes() {
        let t: Vec<char> = "a\x1b[31mb\x01\x1b[1;2m\x02c\x1b[x\x1b[5".chars().collect();
        let m = find_csi(&t);
        assert_eq!(m.len(), 3);
        assert_eq!((m[0].0, m[0].1, m[0].2.as_str(), m[0].3), (1, 6, "31", 'm'));
        assert_eq!((m[1].0, m[1].1, m[1].2.as_str(), m[1].3), (7, 15, "1;2", 'm'));
        assert_eq!((m[2].0, m[2].1, m[2].2.as_str(), m[2].3), (16, 19, "", 'x'));
        let t: Vec<char> = "x\x1b]2;t\x07y\x1b]0;open".chars().collect();
        assert_eq!(find_osc(&t), vec![(1, 7, "2;t".to_owned())]);
        assert_eq!(extract_params('H', "5"), vec![5, 1]);
        assert_eq!(extract_params('m', ""), vec![0]);
        assert_eq!(code_to_chars(31), Fore::RED);
    }

    /// A minimal stream: only its `repr` shows in `Debug`.
    struct Named;

    impl TextStream for Named {
        fn write(&self, _text: &str) -> Result<(), StreamError> {
            Ok(())
        }
        fn flush(&self) -> Result<(), StreamError> {
            Ok(())
        }
        fn isatty(&self) -> bool {
            false
        }
        fn closed(&self) -> bool {
            false
        }
        fn fileno(&self) -> Option<i32> {
            None
        }
        fn close(&self) -> Result<(), StreamError> {
            Ok(())
        }
        fn repr(&self) -> String {
            "<named>".to_owned()
        }
        fn name(&self) -> String {
            "named".to_owned()
        }
    }

    /// `Debug` is Rust-only (Python's `repr(AnsiToWin32(...))` is the default object
    /// repr): it lists the wrapped stream's repr and the decided flags.
    #[test]
    fn debug_lists_the_decided_flags() {
        let w = AnsiToWin32::new(Arc::new(Named), Some(false), Some(true), true);
        assert_eq!(
            format!("{w:?}"),
            "AnsiToWin32 { wrapped: \"<named>\", autoreset: true, strip: true, convert: false, on_stderr: false }"
        );
        let w = AnsiToWin32::new(Arc::new(Named), Some(true), None, false);
        assert_eq!(
            format!("{w:?}"),
            "AnsiToWin32 { wrapped: \"<named>\", autoreset: false, strip: true, convert: true, on_stderr: false }"
        );
    }
}
