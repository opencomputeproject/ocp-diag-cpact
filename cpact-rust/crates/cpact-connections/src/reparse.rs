// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Windows reparse-tag probe behind `os.lstat` / `os.path.islink` / `os.walk`.
//!
//! Python reference: CPython v3.11.9 `Modules/posixmodule.c` (`win32_xstat_impl` with
//! `traverse == FALSE`, `attributes_from_dir`) and `Python/fileutils.c`
//! (`_Py_attribute_data_to_stat`): `os.lstat` opens the path itself with
//! `FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS` and reads
//! `FileAttributeTagInfo`; when the open fails with `ERROR_ACCESS_DENIED` or
//! `ERROR_SHARING_VIOLATION` it reads the attributes and tag from the parent directory
//! (`FindFirstFileW`, tag in `WIN32_FIND_DATAW.dwReserved0`). `st_mode` is `S_IFLNK`
//! only for `IO_REPARSE_TAG_SYMLINK`; junctions (`IO_REPARSE_TAG_MOUNT_POINT`) are not
//! links.
//!
//! The pure-logic shim (`cpact_pyshim::py_os_path`) cannot make Win32 calls (unsafe
//! policy Q7), so this boundary crate provides the probe and [`register`] installs it
//! (decision D15, as [`crate::console`]).

/// The reparse tag of `path` itself (not followed); `0` when it is not a reparse point.
///
/// # Errors
/// The OS error of opening/querying the path (`ERROR_FILE_NOT_FOUND`, ...);
/// `InvalidInput` for an embedded NUL.
pub fn reparse_tag(path: &str) -> std::io::Result<u32> {
    imp::reparse_tag(path)
}

/// Installs [`reparse_tag`] as `cpact_pyshim`'s reparse-tag probe (first registration
/// wins). Returns whether this call installed it; a no-op returning `false` off Windows.
pub fn register() -> bool {
    imp::register()
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
        ERROR_SHARING_VIOLATION, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileAttributeTagInfo, FindClose, FindFirstFileW, GetFileInformationByHandleEx, OPEN_EXISTING, WIN32_FIND_DATAW,
    };

    pub(super) fn register() -> bool {
        cpact_pyshim::py_os_path::set_reparse_tag_probe(super::reparse_tag)
    }

    /// NUL-terminated UTF-16 path; `ValueError: embedded null character` in Python.
    fn wide(path: &str) -> std::io::Result<Vec<u16>> {
        if path.contains('\0') {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "embedded null character in path"));
        }
        Ok(path.encode_utf16().chain(std::iter::once(0)).collect())
    }

    /// Closes the `CreateFileW` handle on every path out.
    struct FileHandle(HANDLE);

    impl Drop for FileHandle {
        fn drop(&mut self) {
            #[expect(unsafe_code, reason = "Win32 FFI: CloseHandle has no safe std equivalent")]
            // SAFETY: `self.0` is a valid handle returned by CreateFileW, owned solely by
            // this guard and closed exactly once (here).
            let _closed = unsafe { CloseHandle(self.0) };
        }
    }

    /// Closes the `FindFirstFileW` search handle on every path out.
    struct FindHandle(HANDLE);

    impl Drop for FindHandle {
        fn drop(&mut self) {
            #[expect(unsafe_code, reason = "Win32 FFI: FindClose has no safe std equivalent")]
            // SAFETY: `self.0` is a valid search handle returned by FindFirstFileW, owned
            // solely by this guard and closed exactly once (here).
            let _closed = unsafe { FindClose(self.0) };
        }
    }

    const fn tag_of(attributes: u32, tag: u32) -> u32 {
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 { tag } else { 0 }
    }

    pub(super) fn reparse_tag(path: &str) -> std::io::Result<u32> {
        let wpath = wide(path)?;
        #[expect(
            unsafe_code,
            reason = "Win32 FFI: CreateFileW with FILE_FLAG_OPEN_REPARSE_POINT has no safe std equivalent"
        )]
        // SAFETY: `wpath` is a NUL-terminated UTF-16 buffer alive for the call; the
        // security-attributes and template-file arguments may be null.
        let handle = unsafe {
            CreateFileW(
                wpath.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = std::io::Error::last_os_error();
            let code = err.raw_os_error().and_then(|c| u32::try_from(c).ok());
            // `win32_xstat_impl`: cannot open (paging file, no access): read the parent directory.
            if code == Some(ERROR_ACCESS_DENIED) || code == Some(ERROR_SHARING_VIOLATION) {
                return attributes_from_dir(&wpath).ok_or(err);
            }
            return Err(err);
        }
        let handle = FileHandle(handle);
        let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
        let size = u32::try_from(std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>()).unwrap_or(u32::MAX);
        #[expect(unsafe_code, reason = "Win32 FFI: GetFileInformationByHandleEx has no safe std equivalent")]
        // SAFETY: `handle.0` is an open handle (guard alive); `info` is a writable
        // FILE_ATTRIBUTE_TAG_INFO of exactly `size` bytes for the call's duration.
        let ok = unsafe { GetFileInformationByHandleEx(handle.0, FileAttributeTagInfo, (&raw mut info).cast(), size) };
        if ok == 0 {
            #[expect(unsafe_code, reason = "Win32 FFI: GetLastError has no safe std equivalent")]
            // SAFETY: GetLastError only reads the calling thread's last-error value.
            let code = unsafe { GetLastError() };
            // `win32_xstat_impl`: devices without FileAttributeTagInfo are not reparse points.
            if code == ERROR_INVALID_PARAMETER || code == ERROR_INVALID_FUNCTION || code == ERROR_NOT_SUPPORTED {
                return Ok(0);
            }
            return Err(std::io::Error::from_raw_os_error(i32::try_from(code).unwrap_or(i32::MAX)));
        }
        Ok(tag_of(info.FileAttributes, info.ReparseTag))
    }

    /// `attributes_from_dir`: the directory entry's attributes and tag; `None` when the
    /// parent directory cannot be read either (the caller reports the original error).
    fn attributes_from_dir(wpath: &[u16]) -> Option<u32> {
        let mut data = WIN32_FIND_DATAW::default();
        #[expect(unsafe_code, reason = "Win32 FFI: FindFirstFileW has no safe std equivalent")]
        // SAFETY: `wpath` is a NUL-terminated UTF-16 buffer and `data` a writable
        // WIN32_FIND_DATAW, both alive for the call's duration.
        let find = unsafe { FindFirstFileW(wpath.as_ptr(), &raw mut data) };
        if find == INVALID_HANDLE_VALUE {
            return None;
        }
        let _guard = FindHandle(find);
        Some(tag_of(data.dwFileAttributes, data.dwReserved0))
    }
}

#[cfg(not(windows))]
mod imp {
    pub(super) fn register() -> bool {
        false
    }

    pub(super) fn reparse_tag(path: &str) -> std::io::Result<u32> {
        // Python reference: CPython v3.11.9 `Modules/posixmodule.c` (`path_converter`): the
        // narrow (POSIX) path check raises `ValueError("embedded null byte")`.
        if path.contains('\0') {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "embedded null byte"));
        }
        Ok(0)
    }
}
