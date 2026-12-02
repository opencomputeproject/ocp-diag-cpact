// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python's `sys.stdout` / `sys.stderr`, `print()`, `atexit` and interpreter exit for CPACT.
//!
//! CPython 3.11 (`Python/pylifecycle.c` `create_stdio`, `Modules/_io/textio.c`) gives each
//! standard stream a `TextIOWrapper`:
//!
//! | | console | redirected (pipe/file) |
//! |---|---|---|
//! | encoding | UTF-8 (`_WindowsConsoleIO`) | locale: cp1252 on Windows, UTF-8 on Linux (D1) |
//! | stdout errors | strict | `surrogateescape` = strict for non-surrogates: `UnicodeEncodeError` |
//! | stderr errors | backslashreplace | backslashreplace |
//! | stdout buffering | line | block (8 KiB) |
//! | stderr buffering | line | line (3.9+) |
//!
//! Writes translate `\n` to `os.linesep` *before* encoding, so `UnicodeEncodeError`
//! positions count the inserted `\r`. A write that fails to encode adds nothing to the
//! buffer; earlier writes stay buffered and reach the stream at the next flush.
//!
//! `sys.stdout` / `sys.stderr` are replaceable ([`set_stdout`], [`set_stderr`]): colorama's
//! `init()` installs its `StreamWrapper` there (`cpact-pylibs::colorama`). [`finalize`]
//! reproduces interpreter exit: `atexit` callbacks (LIFO), then `flush_std_files()`; a
//! failed flush prints `Exception ignored in: <repr>` and turns the exit status into 120.
//!
//! Python reference: CPython v3.11.9 `Python/pylifecycle.c` (`create_stdio`,
//! `flush_std_files`, `Py_FinalizeEx`), `Modules/_io/textio.c` (`_io_TextIOWrapper_write_impl`),
//! `Python/bltinmodule.c` (`builtin_print_impl`), `Modules/main.c` (`Py_RunMain`: status 120).

use crate::py_exception::{self, OsErrorArgs, PyException, crt_errno, errno_class, os_error_str};
use crate::py_io::{self, EncodeErrors, Encoding, StdStream, UnicodeEncodeError};
use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};

/// `io.DEFAULT_BUFFER_SIZE` (TextIOWrapper chunk size and BufferedWriter size).
const DEFAULT_BUFFER_SIZE: usize = 8192;

/// Exit status Python uses when `Py_FinalizeEx()` fails (a standard stream could not be
/// flushed). Python reference: `Modules/main.c` `Py_RunMain`.
pub const FINALIZE_FAILED_STATUS: i32 = 120;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------
// Exceptions (the exception type itself is `crate::py_exception::PyException`)
// ---------------------------------------------------------------------------------------

