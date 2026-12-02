// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python exceptions as values: the one exception type every CPACT crate uses.
//!
//! [`PyException`] carries what `traceback` and `CustomExceptionHandler` print (class with
//! module, `str(e)`, the `__cause__`/`__context__` chain, frames) and, for the `OSError`
//! family, the `errno`/`winerror`/`strerror`/`filename` attributes ([`OsErrorArgs`]).
//! `Display` is `str(e)`; [`PyException::python_type`] is the class as a traceback's last
//! line prints it. Library crates keep `thiserror` enums for their own `raise` sites and
//! convert with [`ToPyException`].
//!
//! Python's frames cannot be reproduced (decision D11): [`PyException::frames`] stays
//! empty unless a caller has real frames to show.
//!
//! The `OSError` text of a failed OS call depends on which CPython code path raised it
//! ([`OsApi`]): Win32 calls (`os.stat`, `os.getcwd`, `nt._getfinalpathname`, sockets)
//! report `[WinError N] <FormatMessage>` with `errno = winerror_to_errno(N)`; C runtime
//! calls (`open()`, `write()`) report `[Errno N] <strerror>` with the UCRT's
//! `_dosmaperr` errno. On POSIX both are `[Errno N] <strerror>`.
//!
//! Python reference: CPython v3.11.9 `Objects/exceptions.c` (`OSError_new`,
//! `OSError_str`, `_PyExc_InitState` errno map), `PC/errmap.h` (`winerror_to_errno`),
//! `Lib/traceback.py` (`TracebackException.format`, `format_exception_only`).

use std::fmt;

use crate::py_fmt::str_repr;

/// One traceback frame (`traceback.FrameSummary`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyFrame {
    pub filename: String,
    pub lineno: u32,
    pub name: String,
    /// The stripped source line (`linecache.getline(...).strip()`); empty when unknown.
    pub line: String,
}

/// The frames of a traceback: a slice behind one (nullable) pointer, so [`PyException`]
/// stays within clippy's `result_large_err` limit. Derefs to `[PyFrame]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[expect(clippy::box_collection, reason = "one pointer; `Option<Box<[PyFrame]>>` is two words")]
pub struct Frames(Option<Box<Vec<PyFrame>>>);

impl std::ops::Deref for Frames {
    type Target = [PyFrame];

    fn deref(&self) -> &[PyFrame] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }
}

impl<'a> IntoIterator for &'a Frames {
    type Item = &'a PyFrame;
    type IntoIter = std::slice::Iter<'a, PyFrame>;

    fn into_iter(self) -> Self::IntoIter {
        std::ops::Deref::deref(self).iter()
    }
}

impl From<Vec<PyFrame>> for Frames {
    fn from(v: Vec<PyFrame>) -> Self {
        Self(if v.is_empty() { None } else { Some(Box::new(v)) })
    }
}

/// The attributes of an `OSError` instance (`OSError(errno, strerror, filename, winerror)`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OsErrorArgs {
    /// `exc.errno` (`None` for single-argument errors such as `OSError("Socket is closed")`).
    pub errno: Option<i64>,
    /// `exc.winerror` (Windows only).
    pub winerror: Option<i64>,
    /// `exc.strerror`; for single-argument errors, the message itself.
    pub strerror: Option<String>,
    /// `exc.filename`.
    pub filename: Option<String>,
    /// `errno` is `None` but Python still prints `[Errno None] ...` (`OSError(None, msg)`,
    /// as paramiko's `NoValidConnectionsError` calls it).
    pub errno_none_with_message: bool,
}

impl OsErrorArgs {
    /// `OSError.__str__` (`Objects/exceptions.c:OSError_str`).
    #[must_use]
    pub fn to_str(&self) -> String {
        os_error_str(
            self.errno,
            self.winerror,
            self.strerror.as_deref(),
            self.filename.as_deref(),
            self.errno_none_with_message,
        )
    }

    /// `OSError.__str__` of an instance that also has `filename2`: `CPython` appends
    /// ` -> repr(filename2)` when both file names are set and the error has an
    /// `errno`/`winerror` prefix (`OSError_str`'s `"%S: %R -> %R"` forms).
    #[must_use]
    pub fn to_str_with_filename2(&self, filename2: Option<&str>) -> String {
        let text = self.to_str();
        let has_prefix = self.winerror.is_some() || self.errno.is_some() || self.errno_none_with_message;
        match (filename2, self.filename.as_deref()) {
            (Some(dst), Some(_)) if has_prefix => format!("{text} -> {}", str_repr(dst)),
            // CATCH-ALL: without `filename` (or a prefix) `filename2` is not shown.
            _ => text,
        }
    }
}

