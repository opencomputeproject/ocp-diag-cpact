// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `_atomic_write` / `_atomic_write_json` (`cpact/result_builder/result_builder.py:75-98`):
//! write through a temporary file in the target folder, then `os.replace()`, so readers
//! never see a truncated report and a failure leaves any previous file intact.
//!
//! `os.makedirs(directory, exist_ok=True)`, `tempfile.mkstemp(prefix=".tmp_",
//! dir=directory)` and `os.replace` are `cpact_pyshim::{py_os, py_tempfile}`. The file is opened as
//! `os.fdopen(fd, "w", encoding="utf-8", newline=newline)`: `newline=None` translates
//! `\n` to `os.linesep`, `newline=""` writes the text unchanged.

use std::io::Write as _;

use cpact_pyshim::py_exception::{OsApi, PyException, ToPyException as _};
use cpact_pyshim::py_io;
use cpact_pyshim::py_json::{self, DumpOptions};
use cpact_pyshim::py_os;
use cpact_pyshim::py_os_path;
use cpact_pyshim::py_tempfile;
use cpact_pyshim::value::PyValue;
/// `_atomic_write(file_path, write_fn, newline=None)`: `write_fn` produces the text
/// Python's `write_fn(fh)` writes; `newline` is the `open()` argument (`None` or `""`).
///
/// # Errors
/// `OSError` from creating the folder, the temporary file, writing or replacing; the
/// error `write_fn` returns. The temporary file is removed on any error.
pub fn atomic_write<F>(file_path: &str, write_fn: F, newline: Option<&str>) -> Result<(), PyException>
where
    F: FnOnce() -> Result<String, PyException>,
{
    let directory = py_os_path::dirname(&py_os_path::abspath(file_path)?);
    py_os::makedirs(&directory, true)?;
    let (file, tmp_path) = py_tempfile::mkstemp(".tmp_", &directory)?;
    let result = write_and_replace(file, &tmp_path, file_path, write_fn, newline);
    if result.is_err() {
        // `except OSError: pass`
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

fn write_and_replace<F>(
    mut file: std::fs::File,
    tmp_path: &str,
    file_path: &str,
    write_fn: F,
    newline: Option<&str>,
) -> Result<(), PyException>
where
    F: FnOnce() -> Result<String, PyException>,
{
    let text = write_fn()?;
    let text = match newline {
        None => py_io::to_os_newlines(&text).into_owned(),
        // CATCH-ALL: CPACT only passes newline="" besides the default.
        Some(_) => text,
    };
    file.write_all(text.as_bytes()).map_err(|e| PyException::from_io(&e, None, OsApi::Crt))?;
    file.flush().map_err(|e| PyException::from_io(&e, None, OsApi::Crt))?;
    drop(file);
    py_os::replace(tmp_path, file_path)
}

/// `_atomic_write_json(file_path, data, indent=N)` (`json.dump(data, fh, indent=N)`).
///
/// # Errors
/// As [`atomic_write`]; `TypeError`/`ValueError` from encoding.
pub fn atomic_write_json(file_path: &str, data: &PyValue, indent: usize) -> Result<(), PyException> {
    atomic_write(
        file_path,
        || py_json::dumps(data, &DumpOptions::indent(indent)).map_err(|e| e.to_py_exception()),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_replace_and_clean_up() {
        let dir = std::env::temp_dir().join(format!("cpact-results-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("a").join("b").join("out.json");
        let target = target.to_string_lossy().into_owned();
        atomic_write(&target, || Ok("x\ny".to_owned()), None).unwrap();
        let expected: &[u8] = if cfg!(windows) { b"x\r\ny" } else { b"x\ny" };
        assert_eq!(std::fs::read(&target).unwrap(), expected);
        atomic_write(&target, || Ok("a\r\nb".to_owned()), Some("")).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"a\r\nb");
        let err = atomic_write(&target, || Err(PyException::builtin("TypeError", "boom")), None).unwrap_err();
        assert_eq!(err.message, "boom");
        assert_eq!(std::fs::read(&target).unwrap(), b"a\r\nb");
        let leftovers: Vec<_> = std::fs::read_dir(dir.join("a").join("b")).unwrap().collect();
        assert_eq!(leftovers.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
