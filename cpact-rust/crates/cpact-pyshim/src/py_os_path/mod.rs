// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 `os.path`: `ntpath` on Windows, `posixpath` elsewhere.
//!
//! The string functions of both flavours are always compiled ([`nt`], [`posix`]); the
//! crate-level functions dispatch to the running platform's flavour, as `os.path` does.
//! `normpath` is a port of the C `_Py_normpath` (`Python/fileutils.c`), which 3.11 uses
//! for both flavours (`os._path_normpath`), including its in-place buffer reads.
//! `ntpath.normcase` uses `LCMapStringEx(LOCALE_NAME_INVARIANT, LCMAP_LOWERCASE)`; its
//! mapping is a table captured from the oracle host ([`tables`]).
//!
//! I/O functions: `abspath` (Windows: `GetFullPathNameW` via `std::path::absolute`),
//! `realpath` (Windows: `GetFinalPathNameByHandleW` via `std::fs::canonicalize` plus
//! CPython's non-strict fallback walk), `isfile`, `exists`, `isdir`, `islink` (Windows:
//! true symlinks only, not junctions; see [`set_reparse_tag_probe`]), `getsize`, `getcwd`.
//! Differential tests: `cpact-utils/tests/utils_cases.rs` (group `os_path`, host flavour),
//! `tests/py_os_path_cases.rs` (both flavours' string functions on every platform, the
//! `normcase` table) and `tests/py_os_path_host_cases.rs` (links, junctions, NULs).
//!
//! Platform-gated code: the Windows I/O (`nt_real`, the `cfg!(windows)` branches of
//! `abspath`, `relpath`, `getsize`) runs only on Windows; `posix_real`, the `posixpath`
//! branch of `relpath` and the passwd lookup of `posix::expanduser_with` only on POSIX.

pub mod tables;

use crate::py_env::EnvSource;
use crate::py_exception::{OsApi, PyException};

fn chars_to_string(c: &[char]) -> String {
    c.iter().collect()
}

fn find_char(c: &[char], ch: char, start: usize) -> Option<usize> {
    c.iter().enumerate().skip(start).find(|&(_, &x)| x == ch).map(|(i, _)| i)
}

fn slice(c: &[char], from: usize, to: usize) -> &[char] {
    c.get(from..to).unwrap_or_default()
}

fn tail(c: &[char], from: usize) -> &[char] {
    c.get(from..).unwrap_or_default()
}

/// The C `_Py_normpath` (CPython 3.11 `Python/fileutils.c`) over code points, then the
/// `or "."` of the Python wrappers. `windows` selects the `MS_WINDOWS` branches.
fn c_normpath(input: &str, windows: bool) -> String {
    const SEP_NT: char = '\\';
    let sep = if windows { SEP_NT } else { '/' };
    let mut buf: Vec<char> = input.chars().collect();
    let end = buf.len();
    if buf.first().is_none_or(|&c| c == '\0') {
        return if input.is_empty() { ".".to_owned() } else { input.to_owned() };
    }
    // Reads past the end see the terminating NUL of the C buffer.
    let at = |b: &[char], i: usize| -> char { b.get(i).copied().unwrap_or('\0') };
    let is_sep = |c: char| c == sep || (windows && c == '/');
    let put = |b: &mut Vec<char>, i: usize, c: char| {
        if let Some(slot) = b.get_mut(i) {
            *slot = c;
        }
    };
    let mut start = 0usize;
    let mut p1 = 0usize;
    let mut p2 = 0usize;
    let mut min_p2 = 0usize;
    let mut last_c = '\0';

    if at(&buf, 0) == '.' && is_sep(at(&buf, 1)) {
        // Skip leading '.\'
        start = 2;
        while is_sep(at(&buf, start)) && start != end {
            start = start.saturating_add(1);
        }
        p1 = start;
        p2 = start;
        min_p2 = start;
        last_c = sep;
    } else if windows && at(&buf, 0) != '\0' && u32::from(at(&buf, 0)) <= 0xFFFF && at(&buf, 1) == ':' {
        // Skip past drive segment (a non-BMP first character is two UTF-16 units, so the
        // C code's p1[1] is a surrogate, never ':').
        p1 = 2;
        p2 = 2;
        min_p2 = 2;
        last_c = ':';
    } else if windows && is_sep(at(&buf, 0)) && is_sep(at(&buf, 1)) {
        // Skip past all \\-prefixed paths, including \\?\, \\.\, and network paths,
        // including the first segment.
        let mut sep_count = 2u8;
        put(&mut buf, p2, sep);
        p2 = p2.saturating_add(1);
        put(&mut buf, p2, sep);
        p2 = p2.saturating_add(1);
        p1 = p1.saturating_add(2);
        while p1 != end && sep_count > 0 {
            let c = at(&buf, p1);
            if is_sep(c) {
                sep_count = sep_count.saturating_sub(1);
                put(&mut buf, p2, sep);
                last_c = sep;
            } else {
                put(&mut buf, p2, c);
                last_c = c;
            }
            p2 = p2.saturating_add(1);
            p1 = p1.saturating_add(1);
        }
        min_p2 = if sep_count > 0 { p2 } else { p2.saturating_sub(1) };
    } else if !windows && is_sep(at(&buf, 0)) && is_sep(at(&buf, 1)) && !is_sep(at(&buf, 2)) {
        // Skip past two leading SEPs
        p1 = 2;
        p2 = 2;
        min_p2 = 1;
        last_c = sep;
    }

    while p1 != end {
        let mut c = at(&buf, p1);
        if windows && c == '/' {
            c = sep;
        }
        if last_c == sep {
            if c == '.' {
                let sep_or_end = |b: &[char], i: usize| is_sep(at(b, i)) || i == end;
                let sep_at_1 = sep_or_end(&buf, p1.saturating_add(1));
                let sep_at_2 = !sep_at_1 && sep_or_end(&buf, p1.saturating_add(2));
                if sep_at_2 && at(&buf, p1.saturating_add(1)) == '.' {
                    let mut p3 = p2;
                    // while (p3 != minP2 && *--p3 == SEP) { }
                    while p3 != min_p2 {
                        p3 = p3.saturating_sub(1);
                        if at(&buf, p3) != sep {
                            break;
                        }
                    }
                    // while (p3 != minP2 && *(p3 - 1) != SEP) { --p3; }
                    while p3 != min_p2 && at(&buf, p3.saturating_sub(1)) != sep {
                        p3 = p3.saturating_sub(1);
                    }
                    if p2 == min_p2
                        || (at(&buf, p3) == '.'
                            && at(&buf, p3.saturating_add(1)) == '.'
                            && is_sep(at(&buf, p3.saturating_add(2))))
                    {
                        // Previous segment is also ../, so append instead.
                        put(&mut buf, p2, '.');
                        p2 = p2.saturating_add(1);
                        put(&mut buf, p2, '.');
                        p2 = p2.saturating_add(1);
                        last_c = '.';
                    } else if at(&buf, p3) == sep {
                        // Absolute path, so absorb segment
                        p2 = p3.saturating_add(1);
                    } else {
                        p2 = p3;
                    }
                    p1 = p1.saturating_add(1);
                } else if sep_at_1 {
                } else {
                    put(&mut buf, p2, c);
                    p2 = p2.saturating_add(1);
                    last_c = c;
                }
            } else if c == sep {
            } else {
                put(&mut buf, p2, c);
                p2 = p2.saturating_add(1);
                last_c = c;
            }
        } else {
            put(&mut buf, p2, c);
            p2 = p2.saturating_add(1);
            last_c = c;
        }
        p1 = p1.saturating_add(1);
    }
    let len_end = if p2 == min_p2 {
        min_p2
    } else {
        // while (--p2 != minP2 && *p2 == SEP) { *p2 = L'\0'; }
        loop {
            p2 = p2.saturating_sub(1);
            if p2 == min_p2 || at(&buf, p2) != sep {
                break;
            }
        }
        p2.saturating_add(1)
    };
    let out = chars_to_string(slice(&buf, start, len_end.max(start)));
    if out.is_empty() { ".".to_owned() } else { out }
}

