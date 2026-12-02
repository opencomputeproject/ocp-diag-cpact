// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `pathlib` for CPACT (CPython 3.11): `str(Path(s))` for a single string argument (the
//! parsing `pathlib` applies before the path is used or printed: `_Flavour.parse_parts`,
//! `_WindowsFlavour.splitroot` / `_PosixFlavour.splitroot`, `_format_parsed_parts`),
//! `Path.exists()`, `PurePath.name`/`.parent`, `Path.mkdir()` and `Path.touch()`.
//!
//! `score_manager.py` prints `Path` objects in its error messages
//! (`Could not parse config {path}`, `Profile config not found: {path}`), so the
//! normalised form (`/` → `\` on Windows, `.` components and repeated separators
//! dropped, trailing separator removed) is user-visible.
//!
//! Python reference: CPython v3.11.9 `Lib/pathlib.py`.

use std::path::Path;

use crate::py_exception::{OsApi, PyException, winerror_to_errno};

/// `Path(path).exists()` (CPython 3.11 `Path.exists`): `self.stat()`; an `OSError` whose
/// `errno` is ENOENT/ENOTDIR/EBADF/ELOOP or whose `winerror` is 21/123/1921
/// (`_ignore_error`) and any `ValueError` (embedded NUL) mean "does not exist"; every
/// other `OSError` propagates. `path` is `str(Path(s))` ([`path_str`]).
///
/// # Errors
/// The `OSError` of `os.stat` that `Path.exists` does not swallow.
pub fn path_exists(path: &Path) -> Result<bool, std::io::Error> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        // `os.stat` succeeds on devices that are not files on disk (`nul`, `con`; CPython
        // `win32_xstat_impl`), where Rust's metadata fails with ERROR_INVALID_FUNCTION /
        // ERROR_INVALID_PARAMETER. Without `GetFileType`, a successful open identifies them.
        Err(e) if cfg!(windows) && matches!(e.raw_os_error(), Some(1 | 87)) && std::fs::File::open(path).is_ok() => {
            Ok(true)
        }
        Err(e) => match e.raw_os_error() {
            Some(code) if ignore_error(i64::from(code)) => Ok(false),
            Some(_) => Err(e),
            // ValueError: embedded null character / unencodable path.
            None if matches!(e.kind(), std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidFilename) => {
                Ok(false)
            }
            None => Err(e),
        },
    }
}

/// `pathlib._ignore_error(e)` for the OS error `code` of a failed `stat()`.
fn ignore_error(code: i64) -> bool {
    // _IGNORED_ERRNOS = (ENOENT, ENOTDIR, EBADF, ELOOP); ELOOP is WSAELOOP on Windows.
    // _IGNORED_WINERRORS = (_WINERROR_NOT_READY, _WINERROR_INVALID_NAME,
    // _WINERROR_CANT_RESOLVE_FILENAME).
    if cfg!(windows) {
        matches!(winerror_to_errno(code), 2 | 20 | 9 | 10062) || matches!(code, 21 | 123 | 1921)
    } else {
        matches!(code, 2 | 20 | 9 | 40)
    }
}

/// `str(Path(s))` for the host's flavour (`WindowsPath` on Windows, `PosixPath` elsewhere).
#[must_use]
pub fn path_str(s: &str) -> String {
    if cfg!(windows) { windows_path_str(s) } else { posix_path_str(s) }
}

/// `str(PureWindowsPath(s))`.
#[must_use]
pub fn windows_path_str(s: &str) -> String {
    if s.is_empty() {
        return ".".to_owned();
    }
    let part = s.replace('/', "\\");
    let (drv, root, rel) = windows_splitroot(&part);
    format_parts(&drv, root, &rel, '\\')
}

/// `str(PurePosixPath(s))`.
#[must_use]
pub fn posix_path_str(s: &str) -> String {
    if s.is_empty() {
        return ".".to_owned();
    }
    let (root, rel) = match s.strip_prefix('/') {
        Some(_) => {
            let stripped = s.trim_start_matches('/');
            let leading = s.len().saturating_sub(stripped.len());
            (if leading == 2 { "//" } else { "/" }, stripped)
        }
        None => ("", s),
    };
    format_parts("", root, rel, '/')
}

