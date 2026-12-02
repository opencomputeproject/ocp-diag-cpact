// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Real process boundary over `std::process`.
//!
//! * Timeouts: `try_wait` polling with CPython's POSIX back-off (0.5 ms doubling to 50 ms).
//! * Pipes: drained by reader threads in `communicate`, like CPython on Windows.
//! * Windows: `creation_flags` = the caller's `creationflags`; the command line goes to
//!   CreateProcess untouched via `raw_arg` (see [`super::cmdline`]).
//! * POSIX: `start_new_session=True` calls `setsid()` in the child before `exec`, as
//!   CPython's `_posixsubprocess` does (the child leads a new session and process group,
//!   without a controlling terminal; verified against the Linux oracle, `local_cases`
//!   `lnx_sync_basic/new_session`). `os.getpgid`, `os.getpgrp` and `os.killpg` are the
//!   libc calls, with `OSError` from `errno`. These are the module's only `unsafe` FFI
//!   calls (`libc`, already used by `console.rs`).

use std::io::{Read, Write};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::cmdline::{Launch, launch_for};
use super::{
    Communicated, CommunicateError, CompletedProcess, OutputSpec, Popen, PopenArgs, PopenError, PopenSpec, ProcessApi,
    PyNum, RunError, RunSpec, Signal, StdinError, StdinSpec, TimeoutExpired, WaitError, cpython_wait_limit,
    encode_stdin_text, finish_text_reads,
};
use crate::pyerr::{OsErrorClass, PyOsError};
use cpact_pyshim::value::PyValue;

/// `subprocess` / `os` over the operating system.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealProcessApi;

impl RealProcessApi {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn stdio_for_output(spec: OutputSpec) -> Stdio {
    match spec {
        OutputSpec::Pipe => Stdio::piped(),
        OutputSpec::DevNull => Stdio::null(),
        OutputSpec::File { file, .. } => Stdio::from(file),
    }
}

/// Python's `returncode` for an exit status: the DWORD exit code on Windows (never
/// negative), `-signal` for a signalled POSIX child.
#[must_use]
pub fn py_returncode(status: ExitStatus) -> i64 {
    #[cfg(windows)]
    {
        status.code().map_or(-1, |c| i64::from(u32::from_ne_bytes(c.to_ne_bytes())))
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        match (status.code(), status.signal()) {
            (Some(c), _) => i64::from(c),
            (None, Some(sig)) => i64::from(sig).saturating_neg(),
            (None, None) => -1,
        }
    }
}

fn build_command(spec: &PopenSpec) -> Result<Command, PopenError> {
    match launch_for(&spec.args, spec.shell, cfg!(windows))? {
        Launch::Windows { token, rest } => {
            let cwd = std::env::current_dir().map_err(|e| PyOsError::from_io(&e, None))?;
            let Some(program) = super::cmdline::resolve_windows_program(&token, &cwd) else {
                // CreateProcess: ERROR_FILE_NOT_FOUND, no filename attached.
                return Err(PyOsError::from_io(&std::io::Error::from_raw_os_error(2), None).into());
            };
            let cmd = Command::new(program);
            #[cfg(windows)]
            let cmd = {
                use std::os::windows::process::CommandExt;
                let mut cmd = cmd;
                if !rest.is_empty() {
                    cmd.raw_arg(&rest);
                }
                cmd.creation_flags(spec.creationflags);
                cmd
            };
            #[cfg(not(windows))]
            {
                let _ = rest;
            }
            Ok(cmd)
        }
        Launch::Posix { argv } => {
            let mut it = argv.into_iter();
            let program = it.next().unwrap_or_default();
            let mut cmd = Command::new(program);
            cmd.args(it);
            #[cfg(unix)]
            {
                if spec.start_new_session {
                    posix::new_session_in_child(&mut cmd);
                }
            }
            Ok(cmd)
        }
    }
}

fn spawn_error(err: &std::io::Error, args: &PopenArgs, shell: bool) -> PopenError {
    if cfg!(windows) {
        return PyOsError::from_io(err, None).into();
    }
    // POSIX: CPython attaches `orig_executable` (args[0], or /bin/sh with shell=True).
    let exe = if shell {
        "/bin/sh".to_owned()
    } else {
        match args {
            PopenArgs::Str(s) => s.clone(),
            PopenArgs::List(l) => l.first().cloned().unwrap_or_default(),
        }
    };
    PyOsError::from_io(err, Some(&exe)).into()
}

/// A running child (`subprocess.Popen`).
#[derive(Debug)]
pub struct RealPopen {
    args: PopenArgs,
    pid: u32,
    text: bool,
    child: Mutex<Child>,
    returncode: Mutex<Option<i64>>,
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Mutex<Option<ChildStdout>>,
    stderr: Mutex<Option<ChildStderr>>,
    stdout_piped: bool,
    stderr_piped: bool,
}

impl RealPopen {
    fn spawn(spec: PopenSpec) -> Result<Self, PopenError> {
        let mut cmd = build_command(&spec)?;
        cmd.stdin(match spec.stdin {
            StdinSpec::Inherit => Stdio::inherit(),
            StdinSpec::DevNull => Stdio::null(),
            StdinSpec::Pipe => Stdio::piped(),
        });
        let stdout_piped = matches!(spec.stdout, OutputSpec::Pipe);
        let stderr_piped = matches!(spec.stderr, OutputSpec::Pipe);
        cmd.stdout(stdio_for_output(spec.stdout));
        cmd.stderr(stdio_for_output(spec.stderr));
        let mut child = cmd.spawn().map_err(|e| spawn_error(&e, &spec.args, spec.shell))?;
        Ok(Self {
            args: spec.args,
            pid: child.id(),
            text: spec.text,
            stdin: Mutex::new(child.stdin.take()),
            stdout: Mutex::new(child.stdout.take()),
            stderr: Mutex::new(child.stderr.take()),
            child: Mutex::new(child),
            returncode: Mutex::new(None),
            stdout_piped,
            stderr_piped,
        })
    }

