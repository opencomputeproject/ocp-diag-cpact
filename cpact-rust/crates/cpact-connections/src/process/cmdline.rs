// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Command-line construction exactly as CPython's `subprocess` does it.
//!
//! * Windows: `Popen` hands a string to `CreateProcessW(executable, cmdline)` unchanged
//!   and a list through `list2cmdline`; with `shell=True` the line is wrapped in
//!   `%ComSpec% /c "..."` and an absolute `ComSpec` is also the `executable`
//!   ([`windows_create_process_args`]). Without an `executable`, Windows itself picks the
//!   program from the first token and searches for it (application dir, current dir,
//!   System32, System, Windows, PATH; `.exe` appended when there is no extension). Rust's
//!   `Command` resolves programs differently (no current-dir lookup), so
//!   [`resolve_windows_program`] reproduces the CreateProcess search and the rest of the
//!   line is passed with `raw_arg` untouched.
//!   Remaining difference (UNVERIFIED, documented): Rust always writes the resolved
//!   program *quoted* as argv[0] of the command line, Python writes the token as typed;
//!   the "application dir" is `cpact.exe`'s directory instead of `python.exe`'s; the
//!   CreateProcess fallback for unquoted program paths containing spaces is not reproduced.
//! * POSIX: `shell=True` runs `["/bin/sh", "-c", args...]`; a plain string without a
//!   shell is the program name.

use std::path::{Path, PathBuf};

use cpact_pyshim::py_os_path::nt;

use super::PopenArgs;
use crate::pyerr::{OsErrorClass, PyOsError};

/// Python `subprocess.list2cmdline` (MS C runtime quoting rules).
#[must_use]
pub fn list2cmdline<S: AsRef<str>>(seq: &[S]) -> String {
    let mut result = String::new();
    for arg in seq {
        let arg = arg.as_ref();
        let mut bs_buf = String::new();
        if !result.is_empty() {
            result.push(' ');
        }
        let needquote = arg.contains(' ') || arg.contains('\t') || arg.is_empty();
        if needquote {
            result.push('"');
        }
        for c in arg.chars() {
            match c {
                '\\' => bs_buf.push(c),
                '"' => {
                    result.push_str(&"\\".repeat(bs_buf.len().saturating_mul(2)));
                    bs_buf.clear();
                    result.push_str("\\\"");
                }
                _ => {
                    result.push_str(&bs_buf);
                    bs_buf.clear();
                    result.push(c);
                }
            }
        }
        result.push_str(&bs_buf);
        if needquote {
            result.push_str(&bs_buf);
            result.push('"');
        }
    }
    result
}

/// Split a Windows command line into the module token (quotes removed) and the raw
/// remainder after the whitespace that follows it (CreateProcess `lpApplicationName = NULL`).
#[must_use]
pub fn split_program_token(cmdline: &str) -> (String, String) {
    let line = cmdline.trim_start_matches([' ', '\t']);
    if let Some(after_quote) = line.strip_prefix('"') {
        match after_quote.split_once('"') {
            Some((token, rest)) => (token.to_owned(), rest.trim_start_matches([' ', '\t']).to_owned()),
            None => (after_quote.to_owned(), String::new()),
        }
    } else {
        match line.split_once([' ', '\t']) {
            Some((token, rest)) => (token.to_owned(), rest.trim_start_matches([' ', '\t']).to_owned()),
            None => (line.to_owned(), String::new()),
        }
    }
}

/// The program CreateProcess would start for `token`, or `None` (→ `[WinError 2]`).
#[must_use]
pub fn resolve_windows_program(token: &str, cwd: &Path) -> Option<PathBuf> {
    if token.is_empty() {
        return None;
    }
    let path = Path::new(token);
    let candidates = |p: &Path| -> Vec<PathBuf> {
        if p.extension().is_some() || token.ends_with('.') {
            vec![p.to_path_buf()]
        } else {
            let mut with_exe = p.as_os_str().to_owned();
            with_exe.push(".exe");
            vec![PathBuf::from(with_exe), p.to_path_buf()]
        }
    };
    let has_dir = token.contains(['\\', '/']) || token.contains(':');
    if has_dir {
        let base = if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) };
        return candidates(&base).into_iter().find(|c| c.is_file());
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        dirs.push(dir);
    }
    dirs.push(cwd.to_path_buf());
    if let Some(root) = std::env::var_os("SystemRoot") {
        let root = PathBuf::from(root);
        dirs.push(root.join("System32"));
        dirs.push(root.join("System"));
        dirs.push(root);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&paths));
    }
    dirs.iter().flat_map(|d| candidates(&d.join(path))).find(|c| c.is_file())
}