/// `genericpath._splitext`.
fn generic_splitext(p: &str, sep: char, altsep: Option<char>, extsep: char) -> (String, String) {
    let c: Vec<char> = p.chars().collect();
    let rfind = |ch: char| c.iter().rposition(|&x| x == ch);
    let mut sep_index = rfind(sep).map_or(-1, |i| i64::try_from(i).unwrap_or(i64::MAX));
    if let Some(alt) = altsep {
        let alt_index = rfind(alt).map_or(-1, |i| i64::try_from(i).unwrap_or(i64::MAX));
        sep_index = sep_index.max(alt_index);
    }
    let dot_index = rfind(extsep).map_or(-1, |i| i64::try_from(i).unwrap_or(i64::MAX));
    if dot_index > sep_index {
        // skip all leading dots
        let mut filename_index = sep_index.saturating_add(1);
        while filename_index < dot_index {
            let fi = usize::try_from(filename_index).unwrap_or(0);
            if c.get(fi) != Some(&extsep) {
                let di = usize::try_from(dot_index).unwrap_or(0);
                return (chars_to_string(slice(&c, 0, di)), chars_to_string(tail(&c, di)));
            }
            filename_index = filename_index.saturating_add(1);
        }
    }
    (p.to_owned(), String::new())
}

/// Python's `str.lower()` (Unicode 14 full case mapping, final sigma).
fn py_lower(s: &str) -> String {
    crate::py_str::lower(s)
}

/// `commonpath` result: `Err` is the `ValueError` message.
pub type CommonPathResult = Result<String, String>;

/// Shared `min`/`max` common-prefix step of both `commonpath` flavours.
fn common_prefix_len(split_paths: &[Vec<String>]) -> usize {
    let (Some(s1), Some(s2)) = (split_paths.iter().min(), split_paths.iter().max()) else {
        return 0;
    };
    for (i, c) in s1.iter().enumerate() {
        if s2.get(i) != Some(c) {
            return i;
        }
    }
    s1.len()
}

/// `ntpath` string functions (CPython 3.11).
pub mod nt {
    use super::{EnvSource, chars_to_string, find_char, slice, tail};

    pub const SEP: char = '\\';
    pub const ALTSEP: char = '/';
    pub const PATHSEP: char = ';';

    fn is_sep(c: char) -> bool {
        c == SEP || c == ALTSEP
    }

    /// `ntpath.splitdrive(p)`.
    #[must_use]
    pub fn splitdrive(p: &str) -> (String, String) {
        let c: Vec<char> = p.chars().collect();
        if c.len() >= 2 {
            let normp: Vec<char> = c.iter().map(|&x| if x == ALTSEP { SEP } else { x }).collect();
            if normp.first() == Some(&SEP) && normp.get(1) == Some(&SEP) {
                // UNC drives, e.g. \\server\share or \\?\UNC\server\share
                // Device drives, e.g. \\.\device or \\?\device
                let first8: String = normp.iter().take(8).collect();
                let start = if crate::py_str::upper(&first8) == "\\\\?\\UNC\\" { 8 } else { 2 };
                let Some(index) = find_char(&normp, SEP, start) else {
                    return (p.to_owned(), String::new());
                };
                let Some(index2) = find_char(&normp, SEP, index.saturating_add(1)) else {
                    return (p.to_owned(), String::new());
                };
                return (chars_to_string(slice(&c, 0, index2)), chars_to_string(tail(&c, index2)));
            }
            if normp.get(1) == Some(&':') {
                // Drive-letter drives, e.g. X:
                return (chars_to_string(slice(&c, 0, 2)), chars_to_string(tail(&c, 2)));
            }
        }
        (String::new(), p.to_owned())
    }

