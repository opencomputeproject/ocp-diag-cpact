// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 `tempfile` as CPACT uses it: `gettempdir()`, `mkdtemp(prefix=...)` and
//! `mkstemp(prefix=..., dir=...)`, with the exceptions CPython raises.
//!
//! Moved here from `cpact_pyshim::py_os` (`mkstemp`) and
//! `cpact_connections::logic::local_connection` (`gettempdir`, `mkdtemp`) in
//! consolidation pass 3.
//!
//! Python reference: CPython v3.11.9 `Lib/tempfile.py` (`_RandomNameSequence`,
//! `_candidate_tempdir_list`, `_get_default_tempdir`, `gettempdir`, `_mkstemp_inner`,
//! `mkdtemp`). The random names come from a per-call `RandomState` (Python's
//! `_RandomNameSequence` uses `random.Random`): same alphabet and length, different
//! sequence (names are random in both).

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io::Write as _;
use std::sync::{Mutex, PoisonError};

use crate::py_env::{EnvSource, OsEnv};
use crate::py_exception::{OsApi, OsErrorArgs, PyException};
use crate::py_fmt::str_repr;
use crate::py_os_path;

/// `tempfile.TMP_MAX` = `os.TMP_MAX`, the C library's `TMP_MAX` (UCRT 2147483647, glibc
/// 238328). Python reference: CPython v3.11.9 Lib/tempfile.py (`TMP_MAX = _os.TMP_MAX`).
pub const TMP_MAX: u32 = if cfg!(windows) { 2_147_483_647 } else { 238_328 };
/// `tempfile._RandomNameSequence.characters`.
const NAME_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
/// `errno.EEXIST`.
const EEXIST: i64 = 17;
/// `errno.ENOENT`.
const ENOENT: i64 = 2;

/// `tempfile.tempdir` (set by the first successful [`gettempdir`]).
static TEMPDIR: Mutex<Option<String>> = Mutex::new(None);

/// One `tempfile._RandomNameSequence` name: eight characters from `[a-z0-9_]`.
fn random_name(state: &RandomState, seq: u32) -> String {
    let mut x = state.hash_one(seq);
    let n = u64::try_from(NAME_CHARS.len()).unwrap_or(1).max(1);
    let mut out = String::with_capacity(8);
    for _ in 0..8 {
        let at = usize::try_from(x.checked_rem(n).unwrap_or(0)).unwrap_or(0);
        out.push(char::from(NAME_CHARS.get(at).copied().unwrap_or(b'_')));
        x = x.checked_div(n).unwrap_or(0);
    }
    out
}

/// `os.access(dir, os.W_OK)` and `os.path.isdir(dir)` together: the Windows retry
/// condition after a `PermissionError` (an existing directory of the chosen name).
fn writable_dir(dir: &str) -> bool {
    std::fs::metadata(dir).is_ok_and(|m| m.is_dir() && !m.permissions().readonly())
}

/// `_os.open(file, _bin_openflags, 0o600)` in `tempfile._mkstemp_inner`: exclusive
/// create, read/write, permission bits `0o600` (before the umask) on POSIX. On Windows
/// the mode only controls the read-only attribute (`0o600` has `S_IWRITE`: writable).
fn mkstemp_open(file: &str) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Python reference: CPython v3.11.9 Lib/tempfile.py:257 (`_os.open(file, flags, 0o600)`).
        options.mode(0o600);
    }
    options.open(file)
}

/// `_os.mkdir(file, 0o700)` in `tempfile.mkdtemp` (`os.mkdir` text for the errors; the
/// mode is ignored on Windows, as CPython's `os.mkdir` ignores it there).
fn mkdir_0700(path: &str) -> Result<(), PyException> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        if path.contains('\0') {
            return Err(crate::py_os::embedded_null_error("mkdir"));
        }
        // Python reference: CPython v3.11.9 Lib/tempfile.py:385 (`_os.mkdir(file, 0o700)`).
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|e| PyException::from_io(&e, Some(path), OsApi::Win32))
    }
    #[cfg(not(unix))]
    {
        crate::py_os::mkdir(path)
    }
}

/// `tempfile._candidate_tempdir_list()`.
#[must_use]
pub fn candidate_tempdir_list() -> Vec<String> {
    candidate_tempdir_list_with(&OsEnv)
}

