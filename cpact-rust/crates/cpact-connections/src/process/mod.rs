// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `subprocess` / `os` process boundary (Python: `local_connection.py`, `constants.py`).
//!
//! Mirrors exactly the subset of `subprocess.Popen`, `subprocess.run`, `os.getpgid`,
//! `os.getpgrp` and `os.killpg` that `LocalConnection` calls; see
//! `translation/boundaries.md` for every call site. Three impls:
//! [`real::RealProcessApi`] (`std::process`), [`mock::MockProcessApi`] (scripted,
//! multi-step) and [`replay::ReplayProcessApi`] / [`replay::RecordingProcessApi`].

pub mod cmdline;
pub mod mock;
pub mod real;
pub mod replay;

use std::fmt;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cpact_pyshim::py_builtins;
use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::py_fmt::{self, float_repr, str_repr};
use cpact_pyshim::py_io::{self, UnicodeDecodeError, UnicodeEncodeError};
use cpact_pyshim::value::PyValue;
use serde::{Deserialize, Serialize};

use crate::capture::ReplayMiss;
use crate::pyerr::PyOsError;

/// `subprocess.CREATE_NEW_PROCESS_GROUP` (Python reference: cpact/system_connections/local_connection.py:277).
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// `subprocess.CREATE_NO_WINDOW` (Python reference: cpact/system_connections/local_connection.py:390).
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A Python `int` or `float` as passed to `timeout=`; `Display` is Python's `str()`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PyNum {
    Int(i64),
    Float(f64),
}

impl PyNum {
    /// Seconds as a `Duration` (negative and NaN clamp to zero, huge values saturate),
    /// the way `Popen.wait` turns `timeout` into a deadline.
    #[must_use]
    pub fn as_duration(self) -> Duration {
        match self {
            Self::Int(i) => Duration::from_secs(u64::try_from(i).unwrap_or(0)),
            Self::Float(f) => {
                Duration::try_from_secs_f64(f).unwrap_or(if f > 0.0 { Duration::MAX } else { Duration::ZERO })
            }
        }
    }
}

impl fmt::Display for PyNum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(i) => write!(f, "{i}"),
            Self::Float(x) => f.write_str(&float_repr(*x)),
        }
    }
}

/// The `args` of `Popen`: a command string or an argument list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PopenArgs {
    Str(String),
    List(Vec<String>),
}

impl fmt::Display for PopenArgs {
    /// Python's `str(args)`: the string itself, or the list repr (`['a', 'b']`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Str(s) => f.write_str(s),
            Self::List(items) => {
                f.write_str("[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(&str_repr(item))?;
                }
                f.write_str("]")
            }
        }
    }
}

/// `stdin=` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StdinSpec {
    /// Not given: the child inherits CPACT's stdin (`subprocess.run` in `_kill_process_tree`).
    Inherit,
    /// `subprocess.DEVNULL`.
    DevNull,
    /// `subprocess.PIPE`.
    Pipe,
}

/// `stdout=` / `stderr=` argument.
#[derive(Debug)]
pub enum OutputSpec {
    /// `subprocess.PIPE`.
    Pipe,
    /// `subprocess.DEVNULL`.
    DevNull,
    /// A file object opened by the caller (`open(path, "wb")`); `path` lets the
    /// recorder read back what the child wrote.
    File { path: PathBuf, file: File },
}

impl OutputSpec {
    /// Kind without the file handle (request key).
    #[must_use]
    pub fn kind(&self) -> OutputKind {
        match self {
            Self::Pipe => OutputKind::Pipe,
            Self::DevNull => OutputKind::DevNull,
            Self::File { .. } => OutputKind::File,
        }
    }
}

/// [`OutputSpec`] without the handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputKind {
    Pipe,
    DevNull,
    File,
}

/// Keyword arguments of `subprocess.Popen` used by CPACT.
#[derive(Debug)]
pub struct PopenSpec {
    pub args: PopenArgs,
    pub shell: bool,
    pub stdin: StdinSpec,
    pub stdout: OutputSpec,
    pub stderr: OutputSpec,
    /// `text=True`: pipes use the locale encoding (cp1252 on Windows) and universal newlines.
    pub text: bool,
    /// `creationflags=` (Windows only; ignored on POSIX like Python does).
    pub creationflags: u32,
    /// `start_new_session=True` (POSIX only).
    pub start_new_session: bool,
}