    /// `ntpath.isabs(s)` (3.11: `/x` counts as absolute).
    #[must_use]
    pub fn isabs(s: &str) -> bool {
        let head: Vec<char> = s.chars().take(3).map(|x| if x == ALTSEP { SEP } else { x }).collect();
        head.first() == Some(&SEP) || (head.get(1) == Some(&':') && head.get(2) == Some(&SEP))
    }

    /// `ntpath.normpath(path)`.
    #[must_use]
    pub fn normpath(path: &str) -> String {
        super::c_normpath(path, true)
    }

    /// `ntpath.normcase(s)`: `/` → `\`, then `LCMapStringEx` lower-casing.
    #[must_use]
    pub fn normcase(s: &str) -> String {
        s.chars()
            .map(|c| if c == ALTSEP { SEP } else { super::tables::lcmap_lower(c) })
            .collect()
    }

    /// `ntpath.split(p)`.
    #[must_use]
    pub fn split(p: &str) -> (String, String) {
        let (d, rest) = splitdrive(p);
        let c: Vec<char> = rest.chars().collect();
        // set i to index beyond p's last slash
        let i = c.iter().rposition(|&x| is_sep(x)).map_or(0, |i| i.saturating_add(1));
        let head = slice(&c, 0, i);
        let tl = chars_to_string(tail(&c, i));
        // remove trailing slashes from head, unless it's all slashes
        let head_s = chars_to_string(head);
        let stripped = head_s.trim_end_matches(is_sep);
        let head_final = if stripped.is_empty() { head_s.as_str() } else { stripped };
        (format!("{d}{head_final}"), tl)
    }

    /// `ntpath.basename(p)`.
    #[must_use]
    pub fn basename(p: &str) -> String {
        split(p).1
    }

    /// `ntpath.dirname(p)`.
    #[must_use]
    pub fn dirname(p: &str) -> String {
        split(p).0
    }

    /// `ntpath.join(path, *paths)`.
    #[must_use]
    pub fn join(path: &str, paths: &[&str]) -> String {
        let (mut result_drive, mut result_path) = splitdrive(path);
        for p in paths {
            let (p_drive, p_path) = splitdrive(p);
            if p_path.starts_with(is_sep) {
                // Second path is absolute
                if !p_drive.is_empty() || result_drive.is_empty() {
                    result_drive = p_drive;
                }
                result_path = p_path;
                continue;
            } else if !p_drive.is_empty() && p_drive != result_drive {
                if super::py_lower(&p_drive) != super::py_lower(&result_drive) {
                    // Different drives => ignore the first path entirely
                    result_drive = p_drive;
                    result_path = p_path;
                    continue;
                }
                // Same drive in different case
                result_drive = p_drive;
            }
            // Second path is relative to the first
            if !result_path.is_empty() && !result_path.ends_with(is_sep) {
                result_path.push(SEP);
            }
            result_path.push_str(&p_path);
        }
        // add separator between UNC and non-absolute path
        if !result_path.is_empty()
            && !result_path.starts_with(is_sep)
            && !result_drive.is_empty()
            && !result_drive.ends_with(':')
        {
            return format!("{result_drive}{SEP}{result_path}");
        }
        format!("{result_drive}{result_path}")
    }

    /// `ntpath.splitext(p)`.
    #[must_use]
    pub fn splitext(p: &str) -> (String, String) {
        super::generic_splitext(p, SEP, Some(ALTSEP), '.')
    }

    /// `ntpath.commonpath(paths)`; `Err` is the `ValueError` message.
    ///
    /// # Errors
    /// Python's `ValueError` text (empty sequence, mixed absolute/relative, drives).
    pub fn commonpath(paths: &[&str]) -> super::CommonPathResult {
        let Some(first) = paths.first() else {
            return Err("commonpath() arg is an empty sequence".to_owned());
        };
        let drivesplits: Vec<(String, String)> =
            paths.iter().map(|p| splitdrive(&super::py_lower(&p.replace(ALTSEP, "\\")))).collect();
        let split_paths: Vec<Vec<String>> =
            drivesplits.iter().map(|(_, p)| p.split(SEP).map(str::to_owned).collect()).collect();
        let abs_flags: Vec<bool> = drivesplits.iter().map(|(_, p)| p.starts_with(SEP)).collect();
        let isabs = abs_flags.first().copied().unwrap_or(false);
        if abs_flags.iter().any(|&f| f != isabs) {
            return Err("Can't mix absolute and relative paths".to_owned());
        }
        // Check that all drive letters or UNC paths match.
        if let Some((d0, _)) = drivesplits.first()
            && drivesplits.iter().any(|(d, _)| d != d0)
        {
            return Err("Paths don't have the same drive".to_owned());
        }
        let (drive, path) = splitdrive(&first.replace(ALTSEP, "\\"));
        let common: Vec<&str> = path.split(SEP).filter(|c| !c.is_empty() && *c != ".").collect();
        let split_paths: Vec<Vec<String>> = split_paths
            .into_iter()
            .map(|s| s.into_iter().filter(|c| !c.is_empty() && c != ".").collect())
            .collect();
        let n = super::common_prefix_len(&split_paths);
        let common = common.get(..n).unwrap_or(&common).join("\\");
        let prefix = if isabs { format!("{drive}{SEP}") } else { drive };
        Ok(format!("{prefix}{common}"))
    }