/// [`candidate_tempdir_list`] against an explicit environment.
#[must_use]
pub fn candidate_tempdir_list_with(env: &dyn EnvSource) -> Vec<String> {
    let mut dirlist = Vec::new();
    // First, try the environment.
    for envname in ["TMPDIR", "TEMP", "TMP"] {
        if let Some(dirname) = env.get(envname)
            && !dirname.is_empty()
        {
            dirlist.push(dirname);
        }
    }
    // Failing that, try OS-specific locations.
    if cfg!(windows) {
        dirlist.push(py_os_path::expanduser_with("~\\AppData\\Local\\Temp", env));
        // _os.path.expandvars(r'%SYSTEMROOT%\Temp')
        dirlist.push(match env.get("SYSTEMROOT") {
            Some(root) => format!("{root}\\Temp"),
            None => "%SYSTEMROOT%\\Temp".to_owned(),
        });
        dirlist.extend(["c:\\temp", "c:\\tmp", "\\temp", "\\tmp"].map(str::to_owned));
    } else {
        dirlist.extend(["/tmp", "/var/tmp", "/usr/tmp"].map(str::to_owned));
    }
    // As a last resort, the current directory.
    dirlist.push(py_os_path::getcwd().unwrap_or_else(|_| ".".to_owned()));
    dirlist
}

/// What the probe in `_get_default_tempdir` does after a failed attempt.
enum Probe {
    /// `except FileExistsError: pass` / Windows `PermissionError` on a writable dir.
    NextName,
    /// `break`: no point trying more names in this directory.
    NextDir,
}

/// One `_get_default_tempdir` attempt: create `filename` (`O_EXCL`), write `b'blat'`,
/// close, unlink.
fn probe(dir: &str, filename: &str) -> Result<(), Probe> {
    let attempt = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(filename)?;
        let written = f.write_all(b"blat");
        drop(f);
        let unlinked = std::fs::remove_file(filename);
        written.and(unlinked)
    })();
    match attempt {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(Probe::NextName),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && cfg!(windows) && writable_dir(dir) => {
            Err(Probe::NextName)
        }
        // CATCH-ALL: `except PermissionError: break` / `except OSError: break`.
        Err(_) => Err(Probe::NextDir),
    }
}

/// `tempfile._get_default_tempdir()`.
fn get_default_tempdir() -> Result<String, PyException> {
    default_tempdir_from(&candidate_tempdir_list())
}

/// `tempfile._get_default_tempdir()` with `_candidate_tempdir_list()` returning `dirlist`:
/// the first candidate (made absolute unless it is `.`) in which a probe file can be
/// created, written and removed.
///
/// # Errors
/// `FileNotFoundError` when no candidate is usable; `abspath`'s errors.
pub fn default_tempdir_from(dirlist: &[String]) -> Result<String, PyException> {
    let state = RandomState::new();
    let mut seq = 0_u32;
    for dir in dirlist {
        let dir = if dir == "." { dir.clone() } else { py_os_path::abspath(dir)? };
        // Try only a few names per directory.
        for _ in 0..100 {
            let filename = py_os_path::join(&dir, &[&random_name(&state, seq)]);
            seq = seq.wrapping_add(1);
            match probe(&dir, &filename) {
                Ok(()) => return Ok(dir),
                Err(Probe::NextName) => {}
                Err(Probe::NextDir) => break,
            }
        }
    }
    let shown: Vec<String> = dirlist.iter().map(|d| str_repr(d)).collect();
    Err(PyException::os_error(
        "FileNotFoundError",
        OsErrorArgs {
            errno: Some(ENOENT),
            strerror: Some(format!("No usable temporary directory found in [{}]", shown.join(", "))),
            ..OsErrorArgs::default()
        },
    ))
}

/// `tempfile.gettempdir()`: the default directory for temporary files, computed once
/// (`tempfile.tempdir`).
///
/// # Errors
/// `FileNotFoundError` when no candidate directory is usable; `abspath`'s errors.
pub fn gettempdir() -> Result<String, PyException> {
    let mut cached = TEMPDIR.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(dir) = cached.as_ref() {
        return Ok(dir.clone());
    }
    let dir = get_default_tempdir()?;
    *cached = Some(dir.clone());
    Ok(dir)
}

