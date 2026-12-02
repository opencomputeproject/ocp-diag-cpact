// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 `os` file-system calls as CPACT uses them, with the exceptions CPython
//! raises (`OSError` text through [`PyException::from_io`] with the API CPython calls:
//! Win32 for `os.mkdir`/`os.listdir`/`os.replace`/`os.utime`/`os.chmod`).
//!
//! Moved here from `cpact_results::result_builder::atomic`, `cpact_utils::logger_utils`
//! and `cpact_schema::pycompat` (consolidation pass 2). `os.path.exists`/`isdir` are in
//! [`crate::py_os_path`]; `Path.mkdir`/`Path.touch` in [`crate::py_pathlib`];
//! `tempfile` in [`crate::py_tempfile`]; `shutil` in [`crate::py_shutil`].
//!
//! Python reference: CPython v3.11.9 `Lib/os.py` (`makedirs`), `Modules/posixmodule.c`
//! (`os_mkdir_impl`, `os_listdir_impl`, `internal_rename`, `os_utime_impl`,
//! `os_chmod_impl`).

use crate::py_exception::{OsApi, PyException};
use crate::py_os_path;

/// The `ValueError` `os` functions raise for a `str` path with an embedded NUL
/// (`path_converter`): Windows converts to a wide string and names the function
/// (`"mkdir: embedded null character in path"`); POSIX encodes with
/// `PyUnicode_FSConverter` (`"embedded null byte"`). Python reference: CPython v3.11.9
/// `Modules/posixmodule.c` (`path_converter`), `Objects/unicodeobject.c`
/// (`PyUnicode_FSConverter`).
#[must_use]
pub fn embedded_null_error(func: &str) -> PyException {
    if cfg!(windows) {
        PyException::builtin("ValueError", format!("{func}: embedded null character in path"))
    } else {
        PyException::builtin("ValueError", "embedded null byte")
    }
}

/// `os.mkdir(path)` (`CreateDirectoryW` on Windows: `[WinError N]` text).
///
/// # Errors
/// `ValueError` for an embedded NUL; the `OSError` of the call.
pub fn mkdir(path: &str) -> Result<(), PyException> {
    if path.contains('\0') {
        return Err(embedded_null_error("mkdir"));
    }
    std::fs::create_dir(path).map_err(|e| PyException::from_io(&e, Some(path), OsApi::Win32))
}

/// `os.makedirs(name, exist_ok=exist_ok)` (CPython 3.11 `Lib/os.py`).
///
/// # Errors
/// The `OSError` (or `ValueError`) of the first `os.mkdir` that fails, unless `exist_ok`
/// and the directory exists.
pub fn makedirs(name: &str, exist_ok: bool) -> Result<(), PyException> {
    let (mut head, mut tail) = py_os_path::split(name);
    if tail.is_empty() {
        (head, tail) = py_os_path::split(&head);
    }
    if !head.is_empty() && !tail.is_empty() && !py_os_path::exists(&head) {
        match makedirs(&head, exist_ok) {
            // Defeats race condition when another thread created the path
            Err(e) if e.is("FileExistsError") => {}
            Err(e) => return Err(e),
            Ok(()) => {}
        }
        if tail == "." {
            // xxx/newdir/. exists if xxx/newdir exists
            return Ok(());
        }
    }
    match mkdir(name) {
        Ok(()) => Ok(()),
        // Cannot rely on checking for EEXIST, since the operating system could give
        // priority to other errors like EACCES or EROFS
        Err(e) if e.is_os_error() && exist_ok && py_os_path::isdir(name) => Ok(()),
        Err(e) => Err(e),
    }
}

/// `os.listdir(path)` (Win32 `FindFirstFileW` order on Windows, as CPython).
///
/// # Errors
/// The `OSError` CPython raises (`[WinError 3] ...: 'path'` on Windows).
pub fn listdir(path: &str) -> Result<Vec<String>, PyException> {
    let entries = std::fs::read_dir(path).map_err(|e| PyException::from_io(&e, Some(path), OsApi::Win32))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| PyException::from_io(&e, Some(path), OsApi::Win32))?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

/// `os.replace(src, dst)` (`MoveFileExW(MOVEFILE_REPLACE_EXISTING)` on Windows).
///
/// # Errors
/// The `OSError` CPython raises: `...: 'src' -> 'dst'`.
pub fn replace(src: &str, dst: &str) -> Result<(), PyException> {
    // OSError(errno, strerror, src, winerror, dst)
    std::fs::rename(src, dst).map_err(|e| PyException::from_io2(&e, src, dst, OsApi::Win32))
}