    /// `ntpath.expanduser(path)` against `env`.
    #[must_use]
    pub fn expanduser_with(path: &str, env: &dyn EnvSource) -> String {
        if !path.starts_with('~') {
            return path.to_owned();
        }
        let c: Vec<char> = path.chars().collect();
        let n = c.len();
        let mut i = 1usize;
        while i < n && c.get(i).is_some_and(|&x| !is_sep(x)) {
            i = i.saturating_add(1);
        }
        let mut userhome = if let Some(profile) = env.get("USERPROFILE") {
            profile
        } else if let Some(homepath) = env.get("HOMEPATH") {
            let drive = env.get("HOMEDRIVE").unwrap_or_default();
            join(&drive, &[homepath.as_str()])
        } else {
            return path.to_owned();
        };
        if i != 1 {
            // ~user
            let target_user = chars_to_string(slice(&c, 1, i));
            let current_user = env.get("USERNAME");
            if current_user.as_deref() != Some(target_user.as_str()) {
                // Try to guess user home directory.
                if current_user.as_deref() != Some(basename(&userhome).as_str()) {
                    return path.to_owned();
                }
                userhome = join(&dirname(&userhome), &[target_user.as_str()]);
            }
        }
        format!("{userhome}{}", chars_to_string(tail(&c, i)))
    }
}

/// `posixpath` string functions (CPython 3.11).
pub mod posix {
    use super::{EnvSource, chars_to_string, slice, tail};

    pub const SEP: char = '/';
    pub const PATHSEP: char = ':';

    /// `posixpath.isabs(s)`.
    #[must_use]
    pub fn isabs(s: &str) -> bool {
        s.starts_with(SEP)
    }

    /// `posixpath.normpath(path)`.
    #[must_use]
    pub fn normpath(path: &str) -> String {
        super::c_normpath(path, false)
    }

    /// `posixpath.normcase(s)` (identity).
    #[must_use]
    pub fn normcase(s: &str) -> String {
        s.to_owned()
    }

    /// `posixpath.splitdrive(p)` (never a drive).
    #[must_use]
    pub fn splitdrive(p: &str) -> (String, String) {
        (String::new(), p.to_owned())
    }

    /// `posixpath.split(p)`.
    #[must_use]
    pub fn split(p: &str) -> (String, String) {
        let c: Vec<char> = p.chars().collect();
        let i = c.iter().rposition(|&x| x == SEP).map_or(0, |i| i.saturating_add(1));
        let mut head = chars_to_string(slice(&c, 0, i));
        let tl = chars_to_string(tail(&c, i));
        if !head.is_empty() && !head.chars().all(|x| x == SEP) {
            head = head.trim_end_matches(SEP).to_owned();
        }
        (head, tl)
    }

    /// `posixpath.basename(p)`.
    #[must_use]
    pub fn basename(p: &str) -> String {
        split(p).1
    }

    /// `posixpath.dirname(p)`.
    #[must_use]
    pub fn dirname(p: &str) -> String {
        split(p).0
    }

    /// `posixpath.join(a, *p)`.
    #[must_use]
    pub fn join(a: &str, paths: &[&str]) -> String {
        let mut path = a.to_owned();
        for b in paths {
            if b.starts_with(SEP) {
                (*b).clone_into(&mut path);
            } else if path.is_empty() || path.ends_with(SEP) {
                path.push_str(b);
            } else {
                path.push(SEP);
                path.push_str(b);
            }
        }
        path
    }

    /// `posixpath.splitext(p)`.
    #[must_use]
    pub fn splitext(p: &str) -> (String, String) {
        super::generic_splitext(p, SEP, None, '.')
    }

    /// `posixpath.commonpath(paths)`.
    ///
    /// # Errors
    /// Python's `ValueError` text.
    pub fn commonpath(paths: &[&str]) -> super::CommonPathResult {
        if paths.is_empty() {
            return Err("commonpath() arg is an empty sequence".to_owned());
        }
        let abs_flags: Vec<bool> = paths.iter().map(|p| p.starts_with(SEP)).collect();
        let isabs = abs_flags.first().copied().unwrap_or(false);
        if abs_flags.iter().any(|&f| f != isabs) {
            return Err("Can't mix absolute and relative paths".to_owned());
        }
        let split_paths: Vec<Vec<String>> = paths
            .iter()
            .map(|p| p.split(SEP).filter(|c| !c.is_empty() && *c != ".").map(str::to_owned).collect())
            .collect();
        let n = super::common_prefix_len(&split_paths);
        let s1 = split_paths.iter().min().cloned().unwrap_or_default();
        let common = s1.get(..n).unwrap_or(&s1).join("/");
        let prefix = if isabs { "/" } else { "" };
        Ok(format!("{prefix}{common}"))
    }

    /// `posixpath.expanduser(path)` against `env`. `~user` and a missing `HOME` use the
    /// passwd database; this reads `/etc/passwd` (no NSS), UNVERIFIED.
    #[must_use]
    pub fn expanduser_with(path: &str, env: &dyn EnvSource) -> String {
        if !path.starts_with('~') {
            return path.to_owned();
        }
        let c: Vec<char> = path.chars().collect();
        let i = super::find_char(&c, SEP, 1).unwrap_or(c.len());
        let userhome = if i == 1 {
            match env.get("HOME") {
                Some(h) => h,
                None => match passwd_home(None) {
                    Some(h) => h,
                    None => return path.to_owned(),
                },
            }
        } else {
            let name = chars_to_string(slice(&c, 1, i));
            match passwd_home(Some(&name)) {
                Some(h) => h,
                None => return path.to_owned(),
            }
        };
        let userhome = userhome.trim_end_matches(SEP);
        let out = format!("{userhome}{}", chars_to_string(tail(&c, i)));
        if out.is_empty() { "/".to_owned() } else { out }
    }