/// Request key of a `Popen` call (record/replay).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PopenKey {
    pub args: PopenArgs,
    pub shell: bool,
    pub stdin: StdinSpec,
    pub stdout: OutputKind,
    pub stderr: OutputKind,
    pub text: bool,
    pub creationflags: u32,
    pub start_new_session: bool,
}

impl PopenSpec {
    /// The replay key of this call.
    #[must_use]
    pub fn key(&self) -> PopenKey {
        PopenKey {
            args: self.args.clone(),
            shell: self.shell,
            stdin: self.stdin,
            stdout: self.stdout.kind(),
            stderr: self.stderr.kind(),
            text: self.text,
            creationflags: self.creationflags,
            start_new_session: self.start_new_session,
        }
    }
}

/// `subprocess.run(args, stdout=..., stderr=..., timeout=..., check=False)`.
#[derive(Debug)]
pub struct RunSpec {
    pub args: PopenArgs,
    pub stdout: OutputSpec,
    pub stderr: OutputSpec,
    pub timeout: Option<PyNum>,
}

/// Request key of a `run` call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunKey {
    pub args: PopenArgs,
    pub stdout: OutputKind,
    pub stderr: OutputKind,
    pub timeout: Option<PyNum>,
}

impl RunSpec {
    #[must_use]
    pub fn key(&self) -> RunKey {
        RunKey { args: self.args.clone(), stdout: self.stdout.kind(), stderr: self.stderr.kind(), timeout: self.timeout }
    }
}

/// `subprocess.CompletedProcess` (only `returncode` is used: `check=False`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletedProcess {
    pub args: PopenArgs,
    pub returncode: i64,
}

/// `subprocess.TimeoutExpired`; `Display` equals `str(exc)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("Command '{cmd}' timed out after {timeout} seconds")]
pub struct TimeoutExpired {
    pub cmd: PopenArgs,
    pub timeout: PyNum,
}

/// What `process.wait(timeout=...)` raises.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum WaitError {
    /// `subprocess.TimeoutExpired(self.args, timeout)` (`timeout` as passed).
    #[error("Command '{cmd}' timed out after {} seconds", py_fmt::str(timeout))]
    Timeout { cmd: PopenArgs, timeout: PyValue },
    /// What `Popen.wait` raises computing its deadline from `timeout` (`TypeError`,
    /// `OverflowError`, `ValueError`).
    #[error("{}", .0.message)]
    Py(PyException),
}

/// A `timeout` Python value as the float `<float> + timeout` uses (`bool`/`int`/`float`).
///
/// # Errors
/// What `<float> + timeout` raises: `TypeError: unsupported operand type(s) for +:
/// 'float' and '<type>'` for non-numbers, `OverflowError: int too large to convert to
/// float` for an `int` beyond the float range (both checked against the oracle).
pub fn timeout_operand(timeout: &PyValue) -> Result<f64, PyException> {
    match timeout {
        PyValue::Bool(_) | PyValue::Int(_) | PyValue::BigInt(_) | PyValue::Float(_) => {
            py_builtins::float(timeout).map_err(|e| e.to_py_exception())
        }
        // CATCH-ALL: `float.__add__` and the reflected `__radd__` both decline.
        other => Err(PyException::builtin(
            "TypeError",
            format!("unsupported operand type(s) for +: 'float' and '{}'", other.tp_name()),
        )),
    }
}

/// `2**32 - 1`: `WaitForSingleObject`'s `DWORD` milliseconds wrap modulo `2**32`
/// (`PyLong_AsUnsignedLongMask`), and this value is `_winapi.INFINITE`.
const DWORD_MASK: u64 = 0xFFFF_FFFF;