    fn try_reap(&self) -> Option<i64> {
        let mut rc = lock(&self.returncode);
        if rc.is_some() {
            return *rc;
        }
        if let Ok(Some(status)) = lock(&self.child).try_wait() {
            *rc = Some(py_returncode(status));
        }
        *rc
    }

    /// Poll until the child exits (`Some(returncode)`) or `limit` elapses (`None`;
    /// `limit = None` waits forever).
    fn wait_for(&self, limit: Option<Duration>) -> Option<i64> {
        let deadline = limit.and_then(|d| Instant::now().checked_add(d));
        let mut delay = Duration::from_micros(500);
        loop {
            if let Some(rc) = self.try_reap() {
                return Some(rc);
            }
            if limit.is_some() && deadline.is_some_and(|d| Instant::now() >= d) {
                return None;
            }
            let sleep = deadline.map_or(delay, |d| delay.min(d.saturating_duration_since(Instant::now())));
            std::thread::sleep(sleep);
            delay = delay.saturating_mul(2).min(Duration::from_millis(50));
        }
    }
}

/// A pipe drained on its own thread: the bytes, or the read error.
type Reader = JoinHandle<std::io::Result<Vec<u8>>>;

fn read_all<R: Read + Send + 'static>(pipe: Option<R>) -> Option<Reader> {
    let mut pipe = pipe?;
    Some(std::thread::spawn(move || {
        let mut buf = Vec::new();
        pipe.read_to_end(&mut buf).map(|_| buf)
    }))
}

/// The reader's result; a reader thread that died (cannot happen: no panics) reads as empty.
fn join_reader(h: Option<Reader>) -> Option<Result<Vec<u8>, PyOsError>> {
    h.map(|h| match h.join() {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(e)) => Err(PyOsError::from_io(&e, None)),
        Err(_) => Ok(Vec::new()),
    })
}