/// Errors a Python text stream raises on `write` / `flush` / `close`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StreamError {
    /// Redirected stdout (strict cp1252) met an unencodable character (D1).
    #[error(transparent)]
    Encode(#[from] UnicodeEncodeError),
    /// `OSError` and its subclasses; `Display` is `str(e)`.
    #[error("{}", os_error_str(Some(i64::from(*errno)), None, Some(strerror), filename.as_deref(), false))]
    Os { type_name: &'static str, errno: i32, strerror: String, filename: Option<String> },
    /// `ValueError: I/O operation on closed file.`
    #[error("I/O operation on closed file.")]
    Closed,
    /// Any other exception raised inside a stream wrapper.
    #[error("{}", .0.message)]
    Other(PyException),
}

impl StreamError {
    /// `type(e).__name__`.
    #[must_use]
    pub fn type_name(&self) -> &str {
        match self {
            Self::Encode(_) => "UnicodeEncodeError",
            Self::Os { type_name, .. } => type_name,
            Self::Closed => "ValueError",
            Self::Other(e) => e.type_name(),
        }
    }

    /// `OSError` built from a Rust I/O error the way CPython builds it from `errno` after
    /// a C runtime `write()`/`open()` (Windows: the UCRT's `_dosmaperr` of the Win32
    /// error code; `EINVAL` when Rust has no OS code).
    #[must_use]
    pub fn from_io(err: &std::io::Error, filename: Option<&Path>) -> Self {
        let errno = crt_errno(err);
        Self::Os {
            type_name: errno_class(errno),
            errno: i32::try_from(errno).unwrap_or(22),
            strerror: py_exception::strerror(errno, err),
            filename: filename.map(|p| p.to_string_lossy().into_owned()),
        }
    }
}

impl From<StreamError> for PyException {
    fn from(e: StreamError) -> Self {
        match e {
            StreamError::Other(exc) => exc,
            StreamError::Os { type_name, errno, strerror, filename } => PyException::os_error(
                type_name,
                OsErrorArgs { errno: Some(i64::from(errno)), strerror: Some(strerror), filename, ..OsErrorArgs::default() },
            ),
            other => PyException::builtin(other.type_name(), other.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Text streams
// ---------------------------------------------------------------------------------------

/// The Python text-file protocol CPACT and its libraries use on `sys.stdout`, `sys.stderr`
/// and logging streams. Implemented by [`TextIoWrapper`] and by colorama's `StreamWrapper`.
/// `Any` gives `isinstance`/`type(...)` checks (`&*stream as &dyn Any`).
pub trait TextStream: std::any::Any + Send + Sync {
    /// `stream.write(text)`.
    ///
    /// # Errors
    /// `UnicodeEncodeError`, `OSError`, `ValueError` (closed) as Python raises them.
    fn write(&self, text: &str) -> Result<(), StreamError>;

    /// `stream.flush()`.
    ///
    /// # Errors
    /// `OSError` from the underlying stream; `ValueError` when closed.
    fn flush(&self) -> Result<(), StreamError>;

    /// `stream.isatty()`.
    fn isatty(&self) -> bool;

    /// `stream.closed`.
    fn closed(&self) -> bool;

    /// `stream.fileno()`; `None` where Python raises.
    fn fileno(&self) -> Option<i32>;

    /// `stream.close()`.
    ///
    /// # Errors
    /// The error of the final flush (the stream is closed anyway).
    fn close(&self) -> Result<(), StreamError>;

    /// `repr(stream)`.
    fn repr(&self) -> String;

    /// `getattr(stream, "name", "")` as `str`.
    fn name(&self) -> String;
}

/// Where a [`TextIoWrapper`]'s bytes go.
#[derive(Debug)]
enum Sink {
    Std(StdStream),
    File(Option<std::fs::File>),
}

#[derive(Debug)]
struct WrapperState {
    pending: Vec<u8>,
    closed: bool,
    sink: Sink,
}

/// `io.TextIOWrapper` over a `BufferedWriter`: newline translation, encoding with an
/// error handler, line buffering, block buffering (8 KiB) and `close()`.
///
/// The two buffering levels of CPython (TextIOWrapper pending chunk + BufferedWriter)
/// are merged into one buffer flushed when it exceeds 8 KiB: the bytes and their order
/// are the same, only the moment a large block reaches the OS can differ.
#[derive(Debug)]
pub struct TextIoWrapper {
    name: String,
    mode: &'static str,
    encoding_name: String,
    encoding: Encoding,
    errors: EncodeErrors,
    line_buffering: bool,
    isatty: bool,
    fileno: Option<i32>,
    state: Mutex<WrapperState>,
}

/// `open()` mode for a text file written by CPACT or `logging.FileHandler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// `"w"`: truncate.
    Write,
    /// `"a"`: append.
    Append,
}

impl WriteMode {
    /// The Python mode string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Write => "w",
            Self::Append => "a",
        }
    }
}

impl TextIoWrapper {
    /// `sys.__stdout__` / `sys.__stderr__` as CPython 3.11 creates them at startup.
    #[must_use]
    pub fn std(stream: StdStream) -> Self {
        let (console, name, fileno) = match stream {
            StdStream::Stdout => (std::io::stdout().is_terminal(), "<stdout>", 1),
            StdStream::Stderr => (std::io::stderr().is_terminal(), "<stderr>", 2),
        };
        // D1: a console gets UTF-8, a pipe/file the locale encoding.
        let encoding = if console { Encoding::Utf8 } else { py_io::locale_encoding() };
        let errors = match stream {
            StdStream::Stdout => EncodeErrors::Strict,
            StdStream::Stderr => EncodeErrors::BackslashReplace,
        };
        let line_buffering = console || stream == StdStream::Stderr;
        Self {
            name: name.to_owned(),
            mode: "w",
            encoding_name: encoding_name(encoding).to_owned(),
            encoding,
            errors,
            line_buffering,
            isatty: console,
            fileno: Some(fileno),
            state: Mutex::new(WrapperState { pending: Vec::new(), closed: false, sink: Sink::Std(stream) }),
        }
    }

    /// `open(path, mode, encoding=encoding)` for writing text (`None` = locale encoding).
    ///
    /// # Errors
    /// `OSError` (with the file name) as `open()` raises it.
    pub fn open(path: &Path, mode: WriteMode, encoding: Option<Encoding>) -> Result<Self, StreamError> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .append(mode == WriteMode::Append)
            .truncate(mode == WriteMode::Write)
            .open(path)
            .map_err(|e| StreamError::from_io(&e, Some(path)))?;
        let encoding = encoding.unwrap_or_else(py_io::locale_encoding);
        Ok(Self {
            name: path.to_string_lossy().into_owned(),
            mode: mode.as_str(),
            encoding_name: encoding_name(encoding).to_owned(),
            encoding,
            errors: EncodeErrors::Strict,
            line_buffering: false,
            isatty: false,
            fileno: None,
            state: Mutex::new(WrapperState { pending: Vec::new(), closed: false, sink: Sink::File(Some(file)) }),
        })
    }

    /// `stream.encoding`.
    #[must_use]
    pub fn encoding(&self) -> &str {
        &self.encoding_name
    }

    /// `stream.line_buffering`.
    #[must_use]
    pub fn line_buffering(&self) -> bool {
        self.line_buffering
    }

    fn write_out(state: &mut WrapperState) -> Result<(), StreamError> {
        if state.pending.is_empty() {
            return Ok(());
        }
        let result = match &mut state.sink {
            Sink::Std(StdStream::Stdout) => {
                let mut out = std::io::stdout().lock();
                out.write_all(&state.pending).and_then(|()| out.flush())
            }
            Sink::Std(StdStream::Stderr) => {
                let mut err = std::io::stderr().lock();
                err.write_all(&state.pending).and_then(|()| err.flush())
            }
            Sink::File(Some(f)) => f.write_all(&state.pending),
            Sink::File(None) => return Err(StreamError::Closed),
        };
        match result {
            Ok(()) => {
                state.pending.clear();
                Ok(())
            }
            // The BufferedWriter keeps what it could not write.
            Err(e) => Err(StreamError::from_io(&e, None)),
        }
    }
}

/// The codec name Python reports in `stream.encoding` for a locale/console stream.
fn encoding_name(e: Encoding) -> &'static str {
    match e {
        Encoding::Utf8 => "utf-8",
        Encoding::Cp1252 => "cp1252",
    }
}