/// `OSError.__str__` for the given attributes: `[WinError w] s`, `[Errno e] s`,
/// `[Errno None] s` (with `: 'filename'` when set), or the single argument.
#[must_use]
pub fn os_error_str(
    errno: Option<i64>,
    winerror: Option<i64>,
    strerror: Option<&str>,
    filename: Option<&str>,
    errno_none_with_message: bool,
) -> String {
    let strerror = strerror.unwrap_or("");
    let prefix = match (winerror, errno) {
        (Some(w), _) => Some(format!("[WinError {w}] {strerror}")),
        (None, Some(e)) => Some(format!("[Errno {e}] {strerror}")),
        (None, None) if errno_none_with_message => Some(format!("[Errno None] {strerror}")),
        (None, None) => None,
    };
    match (prefix, filename) {
        (Some(p), Some(name)) => format!("{p}: {}", str_repr(name)),
        (Some(p), None) => p,
        (None, _) => strerror.to_owned(),
    }
}

/// A Python exception instance. `Display` is `str(e)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyException {
    /// `type(e).__module__` (`"builtins"` for built-in classes).
    pub module: String,
    /// `type(e).__qualname__`.
    pub qualname: String,
    /// `str(e)`.
    pub message: String,
    /// `e.__cause__` (`raise ... from cause`).
    pub cause: Option<Box<PyException>>,
    /// `e.__context__` (exception being handled when this one was raised).
    pub context: Option<Box<PyException>>,
    /// `e.__suppress_context__` (`raise ... from ...`).
    pub suppress_context: bool,
    /// `traceback.extract_tb(e.__traceback__)`; empty in Rust (D11). A thin (one pointer)
    /// list keeps the type within clippy's `result_large_err` limit.
    pub frames: Frames,
    /// The `OSError` attributes, for the `OSError` family raised by an OS call (boxed for
    /// the same reason as `frames`).
    pub os_error: Option<Box<OsErrorArgs>>,
    /// The `SyntaxError` attributes, for the `SyntaxError` family (`IndentationError`,
    /// `TabError`): `traceback` prints them instead of `str(e)` (boxed for the same
    /// reason as `frames`).
    pub syntax_error: Option<Box<SyntaxErrorArgs>>,
}

/// The attributes of a `SyntaxError` instance (`SyntaxError(msg, (filename, lineno,
/// offset, text, end_lineno, end_offset))`).
///
/// `str(e)` is `msg (filename, line N)` ([`Self::to_str`]), while a traceback ends with
/// `  File "filename", line N`, the source line, a caret line and `SyntaxError: msg`
/// ([`Self::format_lines`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyntaxErrorArgs {
    /// `e.msg`.
    pub msg: String,
    /// `e.filename`.
    pub filename: Option<String>,
    /// `e.lineno`.
    pub lineno: Option<i64>,
    /// `e.offset` (1-based).
    pub offset: Option<i64>,
    /// `e.text`.
    pub text: Option<String>,
    /// `e.end_lineno`.
    pub end_lineno: Option<i64>,
    /// `e.end_offset`.
    pub end_offset: Option<i64>,
}

impl SyntaxErrorArgs {
    /// `SyntaxError.__str__` (`Objects/exceptions.c:SyntaxError_str`, `my_basename`).
    #[must_use]
    pub fn to_str(&self) -> String {
        let sep = if cfg!(windows) { '\\' } else { '/' };
        let filename = self.filename.as_deref().map(|f| f.rsplit(sep).next().unwrap_or(f));
        match (filename, self.lineno) {
            (Some(f), Some(n)) => format!("{} ({f}, line {n})", self.msg),
            (Some(f), None) => format!("{} ({f})", self.msg),
            (None, Some(n)) => format!("{} (line {n})", self.msg),
            (None, None) => self.msg.clone(),
        }
    }