impl Popen for RealPopen {
    fn args(&self) -> &PopenArgs {
        &self.args
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn returncode(&self) -> Option<i64> {
        *lock(&self.returncode)
    }

    fn poll(&self) -> Option<i64> {
        self.try_reap()
    }

    fn wait(&self, timeout: &PyValue) -> Result<i64, WaitError> {
        let limit = cpython_wait_limit(timeout, cfg!(windows)).map_err(WaitError::Py)?;
        self.wait_for(limit).ok_or_else(|| WaitError::Timeout { cmd: self.args.clone(), timeout: timeout.clone() })
    }

    fn kill(&self) -> Result<(), PyOsError> {
        if self.returncode().is_some() {
            return Ok(());
        }
        let result = lock(&self.child).kill();
        match result {
            Ok(()) => Ok(()),
            // Already exited (Python ignores the "access denied" of a dead process).
            Err(_) if self.try_reap().is_some() => Ok(()),
            Err(e) => Err(PyOsError::from_io(&e, None)),
        }
    }

    fn has_stdin(&self) -> bool {
        lock(&self.stdin).is_some()
    }

    fn stdin_write(&self, text: &str) -> Result<(), StdinError> {
        let mut guard = lock(&self.stdin);
        let pipe = guard.as_mut().ok_or(StdinError::NotAPipe)?;
        let bytes = encode_stdin_text(text)?;
        pipe.write_all(&bytes).and_then(|()| pipe.flush()).map_err(|e| PyOsError::from_io(&e, None))?;
        Ok(())
    }

    fn stdin_close(&self) -> Result<(), StdinError> {
        drop(lock(&self.stdin).take());
        Ok(())
    }

    fn communicate(&self, input: Option<&str>) -> Result<Communicated, CommunicateError> {
        if !self.text && (self.stdout_piped || self.stderr_piped) {
            return Err(CommunicateError::BytesMode);
        }
        let out_reader = read_all(lock(&self.stdout).take());
        let err_reader = read_all(lock(&self.stderr).take());
        if let Some(mut pipe) = lock(&self.stdin).take() {
            if let Some(text) = input.filter(|t| !t.is_empty()) {
                let bytes = encode_stdin_text(text)?;
                if let Err(e) = pipe.write_all(&bytes).and_then(|()| pipe.flush()) {
                    // `_stdin_write` ignores BrokenPipeError and EINVAL; anything else raises.
                    let py = PyOsError::from_io(&e, None);
                    if py.class != OsErrorClass::BrokenPipeError && py.errno != Some(22) {
                        return Err(py.into());
                    }
                }
            }
            drop(pipe);
        }
        let stdout = join_reader(out_reader);
        let stderr = join_reader(err_reader);
        // No timeout: cannot fail.
        let _ = self.wait_for(None);
        finish_text_reads(
            if self.stdout_piped { Some(stdout.unwrap_or_else(|| Ok(Vec::new()))) } else { None },
            if self.stderr_piped { Some(stderr.unwrap_or_else(|| Ok(Vec::new()))) } else { None },
        )
    }
}

impl ProcessApi for RealProcessApi {
    fn popen(&self, spec: PopenSpec) -> Result<Arc<dyn Popen>, PopenError> {
        Ok(Arc::new(RealPopen::spawn(spec)?))
    }

    fn run(&self, spec: RunSpec) -> Result<CompletedProcess, RunError> {
        let args = spec.args.clone();
        let process = RealPopen::spawn(PopenSpec {
            args: spec.args,
            shell: false,
            stdin: StdinSpec::Inherit,
            stdout: spec.stdout,
            stderr: spec.stderr,
            text: false,
            creationflags: 0,
            start_new_session: false,
        })?;
        match process.wait_for(spec.timeout.map(PyNum::as_duration)) {
            Some(returncode) => Ok(CompletedProcess { args, returncode }),
            None => {
                // subprocess.run: kill, reap, re-raise.
                let _ = process.kill();
                let _ = process.wait_for(None);
                Err(TimeoutExpired { cmd: args, timeout: spec.timeout.unwrap_or(PyNum::Int(0)) }.into())
            }
        }
    }