/// `_format_parsed_parts(drv, root, parts) or '.'`, with `parts` from `parse_parts`
/// (empty and `.` components dropped).
fn format_parts(drv: &str, root: &str, rel: &str, sep: char) -> String {
    let parts: Vec<&str> = rel.split(sep).filter(|x| !x.is_empty() && *x != ".").collect();
    let mut sep_buf = [0_u8; 4];
    let joined = parts.join(sep.encode_utf8(&mut sep_buf));
    let out = format!("{drv}{root}{joined}");
    if out.is_empty() { ".".to_owned() } else { out }
}

/// `_WindowsFlavour.splitroot(part)` → `(drv, root, rel)`; `part` uses `\` only.
fn windows_splitroot(part: &str) -> (String, &'static str, String) {
    const SEP: u8 = b'\\';
    let (prefix, part) = if part.as_bytes().starts_with(b"\\\\") { split_extended_path(part) } else { (String::new(), part.to_owned()) };
    let bytes = part.as_bytes();
    let (first, second, third) = (bytes.first().copied(), bytes.get(1).copied(), bytes.get(2).copied());
    if first == Some(SEP) && second == Some(SEP) && third != Some(SEP) {
        // UNC path: \\machine\mountpoint\directory\etc\...
        if let Some(index) = find_sep(&part, 2) {
            let index2 = find_sep(&part, index.saturating_add(1));
            if index2 != Some(index.saturating_add(1)) {
                let index2 = index2.unwrap_or(part.len());
                let drv = if prefix.is_empty() {
                    part.get(..index2).unwrap_or_default().to_owned()
                } else {
                    format!("{prefix}{}", part.get(1..index2).unwrap_or_default())
                };
                let rel = part.get(index2.saturating_add(1)..).unwrap_or_default().to_owned();
                return (drv, "\\", rel);
            }
        }
    }
    let mut drv = String::new();
    let mut rest: &str = &part;
    if second == Some(b':') && first.is_some_and(|c| c.is_ascii_alphabetic()) {
        drv = part.get(..2).unwrap_or_default().to_owned();
        rest = part.get(2..).unwrap_or_default();
    }
    let (root, rel) = if rest.starts_with('\\') { ("\\", rest.trim_start_matches('\\')) } else { ("", rest) };
    (format!("{prefix}{drv}"), root, rel.to_owned())
}

/// `part.find('\\', start)`; positions are byte offsets of ASCII separators.
fn find_sep(part: &str, start: usize) -> Option<usize> {
    part.get(start..)?.find('\\').and_then(|i| i.checked_add(start))
}

/// `_WindowsFlavour._split_extended_path`: `\\?\` (and `\\?\UNC\`) prefixes.
fn split_extended_path(s: &str) -> (String, String) {
    match s.strip_prefix("\\\\?\\") {
        Some(rest) => match rest.strip_prefix("UNC\\") {
            Some(unc) => ("\\\\?\\UNC".to_owned(), format!("\\{unc}")),
            None => ("\\\\?\\".to_owned(), rest.to_owned()),
        },
        None => (String::new(), s.to_owned()),
    }
}

/// `PurePath(s).name` for the host's flavour: the last component after `pathlib`'s
/// parsing (`""` for a drive, a root or `.`).
#[must_use]
pub fn name(s: &str) -> String {
    let parsed = path_str(s);
    let rest = if cfg!(windows) { crate::py_os_path::nt::splitdrive(&parsed).1 } else { parsed };
    let last = if cfg!(windows) {
        rest.rsplit(['\\', '/']).next().unwrap_or("")
    } else {
        rest.rsplit('/').next().unwrap_or("")
    };
    if last == "." { String::new() } else { last.to_owned() }
}

/// `str(Path(p).parent)` for `p` already in `str(Path)` form ([`path_str`]).
#[must_use]
pub fn parent(p: &str) -> String {
    let (head, tail) = crate::py_os_path::split(p);
    if tail.is_empty() {
        // Only an anchor (drive and/or root): its own parent.
        return p.to_owned();
    }
    if head.is_empty() { ".".to_owned() } else { path_str(&head) }
}