/// How the real impl should start the child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// Windows: resolved program + untouched remainder of the command line.
    Windows { token: String, rest: String },
    /// POSIX argv (`argv[0]` searched on `PATH` like `execvp`).
    Posix { argv: Vec<String> },
}

/// The `executable` and `args` the Windows `Popen._execute_child` passes to
/// `_winapi.CreateProcess`, with `os.environ.get(name)` answered by `getenv`.
///
/// Python reference: CPython v3.11.9 `Lib/subprocess.py` (`_execute_child`, Windows; the
/// `ComSpec` fallback is gh-101283):
/// ```python
/// args = list2cmdline(args)            # unless a str
/// if shell:
///     comspec = os.environ.get('ComSpec')
///     if not comspec:
///         system_root = os.environ.get('SystemRoot', '')
///         comspec = os.path.join(system_root, 'System32', 'cmd.exe')
///         if not os.path.isabs(comspec):
///             raise FileNotFoundError('shell not found: neither %ComSpec% nor %SystemRoot% is set')
///     if os.path.isabs(comspec):
///         executable = comspec
///     args = '{} /c "{}"'.format (comspec, args)
/// ```
///
/// # Errors
/// The `FileNotFoundError` above.
pub fn windows_create_process_args(
    args: &PopenArgs,
    shell: bool,
    getenv: impl Fn(&str) -> Option<String>,
) -> Result<(Option<String>, String), PyOsError> {
    let line = match args {
        PopenArgs::Str(s) => s.clone(),
        PopenArgs::List(l) => list2cmdline(l),
    };
    if !shell {
        return Ok((None, line));
    }
    let comspec = match getenv("ComSpec").filter(|c| !c.is_empty()) {
        Some(c) => c,
        None => {
            let system_root = getenv("SystemRoot").unwrap_or_default();
            let c = nt::join(&system_root, &["System32", "cmd.exe"]);
            if !nt::isabs(&c) {
                return Err(PyOsError::message(
                    OsErrorClass::FileNotFoundError,
                    "shell not found: neither %ComSpec% nor %SystemRoot% is set",
                ));
            }
            c
        }
    };
    let executable = nt::isabs(&comspec).then(|| comspec.clone());
    Ok((executable, format!("{comspec} /c \"{line}\"")))
}

/// Python `Popen._execute_child` argument handling for `args` + `shell`.
///
/// # Errors
/// Windows: the `FileNotFoundError` of [`windows_create_process_args`].
pub fn launch_for(args: &PopenArgs, shell: bool, windows: bool) -> Result<Launch, PyOsError> {
    if windows {
        windows_launch(args, shell, |name| std::env::var(name).ok())
    } else {
        let mut argv = match args {
            PopenArgs::Str(s) => vec![s.clone()],
            PopenArgs::List(l) => l.clone(),
        };
        if shell {
            let mut with_shell = vec!["/bin/sh".to_owned(), "-c".to_owned()];
            with_shell.append(&mut argv);
            argv = with_shell;
        }
        Ok(Launch::Posix { argv })
    }
}