    fn getpgid(&self, pid: u32) -> Result<i64, PyOsError> {
        posix::getpgid(pid)
    }

    fn getpgrp(&self) -> i64 {
        posix::getpgrp()
    }

    fn killpg(&self, pgid: i64, sig: Signal) -> Result<(), PyOsError> {
        posix::killpg(pgid, sig)
    }
}

/// `os.getpgid` / `os.getpgrp` / `os.killpg` and `start_new_session` (POSIX only; the
/// Windows `os` module has none of them).
mod posix {
    use super::{PyOsError, Signal};
    #[cfg(not(unix))]
    use crate::pyerr::OsErrorClass;

    /// `start_new_session=True`: `setsid()` in the child between `fork` and `exec`
    /// (CPython `_posixsubprocess.child_exec`; a failure is reported to the parent, which
    /// raises it from `Popen()`).
    #[cfg(unix)]
    pub(super) fn new_session_in_child(cmd: &mut std::process::Command) {
        use std::os::unix::process::CommandExt as _;
        /// Runs in the forked child before `exec`.
        fn setsid_hook() -> std::io::Result<()> {
            #[expect(unsafe_code, reason = "POSIX FFI: setsid has no safe std equivalent")]
            // SAFETY: setsid(2) takes no arguments, accesses no memory and is
            // async-signal-safe (allowed between fork and exec).
            let rc = unsafe { libc::setsid() };
            if rc == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        }
        #[expect(unsafe_code, reason = "std's pre_exec hook is unsafe by contract")]
        // SAFETY: `setsid_hook` only calls setsid(2) and reads errno: async-signal-safe,
        // no allocation, no locks and no state shared with the parent.
        unsafe {
            cmd.pre_exec(setsid_hook);
        }
    }

    /// `os.getpgid(pid)`.
    #[cfg(unix)]
    pub(super) fn getpgid(pid: u32) -> Result<i64, PyOsError> {
        // A pid from a spawned child always fits pid_t; out of range reads as ESRCH.
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return Err(PyOsError::from_io(&std::io::Error::from_raw_os_error(libc::ESRCH), None));
        };
        #[expect(unsafe_code, reason = "POSIX FFI: getpgid has no safe std equivalent")]
        // SAFETY: getpgid(2) takes the pid by value and accesses no memory.
        let pgid = unsafe { libc::getpgid(pid) };
        if pgid < 0 { Err(PyOsError::from_io(&std::io::Error::last_os_error(), None)) } else { Ok(i64::from(pgid)) }
    }

    /// `os.getpgrp()` (cannot fail).
    #[cfg(unix)]
    pub(super) fn getpgrp() -> i64 {
        #[expect(unsafe_code, reason = "POSIX FFI: getpgrp has no safe std equivalent")]
        // SAFETY: getpgrp(2) takes no arguments, accesses no memory and always succeeds.
        let pgrp = unsafe { libc::getpgrp() };
        i64::from(pgrp)
    }

    /// `os.killpg(pgid, sig)`.
    #[cfg(unix)]
    pub(super) fn killpg(pgid: i64, sig: Signal) -> Result<(), PyOsError> {
        let signal = match sig {
            Signal::Kill => libc::SIGKILL,
        };
        // CPACT passes a pgid from os.getpgid; out of range reads as ESRCH.
        let Ok(pgid) = libc::pid_t::try_from(pgid) else {
            return Err(PyOsError::from_io(&std::io::Error::from_raw_os_error(libc::ESRCH), None));
        };
        #[expect(unsafe_code, reason = "POSIX FFI: killpg has no safe std equivalent")]
        // SAFETY: killpg(3) takes two integers by value and accesses no memory.
        let rc = unsafe { libc::killpg(pgid, signal) };
        if rc == 0 { Ok(()) } else { Err(PyOsError::from_io(&std::io::Error::last_os_error(), None)) }
    }