/// `tempfile.mkdtemp(prefix=prefix, dir=dir)` (`dir=None` → [`gettempdir`]): the path of the
/// new directory, `os.path.join(dir, prefix + name)` (relative when `dir` is: 3.11 returns
/// `file` as joined; 3.12 made it absolute).
///
/// # Errors
/// [`gettempdir`]'s errors; the `OSError` of `os.mkdir` (Windows: `PermissionError` on an
/// existing directory of that name is retried when `dir` is writable);
/// `FileExistsError` after [`TMP_MAX`] collisions.
pub fn mkdtemp(prefix: &str, dir: Option<&str>) -> Result<String, PyException> {
    let dir = match dir {
        Some(d) => d.to_owned(),
        None => gettempdir()?,
    };
    let state = RandomState::new();
    for seq in 0..TMP_MAX {
        let file = py_os_path::join(&dir, &[&format!("{prefix}{}", random_name(&state, seq))]);
        match mkdir_0700(&file) {
            // Python reference: CPython v3.11.9 Lib/tempfile.py:396 (`return file`).
            Ok(()) => return Ok(file),
            // `except FileExistsError: continue`
            Err(e) if e.is("FileExistsError") => {}
            Err(e) if e.is("PermissionError") && cfg!(windows) && writable_dir(&dir) => {}
            Err(e) => return Err(e),
        }
    }
    Err(PyException::os_error(
        "FileExistsError",
        OsErrorArgs {
            errno: Some(EEXIST),
            strerror: Some("No usable temporary directory name found".to_owned()),
            ..OsErrorArgs::default()
        },
    ))
}

/// `tempfile.mkstemp(prefix=prefix, dir=dir)`: the created file (opened for writing,
/// `O_EXCL`) and its path `os.path.join(os.path.abspath(dir), prefix + name)`.
///
/// # Errors
/// `abspath`'s errors; the `OSError` of `os.open` (C runtime; Windows: `PermissionError`
/// on an existing directory of that name is retried, as CPython does when `dir` is a
/// writable directory); `FileExistsError` after [`TMP_MAX`] collisions.
pub fn mkstemp(prefix: &str, dir: &str) -> Result<(std::fs::File, String), PyException> {
    let dir = py_os_path::abspath(dir)?;
    let state = RandomState::new();
    for seq in 0..TMP_MAX {
        let file = py_os_path::join(&dir, &[&format!("{prefix}{}", random_name(&state, seq))]);
        // `_os.open` raises ValueError for an embedded NUL (not caught by the retry).
        if file.contains('\0') {
            return Err(crate::py_os::embedded_null_error("open"));
        }
        match mkstemp_open(&file) {
            Ok(f) => return Ok((f, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            // Windows reports an existing directory of that name as PermissionError.
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied && writable_dir(&dir) => {}
            Err(e) => return Err(PyException::from_io(&e, Some(&file), OsApi::Crt)),
        }
    }
    Err(PyException::os_error(
        "FileExistsError",
        OsErrorArgs {
            errno: Some(EEXIST),
            strerror: Some("No usable temporary file name found".to_owned()),
            ..OsErrorArgs::default()
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_look_like_python_tempfile() {
        let state = RandomState::new();
        let name = random_name(&state, 0);
        assert_eq!(name.len(), 8);
        assert!(name.bytes().all(|b| NAME_CHARS.contains(&b)));
    }

    #[test]
    fn gettempdir_mkdtemp_mkstemp() {
        let tmp = gettempdir().unwrap();
        assert!(py_os_path::isdir(&tmp));
        assert_eq!(gettempdir().unwrap(), tmp);
        let d = mkdtemp("cpact_cmd_", None).unwrap();
        assert!(py_os_path::basename(&d).starts_with("cpact_cmd_"));
        assert_eq!(py_os_path::dirname(&d), tmp);
        let (f, p) = mkstemp(".tmp_", &d).unwrap();
        drop(f);
        assert_eq!(py_os_path::dirname(&p), d);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // CPython: _os.open(file, flags, 0o600) / _os.mkdir(file, 0o700), before the umask.
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777 & !0o600, 0);
            assert_eq!(std::fs::metadata(&d).unwrap().permissions().mode() & 0o777 & !0o700, 0);
        }
        #[cfg(windows)]
        assert!(!std::fs::metadata(&p).unwrap().permissions().readonly());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn candidates_follow_the_environment() {
        let env = crate::py_env::MapEnv::new([("TEMP".to_owned(), "X:\\t".to_owned())]);
        let list = candidate_tempdir_list_with(&env);
        assert_eq!(list.first().map(String::as_str), Some("X:\\t"));
        if cfg!(windows) {
            assert!(list.contains(&"%SYSTEMROOT%\\Temp".to_owned()));
        }
    }
}