    /// `pwd.getpwnam(name).pw_dir` / `pwd.getpwuid(os.getuid()).pw_dir` from `/etc/passwd`.
    fn passwd_home(name: Option<&str>) -> Option<String> {
        let text = std::fs::read_to_string("/etc/passwd").ok()?;
        let uid = if name.is_none() { current_uid() } else { None };
        text.lines().find_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            let (user, id, home) = (fields.first()?, fields.get(2)?, fields.get(5)?);
            let hit = match name {
                Some(n) => *user == n,
                None => uid.as_deref() == Some(*id),
            };
            hit.then(|| (*home).to_owned())
        })
    }

    #[cfg(unix)]
    fn current_uid() -> Option<String> {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata("/proc/self").ok().map(|m| m.uid().to_string())
    }

    #[cfg(not(unix))]
    fn current_uid() -> Option<String> {
        None
    }
}

#[cfg(windows)]
pub use nt::{PATHSEP, basename, commonpath, dirname, isabs, join, normcase, normpath, split, splitdrive, splitext};
#[cfg(not(windows))]
pub use posix::{
    PATHSEP, basename, commonpath, dirname, isabs, join, normcase, normpath, split, splitdrive, splitext,
};

/// `os.path.expanduser(path)`.
#[must_use]
pub fn expanduser(path: &str) -> String {
    expanduser_with(path, &crate::py_env::OsEnv)
}

/// `os.path.expanduser(path)` against `env`.
#[must_use]
pub fn expanduser_with(path: &str, env: &dyn EnvSource) -> String {
    if cfg!(windows) { nt::expanduser_with(path, env) } else { posix::expanduser_with(path, env) }
}

fn path_to_string(p: std::path::PathBuf) -> String {
    p.into_os_string().into_string().unwrap_or_else(|s| s.to_string_lossy().into_owned())
}

/// `os.getcwd()`.
///
/// # Errors
/// The `OSError` Python raises (e.g. the working directory was deleted).
pub fn getcwd() -> Result<String, PyException> {
    std::env::current_dir().map(path_to_string).map_err(|e| PyException::from_io(&e, None, OsApi::Win32))
}

/// `ntpath._abspath_fallback` / `posixpath.abspath`.
fn abspath_fallback(path: &str) -> Result<String, PyException> {
    let mut path = path.to_owned();
    if !isabs(&path) {
        path = join(&getcwd()?, &[path.as_str()]);
    }
    Ok(normpath(&path))
}

/// `os.path.abspath(path)`.
///
/// # Errors
/// `os.getcwd()` failing.
pub fn abspath(path: &str) -> Result<String, PyException> {
    if cfg!(windows) {
        // _getfullpathname(normpath(path)); OSError/ValueError → _abspath_fallback(path)
        let n = normpath(path);
        if !n.contains('\0')
            && let Ok(p) = std::path::absolute(&n)
        {
            return Ok(path_to_string(p));
        }
        abspath_fallback(path)
    } else {
        abspath_fallback(path)
    }
}

