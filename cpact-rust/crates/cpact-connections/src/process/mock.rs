// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Scripted, multi-step process double (pitfall P28: nothing finishes in one step).
//!
//! A [`ProcessScript`] says what a child does: its output, its exit code, and after how
//! many `poll()` calls it exits (`None` = runs until killed, for timeout paths). The same
//! machinery backs [`super::replay::ReplayProcessApi`].

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::{
    Communicated, CommunicateError, CompletedProcess, KILLED_RETURNCODE, OutputKind, OutputSpec, Popen, PopenArgs,
    PopenError, PopenKey, PopenSpec, ProcessApi, PyNum, RunError, RunSpec, Signal, StdinError, StdinSpec,
    TimeoutExpired, WaitError, encode_stdin_text, finish_text_streams, timeout_operand,
};
use crate::capture::{CapturedBytes, ReplayMiss};
use crate::pyerr::PyOsError;
use cpact_pyshim::value::PyValue;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Behaviour of one scripted child.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ProcessScript {
    /// `process.pid` (auto-assigned when absent).
    #[serde(default)]
    pub pid: Option<u32>,
    /// `Popen(...)` raises this instead of starting a child.
    #[serde(default)]
    pub popen_error: Option<PyOsError>,
    /// Exit code once the child exits on its own.
    #[serde(default)]
    pub returncode: i64,
    /// Bytes the child writes to stdout (pipe or file).
    #[serde(default)]
    pub stdout: CapturedBytes,
    /// Bytes the child writes to stderr (pipe or file).
    #[serde(default)]
    pub stderr: CapturedBytes,
    /// `poll()` answers `None` this many times, then the child has exited.
    /// `None`: the child never exits on its own (only `kill()` ends it).
    #[serde(default)]
    pub exit_after_polls: Option<u32>,
    /// Writing to stdin raises this (e.g. `BrokenPipeError`).
    #[serde(default)]
    pub stdin_error: Option<PyOsError>,
}

impl ProcessScript {
    /// A child that exits with `returncode` after `polls` unanswered polls.
    #[must_use]
    pub fn exits(returncode: i64, stdout: &str, stderr: &str, polls: u32) -> Self {
        Self {
            returncode,
            stdout: stdout.into(),
            stderr: stderr.into(),
            exit_after_polls: Some(polls),
            ..Self::default()
        }
    }

    /// A child that runs until killed (writes `stdout` first).
    #[must_use]
    pub fn hangs(stdout: &str) -> Self {
        Self { stdout: stdout.into(), exit_after_polls: None, ..Self::default() }
    }

    /// `Popen` raises `err`.
    #[must_use]
    pub fn fails(err: PyOsError) -> Self {
        Self { popen_error: Some(err), ..Self::default() }
    }
}

#[derive(Debug)]
struct MockState {
    polls_left: Option<u32>,
    returncode: Option<i64>,
    killed: bool,
    stdin_open: bool,
    stdin: Vec<u8>,
}

/// A scripted `Popen` object.
#[derive(Debug)]
pub struct MockPopen {
    args: PopenArgs,
    key: PopenKey,
    pid: u32,
    script: ProcessScript,
    state: Mutex<MockState>,
}

impl MockPopen {
    /// Start a scripted child: file targets receive the scripted bytes right away
    /// (a killed child keeps its partial output, as with real files).
    #[must_use]
    pub fn start(spec: PopenSpec, script: ProcessScript, pid: u32) -> Self {
        let key = spec.key();
        for (target, bytes) in [(spec.stdout, &script.stdout), (spec.stderr, &script.stderr)] {
            if let OutputSpec::File { mut file, .. } = target {
                let _ = file.write_all(&bytes.0);
            }
        }
        Self {
            args: spec.args,
            key,
            pid,
            state: Mutex::new(MockState {
                polls_left: script.exit_after_polls,
                returncode: None,
                killed: false,
                stdin_open: spec.stdin == StdinSpec::Pipe,
                stdin: Vec::new(),
            }),
            script,
        }
    }