impl TextStream for TextIoWrapper {
    fn write(&self, text: &str) -> Result<(), StreamError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(StreamError::Closed);
        }
        let haslf = text.contains('\n');
        let translated = if haslf { py_io::to_os_newlines(text) } else { std::borrow::Cow::Borrowed(text) };
        let needflush = self.line_buffering && (haslf || translated.contains('\r'));
        let bytes = py_io::encode(&translated, self.encoding, self.errors)?;
        state.pending.extend_from_slice(&bytes);
        if needflush || state.pending.len() > DEFAULT_BUFFER_SIZE {
            Self::write_out(&mut state)?;
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), StreamError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(StreamError::Closed);
        }
        Self::write_out(&mut state)
    }

    fn isatty(&self) -> bool {
        self.isatty
    }

    fn closed(&self) -> bool {
        lock(&self.state).closed
    }

    fn fileno(&self) -> Option<i32> {
        self.fileno
    }

    fn close(&self) -> Result<(), StreamError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Ok(());
        }
        let flushed = Self::write_out(&mut state);
        state.closed = true;
        if let Sink::File(f) = &mut state.sink {
            *f = None;
        }
        flushed
    }

    fn repr(&self) -> String {
        format!(
            "<_io.TextIOWrapper name={} mode='{}' encoding='{}'>",
            crate::py_fmt::str_repr(&self.name),
            self.mode,
            self.encoding_name
        )
    }

    fn name(&self) -> String {
        self.name.clone()
    }
}

/// `"0x…"` as CPython's `%p` prints an object address in a default `repr()` (decision D4).
#[must_use]
pub fn object_address<T: ?Sized>(obj: &T) -> String {
    format_address(std::ptr::from_ref(obj).cast::<u8>().addr())
}

/// `"0x…"` for a raw address, formatted as CPython's `%p`.
#[must_use]
pub fn format_address(addr: usize) -> String {
    if cfg!(windows) { format!("0x{addr:016X}") } else { format!("0x{addr:x}") }
}

// ---------------------------------------------------------------------------------------
// sys.argv
// ---------------------------------------------------------------------------------------

/// `sys.argv` once assigned (`None`: the process arguments).
static ARGV: RwLock<Option<Vec<String>>> = RwLock::new(None);