    /// `TracebackException._format_syntax_error(stype)` (`Lib/traceback.py`).
    #[must_use]
    pub fn format_lines(&self, stype: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut filename_suffix = String::new();
        if let Some(lineno) = self.lineno {
            out.push(format!("  File \"{}\", line {lineno}\n", self.filename.as_deref().unwrap_or("<string>")));
        } else if let Some(f) = &self.filename {
            filename_suffix = format!(" ({f})");
        }
        if let Some(text) = &self.text {
            let rtext = text.trim_end_matches('\n');
            let ltext = rtext.trim_start_matches([' ', '\n', '\x0c']);
            let spaces = i64::try_from(rtext.chars().count().saturating_sub(ltext.chars().count())).unwrap_or(0);
            out.push(format!("    {ltext}\n"));
            if let Some(offset) = self.offset {
                let mut end_offset = match self.end_offset {
                    None | Some(0) => offset,
                    Some(e) => e,
                };
                if offset == end_offset || end_offset == -1 {
                    end_offset = offset.saturating_add(1);
                }
                let colno = offset.saturating_sub(1).saturating_sub(spaces);
                let end_colno = end_offset.saturating_sub(1).saturating_sub(spaces);
                if colno >= 0 {
                    let take = usize::try_from(colno).unwrap_or(usize::MAX);
                    let caretspace: String =
                        ltext.chars().take(take).map(|c| if crate::py_str::is_space(c) { c } else { ' ' }).collect();
                    let carets = usize::try_from(end_colno.saturating_sub(colno)).unwrap_or(0);
                    out.push(format!("    {caretspace}{}\n", "^".repeat(carets)));
                }
            }
        }
        let msg = if self.msg.is_empty() { "<no detail available>" } else { self.msg.as_str() };
        out.push(format!("{stype}: {msg}{filename_suffix}\n"));
        out
    }
}

impl PyException {
    /// An exception of class `module.qualname` with `str(e) == message`.
    #[must_use]
    pub fn new(module: &str, qualname: &str, message: impl Into<String>) -> Self {
        Self {
            module: module.to_owned(),
            qualname: qualname.to_owned(),
            message: message.into(),
            cause: None,
            context: None,
            suppress_context: false,
            frames: Frames::default(),
            os_error: None,
            syntax_error: None,
        }
    }

    /// A `SyntaxError` (or subclass `class`, a builtin name: `IndentationError`,
    /// `TabError`) with these attributes; `str(e)` is `SyntaxError.__str__` of them.
    #[must_use]
    pub fn syntax_error(class: &str, args: SyntaxErrorArgs) -> Self {
        Self { syntax_error: Some(Box::new(args.clone())), ..Self::builtin(class, args.to_str()) }
    }

    /// A built-in exception (`ValueError`, `TypeError`, ...).
    #[must_use]
    pub fn builtin(name: &str, message: impl Into<String>) -> Self {
        Self::new("builtins", name, message)
    }

    /// An `OSError` (or subclass `class`, a builtin name) with these attributes;
    /// `str(e)` is `OSError.__str__` of them.
    #[must_use]
    pub fn os_error(class: &str, args: OsErrorArgs) -> Self {
        Self { os_error: Some(Box::new(args.clone())), ..Self::builtin(class, args.to_str()) }
    }

    /// `type(e).__name__`.
    #[must_use]
    pub fn type_name(&self) -> &str {
        self.qualname.rsplit('.').next().unwrap_or(&self.qualname)
    }

