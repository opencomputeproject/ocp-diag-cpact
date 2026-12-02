// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python `OSError` family as the boundary callers see it.
//!
//! CPACT turns most boundary exceptions into text with `str(e)` (task `stderr`,
//! log lines), and dispatches on the class (`except socket.timeout`,
//! `except OSError`). [`PyOsError`] carries both: the class and the fields CPython's
//! `OSError.__str__` formats. It is the serialisable (capture/replay) form of an
//! `OSError`; the text, the errno/WinError tables and the class selection are
//! `cpact_pyshim::py_exception`'s, and it converts to and from the shared
//! [`PyException`] without loss.

use std::fmt;

use cpact_pyshim::py_exception::{OsApi, OsErrorArgs, PyException, ToPyException, errno_class, os_error_str};
use serde::{Deserialize, Serialize};

// Python reference: CPython v3.11.9 `PC/errmap.h` (re-exported for boundary callers).
pub use cpact_pyshim::py_exception::winerror_to_errno;

/// Python exception class of an [`PyOsError`] (only the ones CPACT can meet).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsErrorClass {
    OSError,
    FileNotFoundError,
    PermissionError,
    ProcessLookupError,
    BrokenPipeError,
    ConnectionRefusedError,
    ConnectionResetError,
    ConnectionAbortedError,
    TimeoutError,
    FileExistsError,
    IsADirectoryError,
    NotADirectoryError,
    InterruptedError,
    BlockingIOError,
    ChildProcessError,
    /// `socket.gaierror` (a subclass of `OSError`).
    Gaierror,
}

impl OsErrorClass {
    const ALL: [Self; 16] = [
        Self::OSError,
        Self::FileNotFoundError,
        Self::PermissionError,
        Self::ProcessLookupError,
        Self::BrokenPipeError,
        Self::ConnectionRefusedError,
        Self::ConnectionResetError,
        Self::ConnectionAbortedError,
        Self::TimeoutError,
        Self::FileExistsError,
        Self::IsADirectoryError,
        Self::NotADirectoryError,
        Self::InterruptedError,
        Self::BlockingIOError,
        Self::ChildProcessError,
        Self::Gaierror,
    ];

    /// The class name as Python prints it in tracebacks and `repr()`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::OSError => "OSError",
            Self::FileNotFoundError => "FileNotFoundError",
            Self::PermissionError => "PermissionError",
            Self::ProcessLookupError => "ProcessLookupError",
            Self::BrokenPipeError => "BrokenPipeError",
            Self::ConnectionRefusedError => "ConnectionRefusedError",
            Self::ConnectionResetError => "ConnectionResetError",
            Self::ConnectionAbortedError => "ConnectionAbortedError",
            Self::TimeoutError => "TimeoutError",
            Self::FileExistsError => "FileExistsError",
            Self::IsADirectoryError => "IsADirectoryError",
            Self::NotADirectoryError => "NotADirectoryError",
            Self::InterruptedError => "InterruptedError",
            Self::BlockingIOError => "BlockingIOError",
            Self::ChildProcessError => "ChildProcessError",
            Self::Gaierror => "gaierror",
        }
    }

    /// `type(e).__module__`.
    #[must_use]
    pub fn module(self) -> &'static str {
        if self == Self::Gaierror { "socket" } else { "builtins" }
    }

    /// The class for `module.qualname`, if it is one CPACT can meet.
    #[must_use]
    pub fn from_python_name(module: &str, qualname: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.module() == module && c.name() == qualname)
    }

    /// CPython's errno → subclass table (`Objects/exceptions.c`, `_PyExc_InitState`)
    /// for this platform (`cpact_pyshim::py_exception::errno_class`).
    #[must_use]
    pub fn from_errno(errno: i64) -> Self {
        Self::from_python_name("builtins", errno_class(errno)).unwrap_or(Self::OSError)
    }
}

/// A Python `OSError` (or subclass). `Display` equals `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PyOsError {
    pub class: OsErrorClass,
    /// `exc.errno` (`None` for single-argument errors such as `OSError("Socket is closed")`).
    pub errno: Option<i64>,
    /// `exc.winerror` (Windows only).
    pub winerror: Option<i64>,
    /// `exc.strerror`; for single-argument errors, the message itself.
    pub strerror: Option<String>,
    /// `exc.filename`.
    pub filename: Option<String>,
    /// When `errno` is `None` but Python still printed `[Errno None] ...`
    /// (paramiko's `NoValidConnectionsError` calls `OSError(None, msg)`).
    #[serde(default)]
    pub errno_none_with_message: bool,
}

impl PyOsError {
    /// `OSError(message)`: one argument, `str()` is the message.
    #[must_use]
    pub fn message(class: OsErrorClass, message: impl Into<String>) -> Self {
        Self {
            class,
            errno: None,
            winerror: None,
            strerror: Some(message.into()),
            filename: None,
            errno_none_with_message: false,
        }
    }

    /// `OSError(errno, strerror[, filename])`.
    #[must_use]
    pub fn errno(errno: i64, strerror: impl Into<String>, filename: Option<String>) -> Self {
        Self {
            class: OsErrorClass::from_errno(errno),
            errno: Some(errno),
            winerror: None,
            strerror: Some(strerror.into()),
            filename,
            errno_none_with_message: false,
        }
    }

    /// `OSError(None, message)` → `[Errno None] message`.
    #[must_use]
    pub fn errno_none(class: OsErrorClass, message: impl Into<String>) -> Self {
        Self {
            class,
            errno: None,
            winerror: None,
            strerror: Some(message.into()),
            filename: None,
            errno_none_with_message: true,
        }
    }