/// `os.path.isfile(path)`.
#[must_use]
pub fn isfile(path: &str) -> bool {
    !path.contains('\0') && std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// `os.path.exists(path)`: `os.stat` succeeds (`OSError` and `ValueError`, e.g. an
/// embedded NUL, read as `False`). Python reference: CPython v3.11.9 `Lib/genericpath.py`.
#[must_use]
pub fn exists(path: &str) -> bool {
    !path.contains('\0') && std::fs::metadata(path).is_ok()
}

/// `os.path.isdir(path)` (also `Path(path).is_dir()`): `os.stat` succeeds and the target
/// is a directory. Python reference: CPython v3.11.9 `Lib/genericpath.py`.
#[must_use]
pub fn isdir(path: &str) -> bool {
    !path.contains('\0') && std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// Windows `IO_REPARSE_TAG_SYMLINK`: the only reparse tag CPython 3.11's `os.lstat`
/// reports as `S_IFLNK` (`_Py_attribute_data_to_stat`).
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// Reads the reparse tag of `path` itself (not followed; `FileAttributeTagInfo`), `0`
/// when it is not a reparse point. Reading it needs Win32 calls (`unsafe`), which the
/// unsafe policy (Q7) only allows in the boundary crate, so that crate registers one
/// with [`set_reparse_tag_probe`].
pub type ReparseTagProbe = fn(&str) -> std::io::Result<u32>;

static REPARSE_TAG_PROBE: std::sync::OnceLock<ReparseTagProbe> = std::sync::OnceLock::new();

/// Registers the Windows reparse-tag reader used by [`islink`] and `os.walk`; the first
/// registration wins (returns `false` if one was already set). Without one, a
/// directory reparse point whose target is absolute is taken for a junction (see
/// [`islink`]).
pub fn set_reparse_tag_probe(probe: ReparseTagProbe) -> bool {
    REPARSE_TAG_PROBE.set(probe).is_ok()
}

/// `stat.S_ISLNK(os.lstat(path).st_mode)` for a path whose `lstat` succeeded with file
/// type `ft`.
///
/// Windows (CPython 3.11 `win32_xstat_impl` / `_Py_attribute_data_to_stat`): only the
/// `IO_REPARSE_TAG_SYMLINK` tag is a link; directory junctions (mount points) and other
/// name-surrogate tags are not, although Rust's `FileType::is_symlink` is true for every
/// name-surrogate tag. With a registered [`ReparseTagProbe`] the tag decides. Without
/// one: a reparse point `std::fs::read_link` cannot read (neither symlink nor mount
/// point) is not a link; a non-directory one is a symlink (mount points are always
/// directories); a directory one is a symlink only when its target is relative (junction
/// targets are always absolute). An absolute directory symlink is then misread as a
/// junction (APPROXIMATION until the probe is registered).
#[cfg(windows)]
pub(crate) fn lstat_is_link(path: &str, ft: std::fs::FileType) -> bool {
    use std::os::windows::fs::FileTypeExt as _;
    if !ft.is_symlink() {
        return false;
    }
    if let Some(probe) = REPARSE_TAG_PROBE.get()
        && let Ok(tag) = probe(path)
    {
        return tag == IO_REPARSE_TAG_SYMLINK;
    }
    match std::fs::read_link(path) {
        Ok(target) => !ft.is_symlink_dir() || target.is_relative(),
        Err(_) => false,
    }
}

/// `stat.S_ISLNK(os.lstat(path).st_mode)` for a path whose `lstat` succeeded.
#[cfg(not(windows))]
pub(crate) fn lstat_is_link(_path: &str, ft: std::fs::FileType) -> bool {
    ft.is_symlink()
}

/// `os.path.islink(path)` (CPython 3.11: `os.lstat` failing with `OSError`/`ValueError`
/// reads as `False`; on Windows only true symlinks, not directory junctions; see
/// [`lstat_is_link`]).
#[must_use]
pub fn islink(path: &str) -> bool {
    if path.contains('\0') {
        return false;
    }
    std::fs::symlink_metadata(path).is_ok_and(|m| lstat_is_link(path, m.file_type()))
}

/// `os.path.getsize(path)`.
///
/// # Errors
/// The `OSError` of `os.stat(path)`.
pub fn getsize(path: &str) -> Result<u64, PyException> {
    if path.contains('\0') {
        return Err(crate::py_os::embedded_null_error("stat"));
    }
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.len()),
        // `os.stat` reports devices that are not files on disk (`nul`, `con`) with
        // `st_size == 0` (CPython `win32_xstat_impl`: `GetFileType() != FILE_TYPE_DISK`);
        // Rust's metadata fails for them with ERROR_INVALID_FUNCTION/PARAMETER. Without
        // `GetFileType`, a successful open identifies such a device.
        Err(e) if cfg!(windows) && matches!(e.raw_os_error(), Some(1 | 87)) && std::fs::File::open(path).is_ok() => {
            Ok(0)
        }
        Err(e) => Err(PyException::from_io(&e, Some(path), OsApi::Win32)),
    }
}

/// `os.path.getmtime(path)`: `os.stat(path).st_mtime` (`sec + nsec * 1e-9`, as CPython's
/// `fill_time`).
///
/// # Errors
/// The `OSError` of `os.stat(path)`; `ValueError` for an embedded NUL.
pub fn getmtime(path: &str) -> Result<f64, PyException> {
    if path.contains('\0') {
        return Err(crate::py_os::embedded_null_error("stat"));
    }
    let modified = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map_err(|e| PyException::from_io(&e, Some(path), OsApi::Win32))?;
    let (sec, nsec) = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (i128::from(d.as_secs()), i128::from(d.subsec_nanos())),
        Err(e) => {
            // Before 1970: floor seconds, non-negative nanoseconds (time_t / nsec split).
            let d = e.duration();
            let (s, n) = (i128::from(d.as_secs()), i128::from(d.subsec_nanos()));
            if n == 0 { (s.saturating_neg(), 0) } else { (s.saturating_neg().saturating_sub(1), 1_000_000_000_i128.saturating_sub(n)) }
        }
    };
    // C `sec + nsec * 1e-9` (time_t and nanoseconds converted to double).
    let secs = sec as f64;
    let nanos = nsec as f64;
    Ok(secs + nanos * 1e-9)
}

/// `os.path.relpath(path, start)` (`ntpath.relpath` on Windows, `posixpath.relpath`
/// elsewhere).
///
/// # Errors
/// `ValueError: no path specified` for an empty `path`; on Windows
/// `ValueError: path is on mount 'X:', start on mount 'Y:'`; `os.getcwd()` failures.
pub fn relpath(path: &str, start: &str) -> Result<String, PyException> {
    if path.is_empty() {
        return Err(PyException::builtin("ValueError", "no path specified"));
    }
    if cfg!(windows) {
        let sep = nt::SEP;
        let start_abs = abspath(&nt::normpath(start))?;
        let path_abs = abspath(&nt::normpath(path))?;
        let (start_drive, start_rest) = nt::splitdrive(&start_abs);
        let (path_drive, path_rest) = nt::splitdrive(&path_abs);
        if nt::normcase(&start_drive) != nt::normcase(&path_drive) {
            return Err(PyException::builtin(
                "ValueError",
                format!(
                    "path is on mount {}, start on mount {}",
                    crate::py_fmt::str_repr(&path_drive),
                    crate::py_fmt::str_repr(&start_drive)
                ),
            ));
        }
        let start_list: Vec<&str> = start_rest.split(sep).filter(|x| !x.is_empty()).collect();
        let path_list: Vec<&str> = path_rest.split(sep).filter(|x| !x.is_empty()).collect();
        // Work out how much of the filepath is shared by start and path.
        let mut i = 0usize;
        for (e1, e2) in start_list.iter().zip(&path_list) {
            if nt::normcase(e1) != nt::normcase(e2) {
                break;
            }
            i = i.saturating_add(1);
        }
        relpath_join(start_list.len().saturating_sub(i), path_list.get(i..).unwrap_or_default(), nt::join)
    } else {
        let start_abs = abspath(start)?;
        let path_abs = abspath(path)?;
        let start_list: Vec<&str> = start_abs.split('/').filter(|x| !x.is_empty()).collect();
        let path_list: Vec<&str> = path_abs.split('/').filter(|x| !x.is_empty()).collect();
        // len(commonprefix([start_list, path_list]))
        let i = start_list.iter().zip(&path_list).take_while(|(a, b)| a == b).count();
        relpath_join(start_list.len().saturating_sub(i), path_list.get(i..).unwrap_or_default(), posix::join)
    }
}