/// `int(timeout * 1000)` reduced modulo `2**32` (the `DWORD` argument), for a positive
/// `timeout`.
///
/// # Errors
/// `OverflowError` (infinity) / `ValueError` (NaN) from `int()` of a float.
fn windows_millis_dword(timeout: &PyValue) -> Result<u64, PyException> {
    match timeout {
        PyValue::Bool(b) => Ok(if *b { 1000 } else { 0 }),
        PyValue::Int(i) => {
            // Two's complement masking is the reduction modulo 2**32.
            Ok(u64::try_from(i128::from(*i).wrapping_mul(1000) & i128::from(DWORD_MASK)).unwrap_or(0))
        }
        PyValue::BigInt(digits) => {
            // Exact decimal digits, reduced as they are read: (n * 1000) mod 2**32.
            let (neg, body) = digits.strip_prefix('-').map_or((false, digits.as_str()), |r| (true, r));
            let mut rem: u64 = 0;
            for d in body.bytes().filter(u8::is_ascii_digit) {
                rem = rem.wrapping_mul(10).wrapping_add(u64::from(d.wrapping_sub(b'0'))) & DWORD_MASK;
            }
            rem = rem.wrapping_mul(1000) & DWORD_MASK;
            Ok(if neg { rem.wrapping_neg() & DWORD_MASK } else { rem })
        }
        PyValue::Float(f) => {
            let ms = f * 1000.0;
            if ms.is_nan() {
                return Err(PyException::builtin("ValueError", "cannot convert float NaN to integer"));
            }
            if ms.is_infinite() {
                return Err(PyException::builtin("OverflowError", "cannot convert float infinity to integer"));
            }
            // `fmod` by a power of two is exact.
            let r = ms.trunc().rem_euclid(4_294_967_296.0);
            Ok(format!("{r:.0}").parse::<u64>().unwrap_or(0))
        }
        // CATCH-ALL: non-numbers already raised in `timeout_operand`.
        _ => Ok(0),
    }
}

/// CPython 3.11.9 `Popen.wait(timeout)` before it waits (`Lib/subprocess.py`, checked
/// against the oracle): `wait()` first computes `endtime = _time() + timeout`; Windows
/// `_wait` then waits `0` ms for `timeout <= 0`, else `int(timeout * 1000)` passed as a
/// `DWORD` (wrapping modulo `2**32`, `0xFFFFFFFF` = `INFINITE`); POSIX `_wait` polls until
/// `endtime - _time() <= 0`, which never happens for NaN or `+inf`. Returns how long to
/// wait (`None` = until the child exits).
///
/// # Errors
/// The exception Python raises from that arithmetic.
pub fn cpython_wait_limit(timeout: &PyValue, windows: bool) -> Result<Option<Duration>, PyException> {
    if matches!(timeout, PyValue::None) {
        return Ok(None);
    }
    let secs = timeout_operand(timeout)?;
    if !windows {
        if secs.is_nan() || secs == f64::INFINITY {
            return Ok(None);
        }
        return Ok(Some(Duration::try_from_secs_f64(secs.max(0.0)).unwrap_or(Duration::MAX)));
    }
    let non_positive = match timeout {
        PyValue::Bool(b) => !*b,
        PyValue::Int(i) => *i <= 0,
        PyValue::BigInt(d) => d.starts_with('-'),
        // CATCH-ALL: a float (`nan <= 0` is False).
        _ => secs <= 0.0,
    };
    if non_positive {
        return Ok(Some(Duration::ZERO));
    }
    let millis = windows_millis_dword(timeout)?;
    Ok((millis != DWORD_MASK).then(|| Duration::from_millis(millis)))
}

/// What `subprocess.Popen(...)` can raise for CPACT's arguments.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PopenError {
    /// `OSError` and subclasses (`FileNotFoundError`, `PermissionError`, ...).
    #[error(transparent)]
    Os(#[from] PyOsError),
    /// Mock/replay had nothing scripted for this request (not a Python exception).
    #[error(transparent)]
    Harness(#[from] ReplayMiss),
}

/// What `subprocess.run(...)` can raise (`check=False`).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RunError {
    #[error(transparent)]
    Popen(#[from] PopenError),
    #[error(transparent)]
    Timeout(#[from] TimeoutExpired),
}

/// Errors writing to / closing `process.stdin`.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum StdinError {
    /// `BrokenPipeError`, `OSError(EINVAL)`, ...
    #[error(transparent)]
    Os(#[from] PyOsError),
    /// The text could not be encoded with the locale encoding.
    #[error(transparent)]
    Encode(#[from] UnicodeEncodeError),
    /// `process.stdin` is `None` (Python would raise `AttributeError`).
    #[error("'NoneType' object has no attribute 'write'")]
    NotAPipe,
}

/// Which standard stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamName {
    Stdout,
    Stderr,
}

/// Windows only: a `Popen._readerthread` died reading or decoding a text-mode pipe.
/// CPython's `threading.excepthook` printed `Exception in thread Thread-N (_readerthread):`
/// and a traceback ending in this exception (`UnicodeDecodeError`, or the `OSError` of a
/// failed read) to stderr, and `communicate()` returned `None` for the stream. The
/// caller decides how to reproduce the stderr text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderThreadError {
    pub stream: StreamName,
    pub error: PyException,
}

/// Result of `process.communicate(...)` in text mode.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Communicated {
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub reader_thread_errors: Vec<ReaderThreadError>,
}