    /// The class as `traceback` prints it: `module.qualname`, without the module for
    /// `builtins` and `__main__`.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        if self.module == "builtins" || self.module == "__main__" {
            self.qualname.clone()
        } else {
            format!("{}.{}", self.module, self.qualname)
        }
    }

    /// The type name a traceback prints on its last line (same as [`Self::qualified_name`];
    /// the name every CPACT error type uses for this).
    #[must_use]
    pub fn python_type(&self) -> String {
        self.qualified_name()
    }

    /// `raise self from cause` (also sets `__context__`, as when raised inside `except`).
    #[must_use]
    pub fn with_cause(mut self, cause: PyException) -> Self {
        self.context = Some(Box::new(cause.clone()));
        self.cause = Some(Box::new(cause));
        self.suppress_context = true;
        self
    }

    /// `raise self` inside `except context:` (implicit chaining).
    #[must_use]
    pub fn with_context(mut self, context: PyException) -> Self {
        self.context = Some(Box::new(context));
        self
    }

    /// `raise self from None`.
    #[must_use]
    pub fn from_none(mut self) -> Self {
        self.cause = None;
        self.suppress_context = true;
        self
    }

    /// Whether the exception's class is `qualname` (no subclass check).
    #[must_use]
    pub fn is(&self, qualname: &str) -> bool {
        self.qualname == qualname
    }

    /// `isinstance(e, OSError)` for the built-in `OSError` family.
    #[must_use]
    pub fn is_os_error(&self) -> bool {
        self.module == "builtins" && is_os_error_class(&self.qualname)
    }

    /// The `OSError` CPython raises for a failed OS call. `api` selects the message
    /// form; `filename` is `e.filename` (printed with `repr()`).
    #[must_use]
    pub fn from_io(err: &std::io::Error, filename: Option<&str>, api: OsApi) -> Self {
        let filename = filename.map(str::to_owned);
        let Some(code) = err.raw_os_error() else {
            // Single-argument OSError: `str(e)` is the message (UNVERIFIED text: Rust's).
            let args = OsErrorArgs { strerror: Some(err.to_string()), filename, ..OsErrorArgs::default() };
            return Self::os_error(kind_class(err.kind()), args);
        };
        let code = i64::from(code);
        let args = if cfg!(windows) {
            match api {
                OsApi::Win32 => OsErrorArgs {
                    errno: Some(winerror_to_errno(code)),
                    winerror: Some(code),
                    strerror: Some(os_message(err)),
                    filename,
                    errno_none_with_message: false,
                },
                OsApi::Crt => {
                    let errno = dosmaperr(code);
                    OsErrorArgs {
                        errno: Some(errno),
                        winerror: None,
                        strerror: Some(crt_strerror(errno).to_owned()),
                        filename,
                        errno_none_with_message: false,
                    }
                }
            }
        } else {
            OsErrorArgs {
                errno: Some(code),
                winerror: None,
                strerror: Some(os_message(err)),
                filename,
                errno_none_with_message: false,
            }
        };
        let class = args.errno.map_or("OSError", errno_class);
        Self::os_error(class, args)
    }

    /// The `OSError` CPython raises for a failed two-path OS call (`os.replace`,
    /// `os.rename`, `os.link`): as [`Self::from_io`] for `filename`, with `str(e)` ending
    /// in `: 'filename' -> 'filename2'`. `filename2` is carried in the message only
    /// ([`OsErrorArgs`] has no field for it).
    #[must_use]
    pub fn from_io2(err: &std::io::Error, filename: &str, filename2: &str, api: OsApi) -> Self {
        let mut exc = Self::from_io(err, Some(filename), api);
        if let Some(args) = exc.os_error.as_deref() {
            exc.message = args.to_str_with_filename2(Some(filename2));
        }
        exc
    }

    /// The last line of a traceback without its newline: `Type: message`, or `Type`
    /// when `str(e)` is empty (for the `SyntaxError` family: `Type: msg`).
    #[must_use]
    pub fn final_line(&self) -> String {
        let stype = self.qualified_name();
        if let Some(args) = &self.syntax_error {
            let lines = args.format_lines(&stype);
            return lines.last().map(|l| l.trim_end_matches('\n').to_owned()).unwrap_or(stype);
        }
        if self.message.is_empty() { stype } else { format!("{stype}: {}", self.message) }
    }

    /// `traceback.format_exception_only(type(e), e)`, joined (for the `SyntaxError`
    /// family: the `File`, source and caret lines, then `Type: msg`).
    #[must_use]
    pub fn format_exception_only(&self) -> String {
        if let Some(args) = &self.syntax_error {
            return args.format_lines(&self.qualified_name()).concat();
        }
        format!("{}\n", self.final_line())
    }

    /// The chunks `traceback.format_exception(e)` yields (each one `write()` of
    /// `traceback.print_exception`), oldest exception first: chaining message,
    /// `Traceback (most recent call last):`, one chunk per frame, the final line.
    #[must_use]
    pub fn traceback_chunks(&self) -> Vec<String> {
        // TracebackException.format(chain=True): follow __cause__, else __context__
        // unless suppressed.
        let mut chain: Vec<(Option<&'static str>, &PyException)> = Vec::new();
        let mut current = Some(self);
        while let Some(e) = current {
            let (msg, next) = if let Some(cause) = e.cause.as_deref() {
                (Some(CAUSE_MESSAGE), Some(cause))
            } else if let Some(ctx) = e.context.as_deref().filter(|_| !e.suppress_context) {
                (Some(CONTEXT_MESSAGE), Some(ctx))
            } else {
                (None, None)
            };
            chain.push((msg, e));
            current = next;
        }
        let mut out = Vec::new();
        for (msg, e) in chain.iter().rev() {
            if let Some(m) = msg {
                out.push((*m).to_owned());
            }
            // Every exception CPACT prints was raised, so it has a traceback (D11: frames
            // are not reproduced).
            out.push("Traceback (most recent call last):\n".to_owned());
            for f in &e.frames {
                let mut frame = format!("  File \"{}\", line {}, in {}\n", f.filename, f.lineno, f.name);
                if !f.line.is_empty() {
                    frame.push_str(&format!("    {}\n", f.line));
                }
                out.push(frame);
            }
            out.push(e.format_exception_only());
        }
        out
    }

    /// `"".join(traceback.format_exception(type(e), e, e.__traceback__))`.
    #[must_use]
    pub fn format_traceback(&self) -> String {
        self.traceback_chunks().concat()
    }
}

