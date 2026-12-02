// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 `shutil` as CPACT uses it: `copy2`, `copyfile`, `copystat` and
//! `rmtree(path, ignore_errors=True)`, with the exceptions CPython raises.
//!
//! Moved here from `cpact_connections::logic::local_connection` (consolidation pass 3).
//!
//! Python reference: CPython v3.11.9 `Lib/shutil.py` (`_samefile`, `copyfile`,
//! `copystat`, `copy2`, `rmtree`, `_rmtree_unsafe`, `_rmtree_islink`, `_rmtree_isdir`).
//! Not reproduced: Linux extended attributes in `copystat` (`_copyxattr`; UNVERIFIED) and
//! `os.path.samefile`'s `st_dev`/`st_ino` comparison on Windows (canonical paths are
//! compared instead; hard links under two names are UNVERIFIED).

use std::fs::File;

use crate::py_exception::{OsApi, PyException, ToPyException as _};
use crate::py_fmt::str_repr;
use crate::py_os;
use crate::py_os_path;

/// `shutil._samefile(src, dst)`: `os.path.samefile(src, dst)`, `False` when either
/// `stat` fails.
#[must_use]
pub fn samefile(src: &str, dst: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        match (std::fs::metadata(src), std::fs::metadata(dst)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            // CATCH-ALL: `except OSError: return False`.
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (std::fs::canonicalize(src), std::fs::canonicalize(dst)) {
            (Ok(a), Ok(b)) => a == b,
            // CATCH-ALL: `except OSError: return False`.
            _ => false,
        }
    }
}

/// `stat.S_ISFIFO(os.stat(path).st_mode)` (`False` when `stat` fails; never on Windows).
fn is_fifo(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        std::fs::metadata(path).is_ok_and(|m| m.file_type().is_fifo())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// `shutil.copyfile(src, dst)`: copies the contents; returns `dst`.
///
/// # Errors
/// `shutil.SameFileError`, `shutil.SpecialFileError`, the `OSError` of `open()` (C
/// runtime, with the file name) or of the copy, and `FileNotFoundError("Directory does
/// not exist: ...")` from an `IsADirectoryError` (issue 43219).
pub fn copyfile(src: &str, dst: &str) -> Result<String, PyException> {
    if samefile(src, dst) {
        return Err(PyException::new(
            "shutil",
            "SameFileError",
            format!("{} and {} are the same file", str_repr(src), str_repr(dst)),
        ));
    }
    for name in [src, dst] {
        // XXX What about other special files? (sockets, devices...)
        if is_fifo(name) {
            return Err(PyException::new("shutil", "SpecialFileError", format!("`{name}` is a named pipe")));
        }
    }
    // `open(src, "rb")`: on POSIX `FileIO` rejects a directory with `IsADirectoryError`
    // naming it (Linux oracle: `[Errno 21] Is a directory: '<src>'`).
    let mut fsrc = crate::py_io::open_read(src).map_err(|e| e.to_py_exception())?;
    let mut fdst = match File::create(dst) {
        Ok(f) => f,
        Err(e) => {
            let exc = PyException::from_io(&e, Some(dst), OsApi::Crt);
            // Issue 43219, raise a less confusing exception
            if exc.qualname == "IsADirectoryError" && !py_os_path::exists(dst) {
                return Err(
                    PyException::builtin("FileNotFoundError", format!("Directory does not exist: {dst}")).with_cause(exc)
                );
            }
            return Err(exc);
        }
    };
    std::io::copy(&mut fsrc, &mut fdst).map_err(|e| PyException::from_io(&e, None, OsApi::Crt))?;
    Ok(dst.to_owned())
}

/// `shutil.copystat(src, dst)`: `os.utime(dst, ns=(atime, mtime))` then
/// `os.chmod(dst, S_IMODE(mode))`.
///
/// # Errors
/// The `OSError` of `os.stat(src)`, `os.utime(dst)` or `os.chmod(dst)` (Win32 form).
pub fn copystat(src: &str, dst: &str) -> Result<(), PyException> {
    let st = std::fs::metadata(src).map_err(|e| PyException::from_io(&e, Some(src), OsApi::Win32))?;
    let utime_err = |e: &std::io::Error| PyException::from_io(e, Some(dst), OsApi::Win32);
    let atime = st.accessed().map_err(|e| utime_err(&e))?;
    let mtime = st.modified().map_err(|e| utime_err(&e))?;
    py_os::utime(dst, atime, mtime)?;
    py_os::chmod(dst, st.permissions())
}

/// `shutil.copy2(src, dst)`: contents and metadata; returns the destination path
/// (`dst/basename(src)` when `dst` is a directory).
///
/// # Errors
/// [`copyfile`]'s and [`copystat`]'s errors.
pub fn copy2(src: &str, dst: &str) -> Result<String, PyException> {
    let dst = if py_os_path::isdir(dst) { py_os_path::join(dst, &[&py_os_path::basename(src)]) } else { dst.to_owned() };
    copyfile(src, &dst)?;
    copystat(src, &dst)?;
    Ok(dst)
}

/// `_rmtree_islink(path)`: a symbolic link (or, on Windows, a junction).
fn rmtree_islink(m: &std::fs::Metadata) -> bool {
    // Rust's `is_symlink` on Windows covers name-surrogate reparse points (symlinks and
    // mount points/junctions), which is what `_rmtree_islink` tests.
    m.file_type().is_symlink()
}

/// `os.unlink(path)`: on Windows a directory symlink/junction is removed with
/// `RemoveDirectoryW` (CPython's `Py_DeleteFileW`).
fn unlink(path: &std::path::Path, m: &std::fs::Metadata) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if m.file_type().is_symlink() && m.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return std::fs::remove_dir(path);
        }
    }
    #[cfg(not(windows))]
    let _ = m;
    std::fs::remove_file(path)
}