    #[cfg(not(unix))]
    pub(super) fn getpgid(_pid: u32) -> Result<i64, PyOsError> {
        Err(PyOsError::message(OsErrorClass::OSError, "module 'os' has no attribute 'getpgid'"))
    }

    #[cfg(not(unix))]
    pub(super) fn getpgrp() -> i64 {
        0
    }

    #[cfg(not(unix))]
    pub(super) fn killpg(_pgid: i64, _sig: Signal) -> Result<(), PyOsError> {
        Err(PyOsError::message(OsErrorClass::OSError, "module 'os' has no attribute 'killpg'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, OutputKind};

    fn shell_cmd(cmd: &str) -> (PopenArgs, bool) {
        if cfg!(windows) { (PopenArgs::Str(format!("cmd /c \"{cmd}\"")), false) } else { (PopenArgs::Str(cmd.to_owned()), true) }
    }

    fn spec(cmd: &str, stdin: StdinSpec) -> PopenSpec {
        let (args, shell) = shell_cmd(cmd);
        PopenSpec {
            args,
            shell,
            stdin,
            stdout: OutputSpec::Pipe,
            stderr: OutputSpec::Pipe,
            text: true,
            creationflags: if cfg!(windows) { CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP } else { 0 },
            start_new_session: !cfg!(windows),
        }
    }

    fn sleep_cmd(secs: u32) -> String {
        if cfg!(windows) { format!("ping -n {} 127.0.0.1 > nul", secs.saturating_add(1)) } else { format!("sleep {secs}") }
    }

    #[test]
    fn echo_through_pipes() {
        let api = RealProcessApi::new();
        let p = api.popen(spec("echo hello&& echo err 1>&2", StdinSpec::DevNull)).unwrap();
        assert!(p.pid() > 0);
        let out = p.communicate(None).unwrap();
        assert_eq!(out.stdout.as_deref(), Some("hello\n"));
        assert_eq!(out.stderr.as_deref().map(str::trim_end), Some("err"));
        assert_eq!(p.returncode(), Some(0));
        assert_eq!(p.poll(), Some(0));
    }

    #[test]
    fn exit_code_and_stdin_input() {
        let api = RealProcessApi::new();
        let cmd = if cfg!(windows) { "findstr x" } else { "grep x" };
        let p = api.popen(spec(cmd, StdinSpec::Pipe)).unwrap();
        assert!(p.has_stdin());
        let out = p.communicate(Some("axb\nc\n")).unwrap();
        assert_eq!(out.stdout.as_deref(), Some("axb\n"));
        assert_eq!(p.returncode(), Some(0));
        let p = api.popen(spec("exit 3", StdinSpec::DevNull)).unwrap();
        assert_eq!(p.wait(&PyValue::None).unwrap(), 3);
    }

    #[test]
    fn wait_timeout_then_kill_tree() {
        let api = RealProcessApi::new();
        let p = api.popen(spec(&sleep_cmd(30), StdinSpec::DevNull)).unwrap();
        let err = p.wait(&PyValue::Float(0.2)).unwrap_err();
        assert!(err.to_string().ends_with("timed out after 0.2 seconds"), "{err}");
        assert_eq!(p.poll(), None);
        if cfg!(windows) {
            let r = api
                .run(RunSpec {
                    args: PopenArgs::List(vec!["taskkill".into(), "/F".into(), "/T".into(), "/PID".into(), p.pid().to_string()]),
                    stdout: OutputSpec::DevNull,
                    stderr: OutputSpec::DevNull,
                    timeout: Some(PyNum::Int(30)),
                })
                .unwrap();
            assert_eq!(r.returncode, 0);
            assert_eq!(r.args.to_string(), format!("['taskkill', '/F', '/T', '/PID', '{}']", p.pid()));
        } else {
            let pgid = api.getpgid(p.pid()).unwrap();
            assert_eq!(pgid, i64::from(p.pid()));
            assert_ne!(pgid, api.getpgrp());
            api.killpg(pgid, Signal::Kill).unwrap();
        }
        let _ = p.kill();
        let rc = p.wait(&PyValue::Int(10)).unwrap();
        assert_eq!(rc, crate::process::KILLED_RETURNCODE);
        // The grandchild (ping/sleep) is gone too: communicate returns promptly.
        let out = p.communicate(None).unwrap();
        assert_eq!(out.stdout.as_deref(), Some(""));
    }

    #[test]
    fn run_timeout_kills_and_raises() {
        let api = RealProcessApi::new();
        let args = if cfg!(windows) {
            PopenArgs::List(vec!["ping".into(), "-n".into(), "30".into(), "127.0.0.1".into()])
        } else {
            PopenArgs::List(vec!["sleep".into(), "30".into()])
        };
        let start = Instant::now();
        let err = api
            .run(RunSpec { args, stdout: OutputSpec::DevNull, stderr: OutputSpec::DevNull, timeout: Some(PyNum::Float(0.3)) })
            .unwrap_err();
        assert!(matches!(err, RunError::Timeout(_)));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn missing_program_is_python_file_not_found() {
        let api = RealProcessApi::new();
        let s = PopenSpec {
            args: PopenArgs::Str("definitely-not-a-program-xyz --flag".into()),
            shell: false,
            stdin: StdinSpec::DevNull,
            stdout: OutputSpec::Pipe,
            stderr: OutputSpec::Pipe,
            text: true,
            creationflags: 0,
            start_new_session: false,
        };
        let err = api.popen(s).err().unwrap();
        if cfg!(windows) {
            assert_eq!(err.to_string(), "[WinError 2] The system cannot find the file specified");
        } else {
            assert_eq!(err.to_string(), "[Errno 2] No such file or directory: 'definitely-not-a-program-xyz --flag'");
        }
    }

    #[test]
    fn file_redirection_keeps_output() {
        let dir = std::env::temp_dir().join(format!("cpact_proc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out_path = dir.join("stdout.log");
        let err_path = dir.join("stderr.log");
        let (args, shell) = shell_cmd("echo to-file");
        let s = PopenSpec {
            args,
            shell,
            stdin: StdinSpec::DevNull,
            stdout: OutputSpec::File { path: out_path.clone(), file: std::fs::File::create(&out_path).unwrap() },
            stderr: OutputSpec::File { path: err_path.clone(), file: std::fs::File::create(&err_path).unwrap() },
            text: false,
            creationflags: if cfg!(windows) { CREATE_NEW_PROCESS_GROUP } else { 0 },
            start_new_session: !cfg!(windows),
        };
        assert_eq!(s.key().stdout, OutputKind::File);
        let p = RealProcessApi::new().popen(s).unwrap();
        assert_eq!(p.wait(&PyValue::Int(30)).unwrap(), 0);
        let text = std::fs::read_to_string(&out_path).unwrap();
        assert_eq!(text.trim_end(), "to-file");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn taskkill_kills_grandchildren() {
        // cmd -> ping: killing only cmd would leave ping holding the pipe open.
        let api = RealProcessApi::new();
        let p = api.popen(spec("ping -n 30 127.0.0.1 > nul & echo done", StdinSpec::DevNull)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let r = api
            .run(RunSpec {
                args: PopenArgs::List(vec!["taskkill".into(), "/F".into(), "/T".into(), "/PID".into(), p.pid().to_string()]),
                stdout: OutputSpec::DevNull,
                stderr: OutputSpec::DevNull,
                timeout: Some(PyNum::Int(30)),
            })
            .unwrap();
        assert_eq!(r.returncode, 0);
        let start = Instant::now();
        let out = p.communicate(None).unwrap();
        assert!(start.elapsed() < Duration::from_secs(10), "pipe stayed open: grandchild survived");
        assert!(!out.stdout.unwrap_or_default().contains("done"));
    }
}