const CAUSE_MESSAGE: &str = "\nThe above exception was the direct cause of the following exception:\n\n";
const CONTEXT_MESSAGE: &str = "\nDuring handling of the above exception, another exception occurred:\n\n";

impl fmt::Display for PyException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PyException {}

/// Conversion of a module's error into the Python exception it stands for.
pub trait ToPyException {
    fn to_py_exception(&self) -> PyException;
}

impl ToPyException for PyException {
    fn to_py_exception(&self) -> PyException {
        self.clone()
    }
}

/// Which CPython code path raised the `OSError` (they format differently on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsApi {
    /// `os.stat`, `os.getcwd`, `nt._getfinalpathname`, sockets, ...:
    /// `[WinError N] <FormatMessage>`, `errno = winerror_to_errno(N)`.
    Win32,
    /// `open()` / `write()` (C runtime): `[Errno N] <strerror>`, `errno = _dosmaperr(N)`.
    Crt,
}

/// The `OSError` subclass [`PyException::from_io`] gives `err` raised through `api`.
#[must_use]
pub fn io_error_class(err: &std::io::Error, api: OsApi) -> &'static str {
    match err.raw_os_error().map(i64::from) {
        None => kind_class(err.kind()),
        Some(code) if cfg!(windows) => match api {
            OsApi::Win32 => errno_class(winerror_to_errno(code)),
            OsApi::Crt => errno_class(dosmaperr(code)),
        },
        Some(code) => errno_class(code),
    }
}

/// Class of an error Rust reports without an OS code.
fn kind_class(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        std::io::ErrorKind::TimedOut => "TimeoutError",
        std::io::ErrorKind::BrokenPipe => "BrokenPipeError",
        // CATCH-ALL: errors without an OS code have no finer Python class.
        _ => "OSError",
    }
}

/// The `OSError` built-in classes (`isinstance(e, OSError)` by class name).
#[must_use]
pub fn is_os_error_class(name: &str) -> bool {
    matches!(
        name,
        "OSError"
            | "BlockingIOError"
            | "ChildProcessError"
            | "ConnectionError"
            | "BrokenPipeError"
            | "ConnectionAbortedError"
            | "ConnectionRefusedError"
            | "ConnectionResetError"
            | "FileExistsError"
            | "FileNotFoundError"
            | "InterruptedError"
            | "IsADirectoryError"
            | "NotADirectoryError"
            | "PermissionError"
            | "ProcessLookupError"
            | "TimeoutError"
    )
}

/// The OS message of `err` without Rust's ` (os error N)` suffix; on Windows also
/// without the trailing whitespace and periods CPython strips from `FormatMessageW` text.
#[must_use]
pub fn os_message(err: &std::io::Error) -> String {
    let full = err.to_string();
    let base = match err.raw_os_error() {
        Some(code) => full.strip_suffix(&format!(" (os error {code})")).unwrap_or(&full),
        None => &full,
    };
    if cfg!(windows) {
        base.trim_end_matches(|c: char| c <= ' ' || c == '.').to_owned()
    } else {
        base.to_owned()
    }
}