/// `_rmtree_unsafe(path, onerror)` with an `onerror` that ignores everything.
fn rmtree_unsafe(path: &std::path::Path) {
    let entries: Vec<std::fs::DirEntry> = match std::fs::read_dir(path) {
        Ok(it) => it.filter_map(Result::ok).collect(),
        // CATCH-ALL: `onerror(os.scandir, ...)`; `entries = []`.
        Err(_) => Vec::new(),
    };
    for entry in entries {
        let fullname = entry.path();
        let Ok(m) = std::fs::symlink_metadata(&fullname) else {
            // `_rmtree_isdir` → False on a failed stat; `os.unlink` fails too: ignored.
            continue;
        };
        if m.is_dir() && !rmtree_islink(&m) {
            rmtree_unsafe(&fullname);
        } else {
            // `except OSError: onerror(os.unlink, ...)`: ignored.
            let _ = unlink(&fullname, &m);
        }
    }
    // `except OSError: onerror(os.rmdir, ...)`: ignored.
    let _ = std::fs::remove_dir(path);
}

/// `shutil.rmtree(path, ignore_errors=True)`: removes the tree as far as possible; a
/// symbolic link (or junction) at `path` is left alone, as is every entry that cannot be
/// removed (read-only files on Windows, open files).
pub fn rmtree_ignore_errors(path: &str) {
    if path.contains('\0') {
        // CPython 3.11's `os.lstat` raises `ValueError` here, which is not an `OSError`
        // and propagates; unreachable for CPACT (the only caller passes a `mkdtemp` path).
        return;
    }
    let p = std::path::Path::new(path);
    // `_rmtree_islink(path)` → `onerror(os.path.islink, ...)` and return.
    if std::fs::symlink_metadata(p).is_ok_and(|m| rmtree_islink(&m)) {
        return;
    }
    rmtree_unsafe(p);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy2_copyfile_rmtree() {
        let root = crate::py_tempfile::mkdtemp("cpact-pyshim-shutil-", None).unwrap();
        let src = py_os_path::join(&root, &["a.txt"]);
        std::fs::write(&src, b"hello").unwrap();
        let sub = py_os_path::join(&root, &["sub"]);
        crate::py_os::mkdir(&sub).unwrap();
        let got = copy2(&src, &sub).unwrap();
        assert_eq!(got, py_os_path::join(&sub, &["a.txt"]));
        assert_eq!(std::fs::read(&got).unwrap(), b"hello");
        let e = copyfile(&src, &src).unwrap_err();
        assert_eq!(e.qualified_name(), "shutil.SameFileError");
        assert_eq!(e.message, format!("{} and {} are the same file", str_repr(&src), str_repr(&src)));
        let missing = py_os_path::join(&root, &["missing.txt"]);
        let e = copy2(&missing, &sub).unwrap_err();
        assert_eq!(e.final_line(), format!("FileNotFoundError: [Errno 2] No such file or directory: {}", str_repr(&missing)));
        rmtree_ignore_errors(&root);
        assert!(!py_os_path::exists(&root));
        rmtree_ignore_errors(&root);
    }
}