/// The Windows [`Launch`] for `CreateProcess(executable, line)` from
/// [`windows_create_process_args`]: an `executable` is the program as given and the rest
/// of the line follows it; otherwise Windows takes the first token of the line.
///
/// # Errors
/// The `FileNotFoundError` of [`windows_create_process_args`].
pub fn windows_launch(args: &PopenArgs, shell: bool, getenv: impl Fn(&str) -> Option<String>) -> Result<Launch, PyOsError> {
    let (executable, line) = windows_create_process_args(args, shell, getenv)?;
    let (token, rest) = match executable {
        Some(exe) => {
            let rest = line.get(exe.len()..).unwrap_or_default().trim_start_matches([' ', '\t']).to_owned();
            (exe, rest)
        }
        None => split_program_token(&line),
    };
    Ok(Launch::Windows { token, rest })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list2cmdline_matches_cpython() {
        assert_eq!(list2cmdline(&["taskkill", "/F", "/T", "/PID", "123"]), "taskkill /F /T /PID 123");
        assert_eq!(list2cmdline(&["a b", "", "c\"d", "e\\\\\"f", "g\\"]), "\"a b\" \"\" c\\\"d e\\\\\\\\\\\"f g\\");
        assert_eq!(list2cmdline(&["x y\\"]), "\"x y\\\\\"");
    }

    #[test]
    fn token_split() {
        assert_eq!(split_program_token("cmd /c \"dir && echo\""), ("cmd".into(), "/c \"dir && echo\"".into()));
        assert_eq!(split_program_token("\"C:\\P F\\x.exe\" a"), ("C:\\P F\\x.exe".into(), "a".into()));
        assert_eq!(split_program_token("echo"), ("echo".into(), String::new()));
        // An unclosed quote takes the rest of the line as the program.
        assert_eq!(split_program_token(" \t\"C:\\P F\\x.exe a"), ("C:\\P F\\x.exe a".into(), String::new()));
    }

    #[test]
    fn posix_shell_wrapping() {
        assert_eq!(
            launch_for(&PopenArgs::Str("ls | wc".into()), true, false),
            Ok(Launch::Posix { argv: vec!["/bin/sh".into(), "-c".into(), "ls | wc".into()] })
        );
        assert_eq!(
            launch_for(&PopenArgs::List(vec!["sudo".into(), "-S".into()]), false, false),
            Ok(Launch::Posix { argv: vec!["sudo".into(), "-S".into()] })
        );
    }

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_owned())
    }

    #[test]
    fn windows_launch_program_and_rest() {
        let win = |t: &str, r: &str| Ok(Launch::Windows { token: t.into(), rest: r.into() });
        // No shell: Windows takes the first token of the line.
        assert_eq!(windows_launch(&PopenArgs::Str("prog  a b".into()), false, env(&[])), win("prog", "a b"));
        assert_eq!(
            windows_launch(&PopenArgs::List(vec!["C:\\P F\\x.exe".into(), "a b".into()]), false, env(&[])),
            win("C:\\P F\\x.exe", "\"a b\"")
        );
        // An absolute ComSpec is the executable, even with spaces.
        let spaced = [("ComSpec", "C:\\Program Files\\Shell\\cmd.exe")];
        assert_eq!(windows_launch(&PopenArgs::Str("ver".into()), true, env(&spaced)), win("C:\\Program Files\\Shell\\cmd.exe", "/c \"ver\""));
        // A relative ComSpec is searched for like any first token.
        assert_eq!(windows_launch(&PopenArgs::Str("ver".into()), true, env(&[("ComSpec", "cmd.exe")])), win("cmd.exe", "/c \"ver\""));
        let err = windows_launch(&PopenArgs::Str("ver".into()), true, env(&[])).unwrap_err();
        assert_eq!((err.class, err.to_string().as_str()), (OsErrorClass::FileNotFoundError, "shell not found: neither %ComSpec% nor %SystemRoot% is set"));
    }

    /// A scratch directory removed on drop.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolve_windows_program_search_rules() {
        let tmp = Scratch(std::env::temp_dir().join(format!("cpact_cmdline_{}", std::process::id())));
        let sub = tmp.0.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        for f in ["prog.exe", "prog", "plain", "tool.bat"] {
            std::fs::write(sub.join(f), "").unwrap();
        }
        let unique = format!("cpact_local_prog_{}", std::process::id());
        std::fs::write(tmp.0.join(format!("{unique}.exe")), "").unwrap();
        let cwd = tmp.0.as_path();
        assert_eq!(resolve_windows_program("", cwd), None);
        // A token with a directory part: relative to cwd, `.exe` tried first.
        assert_eq!(resolve_windows_program("sub/prog", cwd), Some(cwd.join("sub/prog.exe")));
        assert_eq!(resolve_windows_program("sub/plain", cwd), Some(cwd.join("sub/plain")));
        assert_eq!(resolve_windows_program("sub/tool.bat", cwd), Some(cwd.join("sub/tool.bat")));
        // A trailing dot means "no extension": no `.exe` is appended.
        assert_eq!(resolve_windows_program("sub/nothing.", cwd), None);
        let absolute = sub.join("prog").to_string_lossy().into_owned();
        assert_eq!(resolve_windows_program(&absolute, Path::new("/elsewhere")), Some(sub.join("prog.exe")));
        // A bare name: found in the current directory (after the application directory).
        assert_eq!(resolve_windows_program(&unique, cwd), Some(cwd.join(format!("{unique}.exe"))));
        assert_eq!(resolve_windows_program("definitely-not-a-program-xyz", cwd), None);
    }

    #[cfg(windows)]
    #[test]
    fn resolves_cmd_from_system32() {
        let cwd = std::env::current_dir().unwrap();
        let p = resolve_windows_program("cmd", &cwd).unwrap();
        assert!(p.to_string_lossy().to_ascii_lowercase().ends_with("cmd.exe"));
        assert!(resolve_windows_program("definitely-not-a-program-xyz", &cwd).is_none());
    }
}