/// The `errno` a C runtime call (`open()`, `write()`) reports for `err`: the UCRT's
/// `_dosmaperr` of the Windows error code; the code itself on POSIX; `EINVAL` (22) when
/// Rust has no OS code.
#[must_use]
pub fn crt_errno(err: &std::io::Error) -> i64 {
    match err.raw_os_error() {
        Some(code) if cfg!(windows) => dosmaperr(i64::from(code)),
        Some(code) => i64::from(code),
        None => 22,
    }
}

/// `strerror(errno)` of the C runtime CPython links against: MSVC's table on Windows,
/// libc's text (as Rust reports it for `err`) elsewhere.
#[must_use]
pub fn strerror(errno: i64, err: &std::io::Error) -> String {
    if cfg!(windows) { crt_strerror(errno).to_owned() } else { os_message(err) }
}

/// CPython's errno → `OSError` subclass table (`Objects/exceptions.c`), with the errno
/// values of the platform (MSVC CRT / WSA on Windows, Linux elsewhere).
#[must_use]
pub fn errno_class(errno: i64) -> &'static str {
    if cfg!(windows) {
        match errno {
            2 => "FileNotFoundError",
            1 | 13 => "PermissionError",
            3 => "ProcessLookupError",
            4 => "InterruptedError",
            10 => "ChildProcessError",
            11 | 10035 | 10036 | 10037 => "BlockingIOError",
            17 => "FileExistsError",
            20 => "NotADirectoryError",
            21 => "IsADirectoryError",
            32 | 10058 => "BrokenPipeError",
            10053 => "ConnectionAbortedError",
            10054 => "ConnectionResetError",
            10060 => "TimeoutError",
            10061 => "ConnectionRefusedError",
            // CATCH-ALL: every other errno stays a plain OSError, as in CPython.
            _ => "OSError",
        }
    } else {
        match errno {
            2 => "FileNotFoundError",
            1 | 13 => "PermissionError",
            3 => "ProcessLookupError",
            4 => "InterruptedError",
            10 => "ChildProcessError",
            11 | 114 | 115 => "BlockingIOError",
            17 => "FileExistsError",
            20 => "NotADirectoryError",
            21 => "IsADirectoryError",
            32 | 108 => "BrokenPipeError",
            103 => "ConnectionAbortedError",
            104 => "ConnectionResetError",
            110 => "TimeoutError",
            111 => "ConnectionRefusedError",
            // CATCH-ALL: every other errno stays a plain OSError, as in CPython.
            _ => "OSError",
        }
    }
}

/// CPython `PC/errmap.h` `winerror_to_errno` (the old CRT `_dosmaperr` table plus
/// CPython's additions), used for `OSError(..., winerror)`.
#[must_use]
pub fn winerror_to_errno(winerror: i64) -> i64 {
    // Unwrap FACILITY_WIN32 HRESULT errors.
    let winerror = if winerror & 0xFFFF_0000 == 0x8007_0000 { winerror & 0xFFFF } else { winerror };
    match winerror {
        2 | 3 | 15 | 18 | 53 | 67 | 161 | 206 => 2, // ENOENT
        10 => 7,                                    // E2BIG
        11 | 188..=202 => 8,                        // ENOEXEC
        6 | 114 | 130 => 9,                         // EBADF
        128 | 129 => 10,                            // ECHILD
        89 | 164 | 215 => 11,                       // EAGAIN
        7..=9 | 1816 => 12,                         // ENOMEM
        5 | 16 | 19..=36 | 65 | 82 | 83 | 108 | 132 | 158 | 167 => 13, // EACCES
        80 | 183 => 17,                             // EEXIST
        17 => 18,                                   // EXDEV
        267 => 20,                                  // ENOTDIR
        4 => 24,                                    // EMFILE
        112 => 28,                                  // ENOSPC
        109 | 232 => 32,                            // EPIPE
        145 => 41,                                  // ENOTEMPTY
        1113 => 42,                                 // EILSEQ
        // Winsock definitions of errno values.
        10004 | 10009 | 10013 | 10014 | 10022 | 10024 => winerror.saturating_sub(10000),
        // Other Winsock errors keep their own number.
        w if (10000..12000).contains(&w) => w,
        // CATCH-ALL: CPython maps every other Windows error to EINVAL.
        _ => 22,
    }
}