/// What `communicate()` can raise.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CommunicateError {
    /// POSIX: `_translate_newlines` failed after the child was reaped.
    #[error(transparent)]
    Decode(#[from] UnicodeDecodeError),
    /// `input=` could not be encoded.
    #[error(transparent)]
    Encode(#[from] UnicodeEncodeError),
    #[error(transparent)]
    Os(#[from] PyOsError),
    /// Bytes-mode pipes: CPACT never creates them (every PIPE call passes `text=True`).
    #[error("communicate() on a bytes-mode pipe is not part of the CPACT boundary")]
    BytesMode,
}

/// Signals CPACT sends (`signal.SIGKILL` only; Python reference: local_connection.py:363).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Signal {
    Kill,
}

/// `subprocess` module + the `os` process-group calls.
pub trait ProcessApi: Send + Sync {
    /// `subprocess.Popen(args, **kwargs)`.
    ///
    /// # Errors
    /// The `OSError` Python raises when the child cannot be created.
    fn popen(&self, spec: PopenSpec) -> Result<Arc<dyn Popen>, PopenError>;

    /// `subprocess.run(args, stdout=..., stderr=..., timeout=..., check=False)`; on
    /// timeout the child is killed and reaped before `TimeoutExpired` is returned.
    ///
    /// # Errors
    /// `OSError` from `Popen`, or `TimeoutExpired`.
    fn run(&self, spec: RunSpec) -> Result<CompletedProcess, RunError>;

    /// `os.getpgid(pid)` (POSIX).
    ///
    /// # Errors
    /// `ProcessLookupError` for an unknown pid.
    fn getpgid(&self, pid: u32) -> Result<i64, PyOsError>;

    /// `os.getpgrp()` (POSIX).
    fn getpgrp(&self) -> i64;

    /// `os.killpg(pgid, sig)` (POSIX).
    ///
    /// # Errors
    /// `ProcessLookupError` / `PermissionError`.
    fn killpg(&self, pgid: i64, sig: Signal) -> Result<(), PyOsError>;
}

/// A `subprocess.Popen` object. Shared between the worker thread (in `communicate`)
/// and the thread that kills it (`_kill_process_tree`), as in Python.
pub trait Popen: Send + Sync {
    /// `process.args`.
    fn args(&self) -> &PopenArgs;
    /// `process.pid`.
    fn pid(&self) -> u32;
    /// `process.returncode` (`None` while running or not yet reaped).
    fn returncode(&self) -> Option<i64>;
    /// `process.poll()`.
    fn poll(&self) -> Option<i64>;
    /// `process.wait(timeout=...)`; `timeout` is the Python value passed
    /// (`PyValue::None` = no timeout).
    ///
    /// # Errors
    /// `TimeoutExpired` when `timeout` elapses first (never with `None`); what the real
    /// `subprocess` raises computing the deadline ([`cpython_wait_limit`]).
    fn wait(&self, timeout: &PyValue) -> Result<i64, WaitError>;
    /// `process.kill()` (`TerminateProcess(h, 1)` on Windows, `SIGKILL` on POSIX).
    ///
    /// # Errors
    /// `OSError` other than "already exited".
    fn kill(&self) -> Result<(), PyOsError>;
    /// `bool(process.stdin)`.
    fn has_stdin(&self) -> bool;
    /// `process.stdin.write(text); process.stdin.flush()` (text mode).
    ///
    /// # Errors
    /// `BrokenPipeError`/`OSError`, `UnicodeEncodeError`.
    fn stdin_write(&self, text: &str) -> Result<(), StdinError>;
    /// `process.stdin.close()`.
    ///
    /// # Errors
    /// `OSError` from the final flush.
    fn stdin_close(&self) -> Result<(), StdinError>;
    /// `process.communicate(input=...)` (text mode, no timeout).
    ///
    /// # Errors
    /// See [`CommunicateError`].
    fn communicate(&self, input: Option<&str>) -> Result<Communicated, CommunicateError>;
}

/// `process.returncode` after `TerminateProcess(h, 1)` / `SIGKILL`.
pub const KILLED_RETURNCODE: i64 = if cfg!(windows) { 1 } else { -9 };

/// Text-mode decoding of captured pipe bytes, with CPython's per-platform failure shape:
/// Windows decodes in each reader thread (failure → `None` + [`ReaderThreadError`]);
/// POSIX decodes after `wait()` and raises the first `UnicodeDecodeError` (stdout first).
///
/// # Errors
/// POSIX decode failure.
pub fn finish_text_streams(stdout: Option<&[u8]>, stderr: Option<&[u8]>) -> Result<Communicated, CommunicateError> {
    finish_text_reads(stdout.map(|b| Ok(b.to_vec())), stderr.map(|b| Ok(b.to_vec())))
}

/// [`finish_text_streams`] for pipes whose read may have failed. A failed read is the
/// `OSError` CPython raises: on Windows inside that stream's `_readerthread` (the stream
/// is `None`, the thread's exception goes to `threading.excepthook`); on POSIX from the
/// `os.read` in `_communicate`'s selector loop, out of `communicate()` (stdout checked
/// first).
///
/// # Errors
/// POSIX read or decode failure.
pub fn finish_text_reads(
    stdout: Option<Result<Vec<u8>, PyOsError>>,
    stderr: Option<Result<Vec<u8>, PyOsError>>,
) -> Result<Communicated, CommunicateError> {
    let encoding = py_io::locale_encoding();
    let decode = |b: &[u8]| py_io::decode(b, encoding).map(|s| py_io::universal_newlines(&s).into_owned());
    let mut out = Communicated::default();
    let streams = [(StreamName::Stdout, stdout), (StreamName::Stderr, stderr)];
    if !cfg!(windows) {
        for (_, read) in &streams {
            if let Some(Err(e)) = read {
                return Err(CommunicateError::Os(e.clone()));
            }
        }
    }
    for (name, read) in streams {
        let text = match read {
            None => continue,
            Some(Ok(bytes)) => match decode(&bytes) {
                Ok(t) => Some(t),
                Err(error) if cfg!(windows) => {
                    let error = PyException::builtin("UnicodeDecodeError", error.to_string());
                    out.reader_thread_errors.push(ReaderThreadError { stream: name, error });
                    None
                }
                Err(error) => return Err(CommunicateError::Decode(error)),
            },
            Some(Err(e)) => {
                out.reader_thread_errors.push(ReaderThreadError { stream: name, error: PyException::from(&e) });
                None
            }
        };
        match name {
            StreamName::Stdout => out.stdout = text,
            StreamName::Stderr => out.stderr = text,
        }
    }
    Ok(out)
}

/// Encode `text` for a text-mode stdin pipe (locale encoding, strict).
///
/// # Errors
/// `UnicodeEncodeError`.
pub fn encode_stdin_text(text: &str) -> Result<Vec<u8>, UnicodeEncodeError> {
    py_io::encode(text, py_io::locale_encoding(), py_io::EncodeErrors::Strict)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_str_forms() {
        let a = PopenArgs::List(vec!["taskkill".into(), "/F".into(), "it's".into()]);
        assert_eq!(a.to_string(), "['taskkill', '/F', \"it's\"]");
        let t = TimeoutExpired { cmd: a, timeout: PyNum::Int(30) };
        assert_eq!(t.to_string(), "Command '['taskkill', '/F', \"it's\"]' timed out after 30 seconds");
        let t = TimeoutExpired { cmd: PopenArgs::Str("x".into()), timeout: PyNum::Float(0.5) };
        assert_eq!(t.to_string(), "Command 'x' timed out after 0.5 seconds");
    }

    #[test]
    fn text_streams_translate_newlines() {
        let c = finish_text_streams(Some(b"a\r\nb\rc\n"), Some(b"")).unwrap();
        assert_eq!(c.stdout.as_deref(), Some("a\nb\nc\n"));
        assert_eq!(c.stderr.as_deref(), Some(""));
    }

    #[cfg(windows)]
    #[test]
    fn windows_decode_failure_is_none_plus_reader_error() {
        // 0x81 is undefined in cp1252.
        let c = finish_text_streams(Some(b"ok\x81"), Some(b"e")).unwrap();
        assert_eq!(c.stdout, None);
        assert_eq!(c.stderr.as_deref(), Some("e"));
        assert_eq!(
            c.reader_thread_errors[0].error.to_string(),
            "'charmap' codec can't decode byte 0x81 in position 2: character maps to <undefined>"
        );
    }

    /// `Popen.wait(timeout)` before waiting, as the oracle (CPython 3.11.9, Windows):
    /// `'5'` → TypeError, `10**400` → OverflowError, `inf` → OverflowError, `nan` →
    /// ValueError; `-5`, `False`, `2**64` → immediate timeout; `4294968` → 0.71 s;
    /// `2**64 + 1000` → 1000 s (all as observed with the oracle).
    #[test]
    fn cpython_wait_limits() {
        let ms = |m: u64| Ok(Some(Duration::from_millis(m)));
        let err = |v: &PyValue, w: bool| cpython_wait_limit(v, w).unwrap_err().final_line();
        assert_eq!(err(&PyValue::Str("5".into()), true), "TypeError: unsupported operand type(s) for +: 'float' and 'str'");
        assert_eq!(err(&PyValue::List(vec![PyValue::Int(1)]), false), "TypeError: unsupported operand type(s) for +: 'float' and 'list'");
        let huge = PyValue::BigInt(format!("1{}", "0".repeat(400)));
        assert_eq!(err(&huge, true), "OverflowError: int too large to convert to float");
        assert_eq!(err(&PyValue::Float(f64::INFINITY), true), "OverflowError: cannot convert float infinity to integer");
        assert_eq!(err(&PyValue::Float(f64::NAN), true), "ValueError: cannot convert float NaN to integer");
        assert_eq!(cpython_wait_limit(&PyValue::None, true), Ok(None));
        assert_eq!(cpython_wait_limit(&PyValue::Int(-5), true), ms(0));
        assert_eq!(cpython_wait_limit(&PyValue::Bool(false), true), ms(0));
        assert_eq!(cpython_wait_limit(&PyValue::Bool(true), true), ms(1000));
        assert_eq!(cpython_wait_limit(&PyValue::BigInt("18446744073709551616".into()), true), ms(0));
        assert_eq!(cpython_wait_limit(&PyValue::BigInt("18446744073709552616".into()), true), ms(1_000_000));
        assert_eq!(cpython_wait_limit(&PyValue::BigInt("-1000000000000000000000000000000".into()), true), ms(0));
        assert_eq!(cpython_wait_limit(&PyValue::Int(4_294_968), true), ms(704));
        assert_eq!(cpython_wait_limit(&PyValue::Float(-0.0004), true), ms(0));
        assert_eq!(cpython_wait_limit(&PyValue::Float(1.5), true), ms(1500));
        // int(4294967.295 * 1000) == 0xFFFFFFFF == INFINITE.
        assert_eq!(cpython_wait_limit(&PyValue::Float(4_294_967.295_5), true), Ok(None));
        // POSIX: NaN and +inf never time out; negatives time out at once.
        assert_eq!(cpython_wait_limit(&PyValue::Float(f64::NAN), false), Ok(None));
        assert_eq!(cpython_wait_limit(&PyValue::Float(f64::INFINITY), false), Ok(None));
        assert_eq!(cpython_wait_limit(&PyValue::Int(-5), false), ms(0));
        assert_eq!(cpython_wait_limit(&PyValue::Int(5), false), ms(5000));
    }

    #[test]
    fn wait_error_text() {
        let e = WaitError::Timeout { cmd: PopenArgs::Str("x".into()), timeout: PyValue::Bool(true) };
        assert_eq!(e.to_string(), "Command 'x' timed out after True seconds");
    }

    #[test]
    fn pynum_duration() {
        assert_eq!(PyNum::Int(-1).as_duration(), Duration::ZERO);
        assert_eq!(PyNum::Float(1.5).as_duration(), Duration::from_millis(1500));
        assert_eq!(PyNum::Float(f64::INFINITY).as_duration(), Duration::MAX);
    }
}
