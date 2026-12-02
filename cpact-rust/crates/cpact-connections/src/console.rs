// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `os.get_terminal_size(fd)` (the OS probe behind `shutil.get_terminal_size`, which
//! argparse's `HelpFormatter` uses for its width).
//!
//! Python reference: CPython v3.11.9 `Modules/posixmodule.c` (`os_get_terminal_size_impl`):
//! on Windows `GetStdHandle(STD_INPUT/OUTPUT/ERROR_HANDLE)` for fd 0/1/2 (any other fd is
//! `ValueError("bad file descriptor")`), then `GetConsoleScreenBufferInfo`; the size is the
//! visible window (`srWindow`). On POSIX `ioctl(fd, TIOCGWINSZ)`. Failures raise `OSError`;
//! callers (`shutil.get_terminal_size`) only need to know that it failed, so the error is
//! reported as `None`.
//!
//! This is an OS boundary with no Python-visible text of its own; it lives in the boundary
//! crate because it needs `unsafe` FFI calls.

/// `os.get_terminal_size(fd)` as `(columns, lines)`; `None` where Python raises
/// (`OSError`/`ValueError`: not a console, redirected, bad descriptor).
#[must_use]
pub fn get_terminal_size(fd: i32) -> Option<(i64, i64)> {
    imp::get_terminal_size(fd)
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    pub(super) fn get_terminal_size(fd: i32) -> Option<(i64, i64)> {
        let nhandle: STD_HANDLE = match fd {
            0 => STD_INPUT_HANDLE,
            1 => STD_OUTPUT_HANDLE,
            2 => STD_ERROR_HANDLE,
            // CATCH-ALL: ValueError("bad file descriptor").
            _ => return None,
        };
        #[expect(unsafe_code, reason = "Win32 FFI: GetStdHandle has no safe std equivalent")]
        // SAFETY: GetStdHandle takes a constant selector and returns a handle value (or
        // NULL / INVALID_HANDLE_VALUE); it dereferences no caller memory.
        let handle = unsafe { GetStdHandle(nhandle) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut csbi = CONSOLE_SCREEN_BUFFER_INFO {
            dwSize: windows_sys::Win32::System::Console::COORD { X: 0, Y: 0 },
            dwCursorPosition: windows_sys::Win32::System::Console::COORD { X: 0, Y: 0 },
            wAttributes: 0,
            srWindow: windows_sys::Win32::System::Console::SMALL_RECT { Left: 0, Top: 0, Right: 0, Bottom: 0 },
            dwMaximumWindowSize: windows_sys::Win32::System::Console::COORD { X: 0, Y: 0 },
        };
        #[expect(unsafe_code, reason = "Win32 FFI: GetConsoleScreenBufferInfo has no safe std equivalent")]
        // SAFETY: `handle` is the process's standard handle (not closed by this program)
        // and `csbi` is a valid, writable CONSOLE_SCREEN_BUFFER_INFO for the call's duration.
        let ok = unsafe { GetConsoleScreenBufferInfo(handle, &raw mut csbi) };
        if ok == 0 {
            return None;
        }
        let w = csbi.srWindow;
        let columns = i64::from(w.Right).saturating_sub(i64::from(w.Left)).saturating_add(1);
        let lines = i64::from(w.Bottom).saturating_sub(i64::from(w.Top)).saturating_add(1);
        Some((columns, lines))
    }
}

#[cfg(unix)]
mod imp {
    pub(super) fn get_terminal_size(fd: i32) -> Option<(i64, i64)> {
        let mut w = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
        #[expect(unsafe_code, reason = "POSIX FFI: ioctl(TIOCGWINSZ) has no safe std equivalent")]
        // SAFETY: TIOCGWINSZ writes one `struct winsize` through the pointer, which points to
        // a valid, writable local for the call's duration; an invalid fd only makes it fail.
        let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut w) };
        if rc != 0 {
            return None;
        }
        Some((i64::from(w.ws_col), i64::from(w.ws_row)))
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    pub(super) fn get_terminal_size(_fd: i32) -> Option<(i64, i64)> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bad_descriptor() {
        if cfg!(windows) {
            assert_eq!(super::get_terminal_size(7), None);
        }
        assert_eq!(super::get_terminal_size(-1), None);
    }
}