    /// Python's view of an OS-level failure of a Win32/socket call, built from the Rust
    /// `io::Error` (`PyException::from_io(err, filename, OsApi::Win32)`).
    ///
    /// Windows: `[WinError N] <FormatMessage text, trailing dots/whitespace removed>`,
    /// `errno` from `winerror_to_errno`. POSIX: `[Errno N] <strerror>`. Errors without an
    /// OS code keep Rust's message as the single argument (UNVERIFIED text).
    #[must_use]
    pub fn from_io(err: &std::io::Error, filename: Option<&str>) -> Self {
        Self::from_shared(&PyException::from_io(err, filename, OsApi::Win32))
    }

    /// Python `open(path)` failure (C runtime): `[Errno 2] No such file or directory:
    /// 'path'`, no `WinError`, on every platform
    /// (`PyException::from_io(err, Some(filename), OsApi::Crt)`).
    #[must_use]
    pub fn from_io_open(err: &std::io::Error, filename: &str) -> Self {
        Self::from_shared(&PyException::from_io(err, Some(filename), OsApi::Crt))
    }

    /// [`PyException::from_io`]'s result as a `PyOsError` (its class is always in
    /// [`OsErrorClass`]).
    fn from_shared(exc: &PyException) -> Self {
        Self::try_from(exc).unwrap_or_else(|()| Self::message(OsErrorClass::OSError, exc.message.clone()))
    }

    /// `isinstance(exc, socket.timeout)` (`TimeoutError` since 3.10).
    #[must_use]
    pub fn is_timeout(&self) -> bool {
        self.class == OsErrorClass::TimeoutError
    }

    /// The `OSError` attributes.
    #[must_use]
    pub fn args(&self) -> OsErrorArgs {
        OsErrorArgs {
            errno: self.errno,
            winerror: self.winerror,
            strerror: self.strerror.clone(),
            filename: self.filename.clone(),
            errno_none_with_message: self.errno_none_with_message,
        }
    }
}

impl fmt::Display for PyOsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&os_error_str(
            self.errno,
            self.winerror,
            self.strerror.as_deref(),
            self.filename.as_deref(),
            self.errno_none_with_message,
        ))
    }
}

impl std::error::Error for PyOsError {}

impl From<&PyOsError> for PyException {
    fn from(e: &PyOsError) -> Self {
        Self { os_error: Some(Box::new(e.args())), ..Self::new(e.class.module(), e.class.name(), e.to_string()) }
    }
}

impl From<PyOsError> for PyException {
    fn from(e: PyOsError) -> Self {
        Self::from(&e)
    }
}

impl ToPyException for PyOsError {
    fn to_py_exception(&self) -> PyException {
        PyException::from(self)
    }
}

/// An `OSError` [`PyException`] as a `PyOsError`: the attributes when it carries them,
/// else the single-argument form (same `str()`). `Err` when the class is not an
/// [`OsErrorClass`].
impl TryFrom<&PyException> for PyOsError {
    type Error = ();

    fn try_from(exc: &PyException) -> Result<Self, ()> {
        let class = OsErrorClass::from_python_name(&exc.module, &exc.qualname).ok_or(())?;
        Ok(match &exc.os_error {
            Some(a) => Self {
                class,
                errno: a.errno,
                winerror: a.winerror,
                strerror: a.strerror.clone(),
                filename: a.filename.clone(),
                errno_none_with_message: a.errno_none_with_message,
            },
            None => Self::message(class, exc.message.clone()),
        })
    }
}

/// Address text Python prints in `<object at 0x...>` reprs (decision D4); see
/// `cpact_pyshim::py_sys::format_address`.
#[must_use]
pub fn py_address(addr: usize) -> String {
    cpact_pyshim::py_sys::format_address(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_matches_cpython_forms() {
        let e = PyOsError::errno(2, "No such file or directory", Some("x.txt".into()));
        assert_eq!(e.to_string(), "[Errno 2] No such file or directory: 'x.txt'");
        assert_eq!(e.class, OsErrorClass::FileNotFoundError);
        let e = PyOsError::message(OsErrorClass::OSError, "Socket is closed");
        assert_eq!(e.to_string(), "Socket is closed");
        let e = PyOsError::errno_none(OsErrorClass::OSError, "Unable to connect to port 22 on 10.0.0.1");
        assert_eq!(e.to_string(), "[Errno None] Unable to connect to port 22 on 10.0.0.1");
        let back = PyOsError::try_from(&PyException::from(&e)).unwrap();
        assert_eq!(back, e);
    }

    #[cfg(windows)]
    #[test]
    fn windows_error_text_strips_trailing_period() {
        let io = std::io::Error::from_raw_os_error(2);
        let e = PyOsError::from_io(&io, None);
        assert_eq!(e.to_string(), "[WinError 2] The system cannot find the file specified");
        assert_eq!(e.errno, Some(2));
        assert_eq!(e.class, OsErrorClass::FileNotFoundError);
        let e = PyOsError::from_io(&io, Some("nope"));
        assert_eq!(e.to_string(), "[WinError 2] The system cannot find the file specified: 'nope'");
    }

    #[cfg(unix)]
    #[test]
    fn posix_error_text() {
        let io = std::io::Error::from_raw_os_error(2);
        let e = PyOsError::from_io(&io, Some("nope"));
        assert_eq!(e.to_string(), "[Errno 2] No such file or directory: 'nope'");
    }
}