    /// The request key this child was started with.
    #[must_use]
    pub fn key(&self) -> &PopenKey {
        &self.key
    }

    /// Everything written to stdin (sudo password injection checks).
    #[must_use]
    pub fn stdin_written(&self) -> Vec<u8> {
        lock(&self.state).stdin.clone()
    }

    /// Whether `kill()` (or `killpg`) reached the child before it exited.
    #[must_use]
    pub fn was_killed(&self) -> bool {
        lock(&self.state).killed
    }

    pub(crate) fn kill_group(&self) {
        let mut st = lock(&self.state);
        if st.returncode.is_none() {
            st.killed = true;
        }
    }

    fn step(&self) -> Option<i64> {
        let mut st = lock(&self.state);
        if st.returncode.is_some() {
            return st.returncode;
        }
        if st.killed {
            st.returncode = Some(KILLED_RETURNCODE);
        } else {
            match st.polls_left {
                Some(0) => st.returncode = Some(self.script.returncode),
                Some(n) => st.polls_left = Some(n.saturating_sub(1)),
                None => {}
            }
        }
        st.returncode
    }

    /// Step the script until the child exits (`Some(returncode)`) or `limit` elapses
    /// (`None`; `limit = None` waits for the script).
    pub(crate) fn wait_for(&self, limit: Option<Duration>) -> Option<i64> {
        let deadline = limit.and_then(|d| Instant::now().checked_add(d));
        loop {
            if let Some(rc) = self.step() {
                return Some(rc);
            }
            if limit.is_some() && deadline.is_some_and(|d| Instant::now() >= d) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Popen for MockPopen {
    fn args(&self) -> &PopenArgs {
        &self.args
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn returncode(&self) -> Option<i64> {
        lock(&self.state).returncode
    }

    fn poll(&self) -> Option<i64> {
        self.step()
    }

    fn wait(&self, timeout: &PyValue) -> Result<i64, WaitError> {
        // A scripted double: `None` waits for the script, a number is a real-time limit
        // (negative/NaN = check once), anything else times out at once.
        let limit = match timeout {
            PyValue::None => None,
            other => Some(
                timeout_operand(other)
                    .ok()
                    .and_then(|s| Duration::try_from_secs_f64(s).ok().or((s > 0.0).then_some(Duration::MAX)))
                    .unwrap_or(Duration::ZERO),
            ),
        };
        self.wait_for(limit).ok_or_else(|| WaitError::Timeout { cmd: self.args.clone(), timeout: timeout.clone() })
    }

    fn kill(&self) -> Result<(), PyOsError> {
        self.kill_group();
        Ok(())
    }

    fn has_stdin(&self) -> bool {
        lock(&self.state).stdin_open
    }

    fn stdin_write(&self, text: &str) -> Result<(), StdinError> {
        let mut st = lock(&self.state);
        if !st.stdin_open {
            return Err(StdinError::NotAPipe);
        }
        if let Some(e) = &self.script.stdin_error {
            return Err(StdinError::Os(e.clone()));
        }
        let bytes = encode_stdin_text(text)?;
        st.stdin.extend_from_slice(&bytes);
        Ok(())
    }

    fn stdin_close(&self) -> Result<(), StdinError> {
        lock(&self.state).stdin_open = false;
        Ok(())
    }

    fn communicate(&self, input: Option<&str>) -> Result<Communicated, CommunicateError> {
        let piped = |k: OutputKind| k == OutputKind::Pipe;
        if !self.key.text && (piped(self.key.stdout) || piped(self.key.stderr)) {
            return Err(CommunicateError::BytesMode);
        }
        {
            let mut st = lock(&self.state);
            if st.stdin_open {
                if let Some(text) = input.filter(|t| !t.is_empty()) {
                    let bytes = encode_stdin_text(text)?;
                    st.stdin.extend_from_slice(&bytes);
                }
                st.stdin_open = false;
            }
        }
        let _ = self.wait_for(None);
        finish_text_streams(
            piped(self.key.stdout).then_some(self.script.stdout.0.as_slice()),
            piped(self.key.stderr).then_some(self.script.stderr.0.as_slice()),
        )
    }
}

/// Scripted `subprocess`/`os` double. Scripts are matched by `str(args)` in FIFO order,
/// falling back to the default script.
#[derive(Debug)]
pub struct MockProcessApi {
    scripts: Mutex<IndexMap<String, VecDeque<ProcessScript>>>,
    default: Mutex<Option<ProcessScript>>,
    spawned: Mutex<Vec<Arc<MockPopen>>>,
    next_pid: AtomicU32,
}

impl Default for MockProcessApi {
    fn default() -> Self {
        Self::new()
    }
}

impl MockProcessApi {
    #[must_use]
    pub fn new() -> Self {
        Self {
            scripts: Mutex::new(IndexMap::new()),
            default: Mutex::new(None),
            spawned: Mutex::new(Vec::new()),
            next_pid: AtomicU32::new(4242),
        }
    }

    /// Queue `script` for the next call whose `str(args)` equals `args`.
    pub fn expect(&self, args: &str, script: ProcessScript) -> &Self {
        lock(&self.scripts).entry(args.to_owned()).or_default().push_back(script);
        self
    }

    /// Script used when nothing specific is queued.
    pub fn set_default(&self, script: ProcessScript) -> &Self {
        *lock(&self.default) = Some(script);
        self
    }

    /// Every child started so far, in order.
    #[must_use]
    pub fn spawned(&self) -> Vec<Arc<MockPopen>> {
        lock(&self.spawned).clone()
    }

    fn script_for(&self, args: &PopenArgs) -> Result<ProcessScript, ReplayMiss> {
        let shown = args.to_string();
        if let Some(s) = lock(&self.scripts).get_mut(&shown).and_then(VecDeque::pop_front) {
            return Ok(s);
        }
        lock(&self.default).clone().ok_or(ReplayMiss { boundary: "process (mock)".to_owned(), key: shown })
    }

    fn start(&self, spec: PopenSpec, script: ProcessScript) -> Result<Arc<MockPopen>, PopenError> {
        if let Some(e) = &script.popen_error {
            return Err(PopenError::Os(e.clone()));
        }
        let pid = script.pid.unwrap_or_else(|| self.next_pid.fetch_add(1, Ordering::Relaxed));
        let p = Arc::new(MockPopen::start(spec, script, pid));
        lock(&self.spawned).push(Arc::clone(&p));
        Ok(p)
    }
}

/// `subprocess.run` over a scripted child (shared by mock and replay).
pub(crate) fn run_scripted(
    spec: RunSpec,
    start: impl FnOnce(PopenSpec) -> Result<Arc<MockPopen>, PopenError>,
) -> Result<CompletedProcess, RunError> {
    let args = spec.args.clone();
    let p = start(PopenSpec {
        args: spec.args,
        shell: false,
        stdin: StdinSpec::Inherit,
        stdout: spec.stdout,
        stderr: spec.stderr,
        text: false,
        creationflags: 0,
        start_new_session: false,
    })?;
    match p.wait_for(spec.timeout.map(PyNum::as_duration)) {
        Some(returncode) => Ok(CompletedProcess { args, returncode }),
        None => {
            let _ = p.kill();
            let _ = p.wait_for(None);
            Err(TimeoutExpired { cmd: args, timeout: spec.timeout.unwrap_or(PyNum::Int(0)) }.into())
        }
    }
}

impl ProcessApi for MockProcessApi {
    fn popen(&self, spec: PopenSpec) -> Result<Arc<dyn Popen>, PopenError> {
        let script = self.script_for(&spec.args)?;
        Ok(self.start(spec, script)?)
    }

    fn run(&self, spec: RunSpec) -> Result<CompletedProcess, RunError> {
        let script = self.script_for(&spec.args).map_err(PopenError::from)?;
        run_scripted(spec, |s| self.start(s, script))
    }

    fn getpgid(&self, pid: u32) -> Result<i64, PyOsError> {
        // Every scripted child leads its own group (start_new_session=True).
        if lock(&self.spawned).iter().any(|p| p.pid == pid) {
            Ok(i64::from(pid))
        } else {
            Err(PyOsError::errno(3, "No such process", None))
        }
    }

    fn getpgrp(&self) -> i64 {
        1
    }

    fn killpg(&self, pgid: i64, sig: Signal) -> Result<(), PyOsError> {
        let Signal::Kill = sig;
        let spawned = lock(&self.spawned);
        let target = spawned.iter().find(|p| i64::from(p.pid) == pgid);
        match target {
            Some(p) if p.returncode().is_none() => {
                p.kill_group();
                Ok(())
            }
            _ => Err(PyOsError::errno(3, "No such process", None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pipe_spec(args: &str, stdin: StdinSpec) -> PopenSpec {
        PopenSpec {
            args: PopenArgs::Str(args.to_owned()),
            shell: true,
            stdin,
            stdout: OutputSpec::Pipe,
            stderr: OutputSpec::Pipe,
            text: true,
            creationflags: 0,
            start_new_session: true,
        }
    }

    #[test]
    fn exits_only_after_scripted_polls() {
        let api = MockProcessApi::new();
        api.expect("make", ProcessScript::exits(2, "out\r\n", "err", 3));
        let p = api.popen(pipe_spec("make", StdinSpec::DevNull)).unwrap();
        assert_eq!(p.poll(), None);
        assert_eq!(p.poll(), None);
        assert_eq!(p.poll(), None);
        assert_eq!(p.poll(), Some(2));
        let c = p.communicate(None).unwrap();
        assert_eq!(c.stdout.as_deref(), Some("out\n"));
        assert_eq!(c.stderr.as_deref(), Some("err"));
    }

    #[test]
    fn hanging_child_times_out_until_killed() {
        let api = MockProcessApi::new();
        api.set_default(ProcessScript::hangs("partial"));
        let p = api.popen(pipe_spec("sleep 100", StdinSpec::Pipe)).unwrap();
        p.stdin_write("pw\n").unwrap();
        p.stdin_close().unwrap();
        let err = p.wait(&PyValue::Float(0.05)).unwrap_err();
        assert_eq!(err.to_string(), "Command 'sleep 100' timed out after 0.05 seconds");
        assert_eq!(api.getpgid(p.pid()).unwrap(), i64::from(p.pid()));
        api.killpg(i64::from(p.pid()), Signal::Kill).unwrap();
        assert_eq!(p.wait(&PyValue::Int(1)).unwrap(), KILLED_RETURNCODE);
        let spawned = api.spawned();
        assert!(spawned[0].was_killed());
        assert_eq!(spawned[0].stdin_written(), b"pw\n");
        assert_eq!(api.killpg(i64::from(p.pid()), Signal::Kill).unwrap_err().to_string(), "[Errno 3] No such process");
    }

    #[test]
    fn run_and_popen_errors() {
        let api = MockProcessApi::new();
        api.expect("['taskkill', '/F']", ProcessScript::hangs(""));
        let err = api
            .run(RunSpec {
                args: PopenArgs::List(vec!["taskkill".into(), "/F".into()]),
                stdout: OutputSpec::DevNull,
                stderr: OutputSpec::DevNull,
                timeout: Some(PyNum::Float(0.01)),
            })
            .unwrap_err();
        assert!(matches!(err, RunError::Timeout(_)));
        api.expect("nope", ProcessScript::fails(PyOsError::errno(2, "No such file or directory", Some("nope".into()))));
        let err = api.popen(pipe_spec("nope", StdinSpec::DevNull)).err().unwrap();
        assert_eq!(err.to_string(), "[Errno 2] No such file or directory: 'nope'");
        assert!(matches!(api.popen(pipe_spec("unscripted", StdinSpec::DevNull)), Err(PopenError::Harness(_))));
    }
}