/// `sys.argv`: the process arguments (lossily decoded), unless [`set_argv`] replaced
/// them. `sys.argv[0]` is the program as invoked (`main.py` under Python).
#[must_use]
pub fn argv() -> Vec<String> {
    if let Some(v) = ARGV.read().unwrap_or_else(PoisonError::into_inner).as_ref() {
        return v.clone();
    }
    std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect()
}

/// `sys.argv = argv` (`None` restores the process arguments).
pub fn set_argv(argv: Option<Vec<String>>) {
    *ARGV.write().unwrap_or_else(PoisonError::into_inner) = argv;
}

// ---------------------------------------------------------------------------------------
// sys.stdout / sys.stderr
// ---------------------------------------------------------------------------------------

struct StdSlots {
    dunder_stdout: Arc<TextIoWrapper>,
    dunder_stderr: Arc<TextIoWrapper>,
    stdout: RwLock<Arc<dyn TextStream>>,
    stderr: RwLock<Arc<dyn TextStream>>,
}

fn slots() -> &'static StdSlots {
    static SLOTS: OnceLock<StdSlots> = OnceLock::new();
    SLOTS.get_or_init(|| {
        let out = Arc::new(TextIoWrapper::std(StdStream::Stdout));
        let err = Arc::new(TextIoWrapper::std(StdStream::Stderr));
        StdSlots {
            stdout: RwLock::new(Arc::clone(&out) as Arc<dyn TextStream>),
            stderr: RwLock::new(Arc::clone(&err) as Arc<dyn TextStream>),
            dunder_stdout: out,
            dunder_stderr: err,
        }
    })
}

/// `sys.__stdout__`.
#[must_use]
pub fn dunder_stdout() -> Arc<TextIoWrapper> {
    Arc::clone(&slots().dunder_stdout)
}

/// `sys.__stderr__`.
#[must_use]
pub fn dunder_stderr() -> Arc<TextIoWrapper> {
    Arc::clone(&slots().dunder_stderr)
}

/// `sys.stdout` (whatever is installed now).
#[must_use]
pub fn stdout() -> Arc<dyn TextStream> {
    Arc::clone(&slots().stdout.read().unwrap_or_else(PoisonError::into_inner))
}

/// `sys.stderr` (whatever is installed now).
#[must_use]
pub fn stderr() -> Arc<dyn TextStream> {
    Arc::clone(&slots().stderr.read().unwrap_or_else(PoisonError::into_inner))
}

/// `sys.stdout = stream`.
pub fn set_stdout(stream: Arc<dyn TextStream>) {
    *slots().stdout.write().unwrap_or_else(PoisonError::into_inner) = stream;
}

/// `sys.stderr = stream`.
pub fn set_stderr(stream: Arc<dyn TextStream>) {
    *slots().stderr.write().unwrap_or_else(PoisonError::into_inner) = stream;
}

/// `a is b` for two stream objects.
#[must_use]
pub fn same_stream(a: &Arc<dyn TextStream>, b: &Arc<dyn TextStream>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

/// `stream is sys.__stdout__ or stream is sys.__stderr__`.
#[must_use]
pub fn is_dunder_std(stream: &Arc<dyn TextStream>) -> bool {
    let p = Arc::as_ptr(stream);
    std::ptr::addr_eq(p, Arc::as_ptr(&slots().dunder_stdout)) || std::ptr::addr_eq(p, Arc::as_ptr(&slots().dunder_stderr))
}

// ---------------------------------------------------------------------------------------
// print()
// ---------------------------------------------------------------------------------------

/// Keyword arguments of `print()`; `Default` is `sep=" ", end="\n", file=sys.stdout, flush=False`.
#[derive(Default, Clone)]
pub struct PrintOptions<'a> {
    pub sep: Option<&'a str>,
    pub end: Option<&'a str>,
    pub file: Option<Arc<dyn TextStream>>,
    pub flush: bool,
}

/// `print(*args)` (each argument already converted with `str()`, e.g. `py_fmt::str`).
///
/// # Errors
/// The exception the stream raised; earlier pieces stay written (Python writes each
/// argument, separator and `end` with its own `write()` call).
pub fn print(args: &[&str]) -> Result<(), StreamError> {
    print_with(args, &PrintOptions::default())
}

/// `print(*args, file=sys.stderr)`.
///
/// # Errors
/// As [`print`].
pub fn eprint(args: &[&str]) -> Result<(), StreamError> {
    print_with(args, &PrintOptions { file: Some(stderr()), ..PrintOptions::default() })
}