/// `os.utime(path, None)`: access and modification times set to now.
///
/// # Errors
/// `ValueError` for an embedded NUL; the `OSError` of the call.
pub fn utime_now(path: &str) -> Result<(), PyException> {
    let now = std::time::SystemTime::now();
    utime(path, now, now)
}

/// `os.utime(path, ns=(atime, mtime))`.
///
/// # Errors
/// `ValueError` for an embedded NUL; the `OSError` of the call (Win32 form).
pub fn utime(path: &str, atime: std::time::SystemTime, mtime: std::time::SystemTime) -> Result<(), PyException> {
    if path.contains('\0') {
        return Err(embedded_null_error("utime"));
    }
    utime_io(path, atime, mtime).map_err(|e| PyException::from_io(&e, Some(path), OsApi::Win32))
}

/// `os.chmod(path, mode)` with the mode bits of `permissions` (on Windows only the
/// read-only attribute, as CPython's `os.chmod` sets it from `S_IWRITE`).
///
/// # Errors
/// `ValueError` for an embedded NUL; the `OSError` of the call (Win32 form).
pub fn chmod(path: &str, permissions: std::fs::Permissions) -> Result<(), PyException> {
    if path.contains('\0') {
        return Err(embedded_null_error("chmod"));
    }
    std::fs::set_permissions(path, permissions).map_err(|e| PyException::from_io(&e, Some(path), OsApi::Win32))
}

/// One `(dirpath, dirnames, filenames)` triple of `os.walk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkEntry {
    pub dirpath: String,
    pub dirnames: Vec<String>,
    pub filenames: Vec<String>,
}

/// `os.walk(top)` (top-down, `onerror=None`, `followlinks=False`), lazily: each `next()`
/// lists one directory, as CPython 3.11's recursive generator does when the caller
/// iterates. Errors listing a directory (`scandir`) or reading an entry end that
/// directory's listing silently (`onerror` is `None`); an `entry.is_dir()` failure
/// classifies the entry as a file. `entry.is_dir()` follows symlinks; a symlinked
/// directory is listed in `dirnames` but not descended into (`os.path.islink`).
///
/// Python reference: CPython v3.11.9 `Lib/os.py` (`walk`, `_walk`).
///
/// Windows: as in CPython 3.11, a directory junction (mount point) is a directory, not
/// a link (`DirEntry.is_symlink()` and `os.path.islink` are true only for
/// `IO_REPARSE_TAG_SYMLINK`), so the walk descends into junctions, including broken
/// ones (listed in `dirnames`, then silently not listed). See
/// [`py_os_path::islink`] for how true symlinks are told apart.
#[derive(Debug)]
pub struct Walk {
    /// Directories still to visit, the next one last (generator recursion order), with
    /// whether `os.path.islink` must be checked first (every directory but `top`).
    stack: Vec<(String, bool)>,
}

/// `os.walk(top)`.
#[must_use]
pub fn walk(top: &str) -> Walk {
    Walk { stack: vec![(top.to_owned(), false)] }
}

impl Walk {
    /// `_walk(top)`'s listing of one directory; `None` when `scandir(top)` fails (the
    /// generator returns without yielding).
    fn list(top: &str) -> Option<WalkEntry> {
        if top.contains('\0') {
            // scandir raises ValueError (not OSError) for an embedded NUL; os.walk lets
            // it propagate in CPython. Unreachable for paths CPACT builds; treated as an
            // unreadable directory here.
            return None;
        }
        let it = std::fs::read_dir(top).ok()?;
        let mut dirs = Vec::new();
        let mut nondirs = Vec::new();
        for entry in it {
            // except OSError: onerror is None -> return (the directory is not yielded)
            let Ok(entry) = entry else { return None };
            let name = entry.file_name().to_string_lossy().into_owned();
            // DirEntry.is_dir(): a link (S_IFLNK) is followed with os.stat; anything else
            // (incl. a Windows junction) uses its own attributes.
            let is_dir = match entry.file_type() {
                Ok(ft) if ft.is_symlink() => {
                    let path = entry.path();
                    let path = path.to_string_lossy();
                    if py_os_path::lstat_is_link(&path, ft) {
                        std::fs::metadata(&*path).is_ok_and(|m| m.is_dir())
                    } else {
                        reparse_dir_attribute(ft)
                    }
                }
                Ok(ft) => ft.is_dir(),
                Err(_) => false,
            };
            if is_dir {
                dirs.push(name);
            } else {
                nondirs.push(name);
            }
        }
        Some(WalkEntry { dirpath: top.to_owned(), dirnames: dirs, filenames: nondirs })
    }
}