/// The UCRT's `_dosmaperr` (Win32 error code → `errno`), behind `open()`/`write()`.
#[must_use]
pub fn dosmaperr(code: i64) -> i64 {
    const TABLE: &[(i64, i64)] = &[
        (1, 22), (2, 2), (3, 2), (4, 24), (5, 13), (6, 9), (7, 12), (8, 12), (9, 12), (10, 7), (11, 8), (12, 22),
        (13, 22), (15, 2), (16, 13), (17, 18), (18, 2), (33, 13), (53, 2), (65, 13), (67, 2), (80, 17), (82, 13),
        (83, 13), (87, 22), (89, 11), (108, 13), (109, 32), (112, 28), (114, 9), (128, 10), (129, 10), (130, 9),
        (131, 22), (132, 13), (145, 41), (158, 13), (161, 2), (164, 11), (167, 13), (183, 17), (206, 2), (215, 11),
        (1816, 12),
    ];
    if let Some(&(_, errno)) = TABLE.iter().find(|&&(c, _)| c == code) {
        return errno;
    }
    if (19..=36).contains(&code) {
        13
    } else if (188..=202).contains(&code) {
        8
    } else {
        22
    }
}

/// MSVC CRT `strerror(errno)` (`_sys_errlist`).
#[must_use]
pub fn crt_strerror(errno: i64) -> &'static str {
    const MSVC: &[(i64, &str)] = &[
        (0, "No error"), (1, "Operation not permitted"), (2, "No such file or directory"), (3, "No such process"),
        (4, "Interrupted function call"), (5, "Input/output error"), (6, "No such device or address"),
        (7, "Arg list too long"), (8, "Exec format error"), (9, "Bad file descriptor"), (10, "No child processes"),
        (11, "Resource temporarily unavailable"), (12, "Not enough space"), (13, "Permission denied"),
        (14, "Bad address"), (16, "Resource device"), (17, "File exists"), (18, "Improper link"),
        (19, "No such device"), (20, "Not a directory"), (21, "Is a directory"), (22, "Invalid argument"),
        (23, "Too many open files in system"), (24, "Too many open files"),
        (25, "Inappropriate I/O control operation"), (27, "File too large"), (28, "No space left on device"),
        (29, "Invalid seek"), (30, "Read-only file system"), (31, "Too many links"), (32, "Broken pipe"),
        (33, "Domain error"), (34, "Result too large"), (36, "Resource deadlock avoided"),
        (38, "Filename too long"), (39, "No locks available"), (40, "Function not implemented"),
        (41, "Directory not empty"), (42, "Illegal byte sequence"),
    ];
    MSVC.iter().find(|&&(e, _)| e == errno).map_or("Unknown error", |&(_, s)| s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_error_formatting() {
        // Oracle: traceback.format_exception_only / str(e) of ast.parse(...) errors.
        let at = |msg: &str, lineno, offset, text: &str, end_offset| SyntaxErrorArgs {
            msg: msg.to_owned(),
            filename: Some("<unknown>".to_owned()),
            lineno: Some(lineno),
            offset: Some(offset),
            text: Some(text.to_owned()),
            end_lineno: Some(lineno),
            end_offset: Some(end_offset),
        };
        let e = PyException::syntax_error("SyntaxError", at("invalid syntax", 1, 0, "1 +", 0));
        assert_eq!(e.to_string(), "invalid syntax (<unknown>, line 1)");
        assert_eq!(e.format_exception_only(), "  File \"<unknown>\", line 1\n    1 +\nSyntaxError: invalid syntax\n");
        assert_eq!(e.final_line(), "SyntaxError: invalid syntax");
        let e = PyException::syntax_error("SyntaxError", at("'(' was never closed", 1, 1, "(a, b", 0));
        assert_eq!(
            e.format_exception_only(),
            "  File \"<unknown>\", line 1\n    (a, b\n    ^\nSyntaxError: '(' was never closed\n"
        );
        let e = PyException::syntax_error("IndentationError", at("unexpected indent", 1, 1, "\t$ x", -1));
        assert_eq!(
            e.format_exception_only(),
            "  File \"<unknown>\", line 1\n    \t$ x\n    ^\nIndentationError: unexpected indent\n"
        );
        let e = PyException::syntax_error("SyntaxError", at("invalid syntax", 1, 3, "x = 1", 4));
        assert_eq!(e.format_exception_only(), "  File \"<unknown>\", line 1\n    x = 1\n      ^\nSyntaxError: invalid syntax\n");
        let nul = SyntaxErrorArgs { msg: "source code string cannot contain null bytes".to_owned(), ..SyntaxErrorArgs::default() };
        let e = PyException::syntax_error("SyntaxError", nul);
        assert_eq!(e.to_string(), "source code string cannot contain null bytes");
        assert_eq!(e.format_exception_only(), "SyntaxError: source code string cannot contain null bytes\n");
    }
    #[test]
    fn names_and_chain() {
        let e = PyException::new("cpact.utils.path_guard", "PathNotAllowedError", "x");
        assert_eq!(e.type_name(), "PathNotAllowedError");
        assert_eq!(e.qualified_name(), "cpact.utils.path_guard.PathNotAllowedError");
        let v = PyException::builtin("ValueError", "bad").with_context(e.clone());
        assert_eq!(v.qualified_name(), "ValueError");
        assert_eq!(v.context.as_deref(), Some(&e));
        assert!(!v.suppress_context);
        let c = PyException::builtin("ValueError", "bad").with_cause(e);
        assert!(c.suppress_context && c.cause.is_some());
    }

    #[test]
    fn exception_chunks() {
        let e = PyException::builtin("ValueError", "Formatting field not found in record: 'x'")
            .with_context(PyException::builtin("KeyError", "'x'"));
        assert_eq!(
            e.format_traceback(),
            "Traceback (most recent call last):\nKeyError: 'x'\n\nDuring handling of the above exception, another \
             exception occurred:\n\nTraceback (most recent call last):\nValueError: Formatting field not found in \
             record: 'x'\n"
        );
        assert_eq!(PyException::builtin("StopIteration", "").final_line(), "StopIteration");
        let inner = PyException::new("yaml.scanner", "ScannerError", "bad");
        let outer = PyException::builtin("ValueError", "Invalid YAML format in x: bad").with_cause(inner);
        assert_eq!(
            outer.format_traceback(),
            "Traceback (most recent call last):\nyaml.scanner.ScannerError: bad\n\nThe above exception was the \
             direct cause of the following exception:\n\nTraceback (most recent call last):\nValueError: Invalid \
             YAML format in x: bad\n"
        );
        assert_eq!(PyException::builtin("KeyError", "").format_exception_only(), "KeyError\n");
    }

    #[test]
    fn os_error_str_forms() {
        assert_eq!(os_error_str(Some(2), None, Some("No such file or directory"), Some("x.txt"), false), "[Errno 2] No such file or directory: 'x.txt'");
        assert_eq!(os_error_str(None, None, Some("Socket is closed"), None, false), "Socket is closed");
        assert_eq!(os_error_str(None, None, Some("Unable"), None, true), "[Errno None] Unable");
    }

    #[cfg(windows)]
    #[test]
    fn windows_os_errors() {
        let io = std::io::Error::from_raw_os_error(2);
        let e = PyException::from_io(&io, Some("nope"), OsApi::Win32);
        assert_eq!(e.to_string(), "[WinError 2] The system cannot find the file specified: 'nope'");
        assert_eq!(e.qualname, "FileNotFoundError");
        assert!(e.is_os_error());
        let io = std::io::Error::from_raw_os_error(3);
        let e = PyException::from_io(&io, Some("a\\b"), OsApi::Crt);
        assert_eq!(e.to_string(), "[Errno 2] No such file or directory: 'a\\\\b'");
        let io = std::io::Error::from_raw_os_error(123);
        let e = PyException::from_io(&io, Some("a:b"), OsApi::Crt);
        assert_eq!(e.to_string(), "[Errno 22] Invalid argument: 'a:b'");
        assert_eq!(e.qualname, "OSError");
    }

    #[cfg(unix)]
    #[test]
    fn posix_os_errors() {
        let io = std::io::Error::from_raw_os_error(2);
        let e = PyException::from_io(&io, Some("nope"), OsApi::Win32);
        assert_eq!(e.to_string(), "[Errno 2] No such file or directory: 'nope'");
    }
}