/// `rel_list = [pardir] * ups + rest; return join(*rel_list) if rel_list else curdir`.
fn relpath_join(ups: usize, rest: &[&str], join_fn: fn(&str, &[&str]) -> String) -> Result<String, PyException> {
    let mut rel_list: Vec<&str> = vec![".."; ups];
    rel_list.extend_from_slice(rest);
    match rel_list.split_first() {
        None => Ok(".".to_owned()),
        Some((first, more)) => Ok(join_fn(first, more)),
    }
}

/// `os.path.realpath(path)` (non-strict).
///
/// # Errors
/// An `OSError` the non-strict algorithm does not swallow.
pub fn realpath(path: &str) -> Result<String, PyException> {
    if cfg!(windows) { nt_real::realpath(path) } else { posix_real::realpath(path) }
}

/// `ntpath.realpath` and helpers (Windows I/O).
mod nt_real {
    use super::{PyException, nt, path_to_string};
    use crate::py_exception::OsApi;

    const PREFIX: &str = "\\\\?\\";
    const UNC_PREFIX: &str = "\\\\?\\UNC\\";
    const NEW_UNC_PREFIX: &str = "\\\\";

    /// `nt._getfinalpathname` failure: the Windows error code (`None` when Rust gives
    /// none) and the error itself.
    struct WinErr {
        winerror: Option<i64>,
        err: std::io::Error,
    }

    fn getfinalpathname(path: &str) -> Result<String, WinErr> {
        std::fs::canonicalize(path)
            .map(path_to_string)
            .map_err(|err| WinErr { winerror: err.raw_os_error().map(i64::from), err })
    }

    fn os_error(e: &WinErr, path: &str) -> PyException {
        PyException::from_io(&e.err, Some(path), OsApi::Win32)
    }

    /// `ntpath._readlink_deep`.
    fn readlink_deep(mut path: String) -> Result<String, PyException> {
        const ALLOWED: [i64; 12] = [1, 2, 3, 5, 21, 32, 50, 67, 87, 4390, 4392, 4393];
        let mut seen: Vec<String> = Vec::new();
        while !seen.contains(&nt::normcase(&path)) {
            seen.push(nt::normcase(&path));
            let old_path = path.clone();
            match std::fs::read_link(&path) {
                Ok(target) => {
                    path = path_to_string(target);
                    // Links may be relative, so resolve them against their own location
                    if !nt::isabs(&path) {
                        // If it's something other than a symlink, we don't know what it's
                        // actually going to be resolved against, so just return the old path.
                        let is_link = super::islink(&old_path);
                        if !is_link {
                            path = old_path;
                            break;
                        }
                        path = nt::normpath(&nt::join(&nt::dirname(&old_path), &[path.as_str()]));
                    }
                }
                Err(err) => match err.raw_os_error().map(i64::from) {
                    Some(code) if ALLOWED.contains(&code) => break,
                    Some(_) => return Err(PyException::from_io(&err, Some(&old_path), OsApi::Win32)),
                    // Rust reports reparse points that are not links without an OS code;
                    // Python raises ValueError there ("Stop on reparse points that are
                    // not symlinks").
                    None => break,
                },
            }
        }
        Ok(path)
    }

    /// `ntpath._getfinalpathname_nonstrict`.
    fn getfinalpathname_nonstrict(mut path: String) -> Result<String, PyException> {
        const ALLOWED: [i64; 15] = [1, 2, 3, 5, 21, 32, 50, 53, 65, 67, 87, 123, 161, 1920, 1921];
        let mut tl = String::new();
        while !path.is_empty() {
            match getfinalpathname(&path) {
                Ok(p) => return Ok(if tl.is_empty() { p } else { nt::join(&p, &[tl.as_str()]) }),
                Err(e) => {
                    if !e.winerror.is_some_and(|w| ALLOWED.contains(&w)) {
                        return Err(os_error(&e, &path));
                    }
                    // The OS could not resolve this path fully, so we attempt to follow
                    // the link ourselves. If we succeed, join the tail and return.
                    if let Ok(new_path) = readlink_deep(path.clone())
                        && new_path != path
                    {
                        return Ok(if tl.is_empty() { new_path } else { nt::join(&new_path, &[tl.as_str()]) });
                    }
                    let (head, name) = nt::split(&path);
                    path = head;
                    if !path.is_empty() && name.is_empty() {
                        return Ok(format!("{path}{tl}"));
                    }
                    tl = if tl.is_empty() { name } else { nt::join(&name, &[tl.as_str()]) };
                }
            }
        }
        Ok(tl)
    }