/// `S_ISDIR` of a non-link reparse point's own `lstat` mode: its directory attribute
/// (Windows `_Py_attribute_data_to_stat`; `is_symlink_dir` is "name surrogate and
/// directory attribute").
#[cfg(windows)]
fn reparse_dir_attribute(ft: std::fs::FileType) -> bool {
    use std::os::windows::fs::FileTypeExt as _;
    ft.is_symlink_dir()
}

/// POSIX has no non-link reparse points (`lstat_is_link` is `is_symlink`).
#[cfg(not(windows))]
fn reparse_dir_attribute(_ft: std::fs::FileType) -> bool {
    false
}

impl Iterator for Walk {
    type Item = WalkEntry;

    fn next(&mut self) -> Option<WalkEntry> {
        while let Some((top, check_link)) = self.stack.pop() {
            // if followlinks or not islink(new_path): yield from _walk(new_path)
            if check_link && py_os_path::islink(&top) {
                continue;
            }
            let Some(entry) = Self::list(&top) else { continue };
            for dirname in entry.dirnames.iter().rev() {
                self.stack.push((py_os_path::join(&top, &[dirname.as_str()]), true));
            }
            return Some(entry);
        }
        None
    }
}

#[cfg(windows)]
fn utime_io(path: &str, atime: std::time::SystemTime, mtime: std::time::SystemTime) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;
    // CPython `os_utime_impl`: CreateFileW(FILE_WRITE_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS).
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    f.set_times(std::fs::FileTimes::new().set_accessed(atime).set_modified(mtime))
}

#[cfg(not(windows))]
fn utime_io(path: &str, atime: std::time::SystemTime, mtime: std::time::SystemTime) -> std::io::Result<()> {
    let f = std::fs::File::open(path)?;
    f.set_times(std::fs::FileTimes::new().set_accessed(atime).set_modified(mtime))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makedirs_mkstemp_replace() {
        let dir = std::env::temp_dir().join(format!("cpact-pyshim-py-os-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let deep = dir.join("a").join("b");
        let deep = deep.to_string_lossy().into_owned();
        makedirs(&deep, true).unwrap();
        makedirs(&deep, true).unwrap();
        assert!(makedirs(&deep, false).unwrap_err().is("FileExistsError"));
        let nul = if cfg!(windows) { "mkdir: embedded null character in path" } else { "embedded null byte" };
        assert_eq!(mkdir("a\0b").unwrap_err().message, nul);
        let (file, path) = crate::py_tempfile::mkstemp(".tmp_", &deep).unwrap();
        drop(file);
        assert!(py_os_path::basename(&path).starts_with(".tmp_"));
        let target = py_os_path::join(&deep, &["t.txt"]);
        replace(&path, &target).unwrap();
        assert_eq!(listdir(&deep).unwrap(), ["t.txt"]);
        let missing = py_os_path::join(&deep, &["missing"]);
        let err = replace(&missing, &target).unwrap_err();
        assert!(err.message.ends_with(&format!(
            ": {} -> {}",
            crate::py_fmt::str_repr(&missing),
            crate::py_fmt::str_repr(&target)
        )));
        if cfg!(windows) {
            assert!(err.message.starts_with("[WinError 2] "));
        }
        utime_now(&target).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_is_top_down_in_listing_order() {
        let dir = std::env::temp_dir().join(format!("cpact-pyshim-py-os-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let top = dir.to_string_lossy().into_owned();
        for d in ["a/x", "b"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        for f in ["f1", "a/f2", "a/x/f3", "b/f4"] {
            std::fs::write(dir.join(f), "").unwrap();
        }
        let got: Vec<(String, Vec<String>, Vec<String>)> =
            walk(&top).map(|e| (e.dirpath, e.dirnames, e.filenames)).collect();
        let j = |p: &str, more: &[&str]| py_os_path::join(p, more);
        // Directory listing order (NTFS: sorted; ext4: hash order) decides the visit order.
        let a = (j(&top, &["a"]), vec!["x".to_owned()], vec!["f2".to_owned()]);
        let ax = (j(&j(&top, &["a"]), &["x"]), vec![], vec!["f3".to_owned()]);
        let b = (j(&top, &["b"]), vec![], vec!["f4".to_owned()]);
        let a_first = got.first().is_some_and(|(_, d, _)| d.first().map(String::as_str) == Some("a"));
        let (first, rest) = if a_first { (vec!["a", "b"], vec![a, ax, b]) } else { (vec!["b", "a"], vec![b, a, ax]) };
        let mut want = vec![(top.clone(), first.into_iter().map(str::to_owned).collect(), vec!["f1".to_owned()])];
        want.extend(rest);
        assert!(a_first || !cfg!(windows));
        assert_eq!(got, want);
        assert_eq!(walk(&j(&top, &["missing"])).count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