/// `print(*args, sep=..., end=..., file=..., flush=...)`.
///
/// # Errors
/// As [`print`].
pub fn print_with(args: &[&str], opts: &PrintOptions<'_>) -> Result<(), StreamError> {
    let file = opts.file.clone().unwrap_or_else(stdout);
    let sep = opts.sep.unwrap_or(" ");
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            file.write(sep)?;
        }
        file.write(arg)?;
    }
    file.write(opts.end.unwrap_or("\n"))?;
    if opts.flush {
        file.flush()?;
    }
    Ok(())
}

/// `traceback.print_exception(exc, file=stream)`: each chunk is one `write()`.
///
/// # Errors
/// The first failed write.
pub fn print_exception(exc: &PyException, stream: &dyn TextStream) -> Result<(), StreamError> {
    for chunk in exc.traceback_chunks() {
        stream.write(&chunk)?;
    }
    Ok(())
}

/// `sys.excepthook` for an uncaught exception: the traceback (frames omitted, D11) on
/// `sys.stderr`. The caller exits with status 1 via [`finalize`].
pub fn excepthook(exc: &PyException) {
    let err = stderr();
    // Python reports a failing excepthook on the C-level stderr; nothing useful remains.
    let _ = print_exception(exc, err.as_ref());
    let _ = err.flush();
}

// ---------------------------------------------------------------------------------------
// atexit and interpreter exit
// ---------------------------------------------------------------------------------------

type AtExitFn = Box<dyn FnOnce() -> Result<(), PyException> + Send>;

fn atexit_list() -> &'static Mutex<Vec<(String, AtExitFn)>> {
    static LIST: OnceLock<Mutex<Vec<(String, AtExitFn)>>> = OnceLock::new();
    LIST.get_or_init(|| Mutex::new(Vec::new()))
}

/// `atexit.register(func)`; `func_repr` is `repr(func)` for the "Exception ignored" report.
pub fn atexit_register(func_repr: impl Into<String>, func: AtExitFn) {
    lock(atexit_list()).push((func_repr.into(), func));
}

/// `atexit._run_exitfuncs()`: callbacks in reverse registration order; a failing one is
/// reported on `sys.stderr` and the rest still run.
pub fn run_atexit() {
    loop {
        let next = lock(atexit_list()).pop();
        let Some((repr, func)) = next else { break };
        if let Err(exc) = func() {
            let err = stderr();
            let _ = err.write(&format!("Exception ignored in atexit callback: {repr}\n"));
            let _ = print_exception(&exc, err.as_ref());
        }
    }
}

/// `flush_std_files()`; `false` when a flush failed. A failed `sys.stdout` flush is
/// reported as an unraisable exception on `sys.stderr`; a failed `sys.stderr` flush is
/// silent.
pub fn flush_std_files() -> bool {
    let mut ok = true;
    let out = stdout();
    if !out.closed()
        && let Err(e) = out.flush()
    {
        // PyErr_WriteUnraisable(fout): the C call has no Python frames, so no traceback.
        let mut msg = String::new();
        let _ = writeln!(msg, "Exception ignored in: {}", out.repr());
        let _ = writeln!(msg, "{}", PyException::from(e).final_line());
        let _ = stderr().write(&msg);
        ok = false;
    }
    let err = stderr();
    if !err.closed() && err.flush().is_err() {
        ok = false;
    }
    ok
}

/// Interpreter exit after the program finished with `status` (0, `sys.exit(n)`, or 1 for
/// an uncaught exception): `atexit` callbacks, then `flush_std_files()`. Returns the
/// process exit status: `status`, or 120 when a standard stream could not be flushed.
#[must_use]
pub fn finalize(status: i32) -> i32 {
    run_atexit();
    if flush_std_files() { status } else { FINALIZE_FAILED_STATUS }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_errors() {
        if cfg!(windows) {
            let e = StreamError::from_io(&std::io::Error::from_raw_os_error(232), None);
            assert_eq!((e.type_name(), e.to_string().as_str()), ("OSError", "[Errno 22] Invalid argument"));
            let e = StreamError::from_io(&std::io::Error::from_raw_os_error(109), None);
            assert_eq!((e.type_name(), e.to_string().as_str()), ("BrokenPipeError", "[Errno 32] Broken pipe"));
            let e = StreamError::from_io(&std::io::Error::from_raw_os_error(3), Some(Path::new("C:\\no\\x.log")));
            assert_eq!(e.to_string(), "[Errno 2] No such file or directory: 'C:\\\\no\\\\x.log'");
            assert_eq!(e.type_name(), "FileNotFoundError");
        }
    }
}