    /// `ntpath.realpath(path)` (strict=False).
    pub(super) fn realpath(path: &str) -> Result<String, PyException> {
        let mut path = nt::normpath(path);
        let cwd = super::getcwd()?;
        if nt::normcase(&path) == nt::normcase("nul") {
            return Ok("\\\\.\\NUL".to_owned());
        }
        let had_prefix = path.starts_with(PREFIX);
        if !had_prefix && !nt::isabs(&path) {
            path = nt::join(&cwd, &[path.as_str()]);
        }
        let initial_winerror;
        if path.contains('\0') {
            // gh-106242: embedded null characters raise ValueError; non-strict mode
            // returns the path as-is, since we've already made it absolute.
            path = nt::normpath(&path);
            initial_winerror = Some(0);
        } else {
            match getfinalpathname(&path) {
                Ok(p) => {
                    path = p;
                    initial_winerror = Some(0);
                }
                Err(e) => {
                    initial_winerror = e.winerror;
                    path = getfinalpathname_nonstrict(path)?;
                }
            }
        }
        // The path returned by _getfinalpathname will always start with \\?\ - strip off
        // that prefix unless it was already provided on the original path.
        if !had_prefix && path.starts_with(PREFIX) {
            // For UNC paths, the prefix will actually be \\?\UNC\
            let spath = if let Some(rest) = path.strip_prefix(UNC_PREFIX) {
                format!("{NEW_UNC_PREFIX}{rest}")
            } else {
                path.strip_prefix(PREFIX).unwrap_or(&path).to_owned()
            };
            // Ensure that the non-prefixed path resolves to the same path
            match getfinalpathname(&spath) {
                Ok(p) => {
                    if p == path {
                        path = spath;
                    }
                }
                Err(e) => {
                    // If the path does not exist and originally did not exist, then
                    // strip the prefix anyway.
                    if e.winerror == initial_winerror {
                        path = spath;
                    }
                }
            }
        }
        Ok(path)
    }
}

/// `posixpath.realpath` (`_joinrealpath`); oracle test (symlinks, loops, NULs):
/// `tests/py_os_path_host_cases.rs` on Linux.
mod posix_real {
    use super::{PyException, path_to_string, posix};
    use crate::py_exception::OsApi;
    use std::collections::HashMap;

    pub(super) fn realpath(filename: &str) -> Result<String, PyException> {
        let mut seen = HashMap::new();
        let (path, _) = joinrealpath(String::new(), filename.to_owned(), &mut seen)?;
        super::abspath(&path)
    }

    fn joinrealpath(
        mut path: String,
        rest: String,
        seen: &mut HashMap<String, Option<String>>,
    ) -> Result<(String, bool), PyException> {
        let mut rest = rest;
        if posix::isabs(&rest) {
            rest = rest.get(1..).unwrap_or_default().to_owned();
            path = "/".to_owned();
        }
        while !rest.is_empty() {
            let (name, remainder) = match rest.split_once('/') {
                Some((n, r)) => (n.to_owned(), r.to_owned()),
                None => (rest.clone(), String::new()),
            };
            rest = remainder;
            if name.is_empty() || name == "." {
                continue;
            }
            if name == ".." {
                if path.is_empty() {
                    "..".clone_into(&mut path);
                } else {
                    let (head, nm) = posix::split(&path);
                    path = head;
                    if nm == ".." {
                        path = posix::join(&path, &["..", ".."]);
                    }
                }
                continue;
            }
            let newpath = posix::join(&path, &[name.as_str()]);
            // `os.lstat(newpath)`: an embedded NUL raises ValueError, which the
            // `except OSError` does not catch.
            if newpath.contains('\0') {
                return Err(crate::py_os::embedded_null_error("lstat"));
            }
            let is_link = super::islink(&newpath);
            if !is_link {
                path = newpath;
                continue;
            }
            if let Some(entry) = seen.get(&newpath) {
                if let Some(p) = entry {
                    path.clone_from(p);
                    continue;
                }
                return Ok((posix::join(&newpath, &[rest.as_str()]), false));
            }
            seen.insert(newpath.clone(), None);
            let target = std::fs::read_link(&newpath)
                .map(path_to_string)
                .map_err(|e| PyException::from_io(&e, Some(&newpath), OsApi::Crt))?;
            let (p, ok) = joinrealpath(path, target, seen)?;
            path = p;
            if !ok {
                return Ok((posix::join(&path, &[rest.as_str()]), false));
            }
            seen.insert(newpath, Some(path.clone()));
        }
        Ok((path, true))
    }
}

#[cfg(test)]
mod relpath_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn relpath_matches_ntpath() {
        assert_eq!(relpath("C:\\a\\b\\c.txt", "C:\\a").unwrap(), "b\\c.txt");
        assert_eq!(relpath("C:\\a", "C:\\a\\b").unwrap(), "..");
        assert_eq!(relpath("C:\\A\\x", "c:\\a").unwrap(), "x");
        assert_eq!(relpath("C:\\a", "C:\\a").unwrap(), ".");
        assert_eq!(relpath("", "C:\\a").unwrap_err().message, "no path specified");
        assert_eq!(relpath("D:\\a", "C:\\a").unwrap_err().message, "path is on mount 'D:', start on mount 'C:'");
    }

    #[cfg(not(windows))]
    #[test]
    fn relpath_matches_posixpath() {
        assert_eq!(relpath("/a/b/c.txt", "/a").unwrap(), "b/c.txt");
        assert_eq!(relpath("/a", "/a/b").unwrap(), "..");
        assert_eq!(relpath("/a", "/a").unwrap(), ".");
    }

    #[test]
    fn getmtime_of_missing_file_is_oserror() {
        assert!(getmtime("definitely-missing-cpact-file").unwrap_err().is_os_error());
    }
}