/// `Path(p).mkdir(parents=parents, exist_ok=exist_ok)` (mode `0o777`) for `p` in
/// `str(Path)` form.
///
/// # Errors
/// The `OSError`/`ValueError` of `os.mkdir`, chained as CPython chains them (the
/// `FileNotFoundError` of the first attempt is the context of a failure creating a
/// parent).
pub fn mkdir(p: &str, parents: bool, exist_ok: bool) -> Result<(), PyException> {
    match crate::py_os::mkdir(p) {
        Ok(()) => Ok(()),
        Err(e) if e.is("FileNotFoundError") => {
            let parent = parent(p);
            if !parents || parent == p {
                return Err(e);
            }
            mkdir(&parent, true, true).map_err(|inner| inner.with_context(e.clone()))?;
            mkdir(p, false, exist_ok).map_err(|inner| inner.with_context(e))
        }
        Err(e) if e.is_os_error() => {
            // Cannot rely on checking for EEXIST, since the operating system could give
            // priority to other errors like EACCES or EROFS
            if !exist_ok || !crate::py_os_path::isdir(p) {
                return Err(e);
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// `Path(p).touch()` (mode `0o666`, `exist_ok=True`) for `p` in `str(Path)` form.
///
/// # Errors
/// `ValueError` for an embedded NUL; the `OSError` of `os.open` (C runtime).
pub fn touch(p: &str) -> Result<(), PyException> {
    // First try to bump modification time; an OSError falls through to os.open.
    match crate::py_os::utime_now(p) {
        Ok(()) => return Ok(()),
        Err(e) if e.is_os_error() => {}
        Err(e) => return Err(e),
    }
    // fd = os.open(self, os.O_CREAT | os.O_WRONLY, mode); os.close(fd)
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(p)
        .map(drop)
        .map_err(|e| PyException::from_io(&e, Some(p), OsApi::Crt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_path_name() {
        assert_eq!(name("dir/x.yaml"), "x.yaml");
        assert_eq!(name("dir/c.json/"), "c.json");
        assert_eq!(name(""), "");
        assert_eq!(name("."), "");
        assert_eq!(name(".."), "..");
        if cfg!(windows) {
            assert_eq!(name("C:"), "");
            assert_eq!(name("C:\\"), "");
            assert_eq!(name("dir\\x.yaml"), "x.yaml");
        }
    }

    #[test]
    fn pure_path_parent() {
        if cfg!(windows) {
            assert_eq!(parent("a\\b.json"), "a");
            assert_eq!(parent("b.json"), ".");
            assert_eq!(parent("."), ".");
            assert_eq!(parent("C:\\"), "C:\\");
            assert_eq!(parent("C:\\x"), "C:\\");
        }
    }

    /// `(input, str(PureWindowsPath(input)), str(PurePosixPath(input)))` from the oracle.
    const CASES: &[(&str, &str, &str)] = &[
        ("", ".", "."),
        (".", ".", "."),
        ("a/b", "a\\b", "a/b"),
        ("a//b/", "a\\b", "a/b"),
        ("./a/./b/..", "a\\b\\..", "a/b/.."),
        ("C:", "C:", "C:"),
        ("C:a", "C:a", "C:a"),
        ("C:/a", "C:\\a", "C:/a"),
        ("c:\\a\\", "c:\\a", "c:\\a\\"),
        ("\\\\server\\share\\x", "\\\\server\\share\\x", "\\\\server\\share\\x"),
        ("//server/share", "\\\\server\\share\\", "//server/share"),
        ("//server", "\\server", "//server"),
        ("\\\\?\\C:\\x", "\\\\?\\C:\\x", "\\\\?\\C:\\x"),
        ("\\\\?\\UNC\\s\\sh\\x", "\\\\?\\UNC\\s\\sh\\x", "\\\\?\\UNC\\s\\sh\\x"),
        ("/a", "\\a", "/a"),
        ("//a", "\\a", "//a"),
        ("///a", "\\a", "/a"),
        ("a/.", "a", "a"),
        ("C:/", "C:\\", "C:"),
        (".\\x", "x", ".\\x"),
        ("\\\\server\\\\x", "\\server\\x", "\\\\server\\\\x"),
        ("C:a/./b", "C:a\\b", "C:a/b"),
    ];

    #[test]
    fn matches_oracle() {
        for (input, win, posix) in CASES {
            assert_eq!(windows_path_str(input), *win, "windows {input:?}");
            assert_eq!(posix_path_str(input), *posix, "posix {input:?}");
        }
    }
}
