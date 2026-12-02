// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Record/replay for the process boundary.
//!
//! Capture boundary name: `"process"`. Keys are [`ProcessKey`] (the full `Popen`
//! keyword set, so a replay detects a changed `creationflags`/`shell`); responses are
//! [`ProcessResponse`]. Recorded pipe text is stored re-encoded with the locale encoding
//! (lossless for anything Python could decode); a stream that failed to decode is
//! recorded empty (UNVERIFIED corner).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use super::mock::{MockPopen, ProcessScript, run_scripted};
use super::{
    Communicated, CommunicateError, CompletedProcess, OutputSpec, Popen, PopenArgs, PopenError, PopenKey, PopenSpec,
    ProcessApi, RunError, RunKey, RunSpec, Signal, StdinError, WaitError, encode_stdin_text,
};
use crate::capture::{CaptureFile, CaptureSource, CapturedBytes, Recorder, ReplayStore};
use crate::pyerr::PyOsError;
use cpact_pyshim::value::PyValue;

/// Capture `boundary` field for processes.
pub const BOUNDARY: &str = "process";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Request key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum ProcessKey {
    Popen(PopenKey),
    Run(RunKey),
    Getpgid { pid: u32 },
    Getpgrp,
    Killpg { pgid: i64, sig: Signal },
}

/// Outcome of a recorded `subprocess.run`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunOutcome {
    #[serde(default)]
    pub returncode: i64,
    #[serde(default)]
    pub popen_error: Option<PyOsError>,
    #[serde(default)]
    pub timed_out: bool,
}

/// Recorded response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value")]
pub enum ProcessResponse {
    Popen(ProcessScript),
    Run(RunOutcome),
    Pgid(Result<i64, PyOsError>),
    Pgrp(i64),
    Unit(Result<(), PyOsError>),
}

/// Capture type of the process boundary.
pub type ProcessCapture = CaptureFile<ProcessKey, ProcessResponse>;

/// Replays a [`ProcessCapture`].
#[derive(Debug)]
pub struct ReplayProcessApi {
    store: ReplayStore<ProcessResponse>,
    spawned: Mutex<Vec<Arc<MockPopen>>>,
    next_pid: AtomicU32,
}

impl ReplayProcessApi {
    #[must_use]
    pub fn new(capture: ProcessCapture) -> Self {
        Self { store: ReplayStore::from_capture(capture), spawned: Mutex::new(Vec::new()), next_pid: AtomicU32::new(5000) }
    }

    /// Recorded requests that were never replayed.
    #[must_use]
    pub fn unconsumed(&self) -> Vec<String> {
        self.store.unconsumed()
    }

    fn mismatch(&self, key: &ProcessKey) -> PopenError {
        PopenError::Harness(crate::capture::ReplayMiss {
            boundary: BOUNDARY.to_owned(),
            key: format!("{key:?} (recorded response has another kind)"),
        })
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

impl ProcessApi for ReplayProcessApi {
    fn popen(&self, spec: PopenSpec) -> Result<Arc<dyn Popen>, PopenError> {
        let key = ProcessKey::Popen(spec.key());
        match self.store.take(&key)? {
            ProcessResponse::Popen(script) => {
                let p: Arc<dyn Popen> = self.start(spec, script)?;
                Ok(p)
            }
            // CATCH-ALL: any other response kind under a Popen key is a corrupt capture.
            _ => Err(self.mismatch(&key)),
        }
    }

    fn run(&self, spec: RunSpec) -> Result<CompletedProcess, RunError> {
        let key = ProcessKey::Run(spec.key());
        let outcome = match self.store.take(&key).map_err(PopenError::from)? {
            ProcessResponse::Run(o) => o,
            // CATCH-ALL: any other response kind under a Run key is a corrupt capture.
            _ => return Err(self.mismatch(&key).into()),
        };
        if let Some(e) = outcome.popen_error {
            return Err(PopenError::Os(e).into());
        }
        let script = if outcome.timed_out {
            ProcessScript::hangs("")
        } else {
            ProcessScript::exits(outcome.returncode, "", "", 0)
        };
        run_scripted(spec, |s| self.start(s, script))
    }

    fn getpgid(&self, pid: u32) -> Result<i64, PyOsError> {
        let key = ProcessKey::Getpgid { pid };
        match self.store.take(&key) {
            Ok(ProcessResponse::Pgid(r)) => r,
            // CATCH-ALL: a miss or wrong kind surfaces as the error a vanished pid gives.
            _ => Err(PyOsError::errno(3, "No such process", None)),
        }
    }

    fn getpgrp(&self) -> i64 {
        match self.store.take(&ProcessKey::Getpgrp) {
            Ok(ProcessResponse::Pgrp(g)) => g,
            // CATCH-ALL: os.getpgrp cannot fail; an unrecorded call answers 1 (init's group).
            _ => 1,
        }
    }

    fn killpg(&self, pgid: i64, sig: Signal) -> Result<(), PyOsError> {
        let key = ProcessKey::Killpg { pgid, sig };
        let result = match self.store.take(&key) {
            Ok(ProcessResponse::Unit(r)) => r,
            // CATCH-ALL: a miss or wrong kind surfaces as ESRCH.
            _ => Err(PyOsError::errno(3, "No such process", None)),
        };
        if result.is_ok()
            && let Some(p) = lock(&self.spawned).iter().find(|p| i64::from(p.pid()) == pgid)
        {
            p.kill_group();
        }
        result
    }
}

/// Wraps any [`ProcessApi`] (normally the real one) and records what it observed.
pub struct RecordingProcessApi {
    inner: Arc<dyn ProcessApi>,
    recorder: Arc<Recorder<ProcessKey, ProcessResponse>>,
}

impl RecordingProcessApi {
    #[must_use]
    pub fn new(inner: Arc<dyn ProcessApi>, source: CaptureSource) -> Self {
        Self { inner, recorder: Arc::new(Recorder::new(BOUNDARY, source)) }
    }

    /// Capture of everything recorded so far (children still alive are not included).
    #[must_use]
    pub fn capture(&self) -> ProcessCapture {
        self.recorder.to_capture()
    }
}

struct RecordingPopen {
    inner: Arc<dyn Popen>,
    key: PopenKey,
    paths: [Option<PathBuf>; 2],
    unanswered_polls: AtomicU32,
    killed_while_running: AtomicBool,
    piped: Mutex<Option<Communicated>>,
    recorder: Arc<Recorder<ProcessKey, ProcessResponse>>,
}

impl Popen for RecordingPopen {
    fn args(&self) -> &PopenArgs {
        self.inner.args()
    }
    fn pid(&self) -> u32 {
        self.inner.pid()
    }
    fn returncode(&self) -> Option<i64> {
        self.inner.returncode()
    }
    fn poll(&self) -> Option<i64> {
        let r = self.inner.poll();
        if r.is_none() {
            self.unanswered_polls.fetch_add(1, Ordering::Relaxed);
        }
        r
    }
    fn wait(&self, timeout: &PyValue) -> Result<i64, WaitError> {
        let r = self.inner.wait(timeout);
        if matches!(r, Err(WaitError::Timeout { .. })) {
            self.unanswered_polls.fetch_add(1, Ordering::Relaxed);
        }
        r
    }
    fn kill(&self) -> Result<(), PyOsError> {
        if self.inner.returncode().is_none() && self.inner.poll().is_none() {
            self.killed_while_running.store(true, Ordering::Relaxed);
        }
        self.inner.kill()
    }
    fn has_stdin(&self) -> bool {
        self.inner.has_stdin()
    }
    fn stdin_write(&self, text: &str) -> Result<(), StdinError> {
        self.inner.stdin_write(text)
    }
    fn stdin_close(&self) -> Result<(), StdinError> {
        self.inner.stdin_close()
    }
    fn communicate(&self, input: Option<&str>) -> Result<Communicated, CommunicateError> {
        let r = self.inner.communicate(input);
        if let Ok(c) = &r {
            *lock(&self.piped) = Some(c.clone());
        }
        r
    }
}

impl Drop for RecordingPopen {
    fn drop(&mut self) {
        let piped = lock(&self.piped).take().unwrap_or_default();
        let bytes_of = |text: Option<String>, path: &Option<PathBuf>| -> CapturedBytes {
            match path {
                Some(p) => CapturedBytes(std::fs::read(p).unwrap_or_default()),
                None => CapturedBytes(text.and_then(|t| encode_stdin_text(&t).ok()).unwrap_or_default()),
            }
        };
        let [out_path, err_path] = &self.paths;
        let killed = self.killed_while_running.load(Ordering::Relaxed);
        let script = ProcessScript {
            pid: Some(self.inner.pid()),
            popen_error: None,
            returncode: if killed { 0 } else { self.inner.returncode().unwrap_or(0) },
            stdout: bytes_of(piped.stdout, out_path),
            stderr: bytes_of(piped.stderr, err_path),
            exit_after_polls: if killed { None } else { Some(self.unanswered_polls.load(Ordering::Relaxed)) },
            stdin_error: None,
        };
        self.recorder.record(ProcessKey::Popen(self.key.clone()), ProcessResponse::Popen(script));
    }
}

fn path_of(spec: &OutputSpec) -> Option<PathBuf> {
    match spec {
        OutputSpec::File { path, .. } => Some(path.clone()),
        // CATCH-ALL: pipes and DEVNULL have no file to read back.
        _ => None,
    }
}

impl ProcessApi for RecordingProcessApi {
    fn popen(&self, spec: PopenSpec) -> Result<Arc<dyn Popen>, PopenError> {
        let key = spec.key();
        let paths = [path_of(&spec.stdout), path_of(&spec.stderr)];
        match self.inner.popen(spec) {
            Ok(inner) => Ok(Arc::new(RecordingPopen {
                inner,
                key,
                paths,
                unanswered_polls: AtomicU32::new(0),
                killed_while_running: AtomicBool::new(false),
                piped: Mutex::new(None),
                recorder: Arc::clone(&self.recorder),
            })),
            Err(e) => {
                if let PopenError::Os(os) = &e {
                    self.recorder.record(ProcessKey::Popen(key), ProcessResponse::Popen(ProcessScript::fails(os.clone())));
                }
                Err(e)
            }
        }
    }

    fn run(&self, spec: RunSpec) -> Result<CompletedProcess, RunError> {
        let key = spec.key();
        let r = self.inner.run(spec);
        let outcome = match &r {
            Ok(c) => RunOutcome { returncode: c.returncode, popen_error: None, timed_out: false },
            Err(RunError::Timeout(_)) => RunOutcome { returncode: 0, popen_error: None, timed_out: true },
            Err(RunError::Popen(PopenError::Os(e))) => RunOutcome { returncode: 0, popen_error: Some(e.clone()), timed_out: false },
            Err(RunError::Popen(PopenError::Harness(_))) => return r,
        };
        self.recorder.record(ProcessKey::Run(key), ProcessResponse::Run(outcome));
        r
    }

    fn getpgid(&self, pid: u32) -> Result<i64, PyOsError> {
        let r = self.inner.getpgid(pid);
        self.recorder.record(ProcessKey::Getpgid { pid }, ProcessResponse::Pgid(r.clone()));
        r
    }

    fn getpgrp(&self) -> i64 {
        let g = self.inner.getpgrp();
        self.recorder.record(ProcessKey::Getpgrp, ProcessResponse::Pgrp(g));
        g
    }

    fn killpg(&self, pgid: i64, sig: Signal) -> Result<(), PyOsError> {
        let r = self.inner.killpg(pgid, sig);
        self.recorder.record(ProcessKey::Killpg { pgid, sig }, ProcessResponse::Unit(r.clone()));
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::mock::MockProcessApi;
    use crate::process::{KILLED_RETURNCODE, PyNum, StdinSpec};

    fn spec(args: &str) -> PopenSpec {
        PopenSpec {
            args: PopenArgs::Str(args.to_owned()),
            shell: false,
            stdin: StdinSpec::DevNull,
            stdout: OutputSpec::Pipe,
            stderr: OutputSpec::Pipe,
            text: true,
            creationflags: 0x0800_0200,
            start_new_session: false,
        }
    }

    /// Record through a scripted inner API, save, load and replay: same observable behaviour.
    #[test]
    fn record_then_replay_roundtrip() {
        let inner = Arc::new(MockProcessApi::new());
        inner.expect("build", ProcessScript::exits(0, "ok\n", "", 2));
        inner.expect("hang", ProcessScript::hangs(""));
        let rec = RecordingProcessApi::new(inner, CaptureSource::now("dc054283", "unit test"));
        {
            let p = rec.popen(spec("build")).unwrap();
            assert_eq!(p.poll(), None);
            let c = p.communicate(None).unwrap();
            assert_eq!(c.stdout.as_deref(), Some("ok\n"));
            let h = rec.popen(spec("hang")).unwrap();
            assert!(h.wait(&PyValue::Float(0.01)).is_err());
            h.kill().unwrap();
            assert_eq!(h.wait(&PyValue::None).unwrap(), KILLED_RETURNCODE);
        }
        let capture = rec.capture();
        assert_eq!(capture.interactions.len(), 2);
        let text = serde_json::to_string(&capture).unwrap();
        let back: ProcessCapture = serde_json::from_str(&text).unwrap();
        let replay = ReplayProcessApi::new(back);
        let p = replay.popen(spec("build")).unwrap();
        assert_eq!(p.poll(), None);
        assert_eq!(p.communicate(None).unwrap().stdout.as_deref(), Some("ok\n"));
        assert_eq!(p.returncode(), Some(0));
        let h = replay.popen(spec("hang")).unwrap();
        assert!(h.wait(&PyValue::Float(0.01)).is_err());
        h.kill().unwrap();
        assert_eq!(h.wait(&PyValue::None).unwrap(), KILLED_RETURNCODE);
        assert!(replay.unconsumed().is_empty());
        // A changed keyword (shell=True) is a miss, not a silent match.
        let mut changed = spec("build");
        changed.shell = true;
        assert!(matches!(replay.popen(changed), Err(PopenError::Harness(_))));
    }

    fn file_target(path: &std::path::Path) -> OutputSpec {
        OutputSpec::File { path: path.to_path_buf(), file: std::fs::File::create(path).unwrap() }
    }

    fn run_spec(args: &[&str], timeout: Option<PyNum>) -> RunSpec {
        RunSpec {
            args: PopenArgs::List(args.iter().map(|a| (*a).to_owned()).collect()),
            stdout: OutputSpec::DevNull,
            stderr: OutputSpec::DevNull,
            timeout,
        }
    }

    /// Everything a caller observes, run against the recording and then the replay.
    fn scenario(api: &dyn ProcessApi, dir: &std::path::Path) -> Vec<String> {
        let mut seen = Vec::new();
        // Popen raising OSError.
        seen.push(format!("popen nope: {:?}", api.popen(spec("nope")).err()));
        // A child writing to files, stdin piped, in its own session.
        let (out, err) = (dir.join("out.txt"), dir.join("err.txt"));
        let p = api
            .popen(PopenSpec {
                args: PopenArgs::Str("writer".to_owned()),
                shell: true,
                stdin: StdinSpec::Pipe,
                stdout: file_target(&out),
                stderr: file_target(&err),
                text: true,
                creationflags: 0,
                start_new_session: true,
            })
            .unwrap();
        seen.push(format!("args={} pid={} has_stdin={} rc={:?}", p.args(), p.pid(), p.has_stdin(), p.returncode()));
        p.stdin_write("pw\n").unwrap();
        p.stdin_close().unwrap();
        seen.push(format!("has_stdin={}", p.has_stdin()));
        seen.push(format!("getpgid={:?} getpgrp={}", api.getpgid(p.pid()), api.getpgrp()));
        seen.push(format!("wait={:?} rc={:?}", p.wait(&PyValue::None), p.returncode()));
        seen.push(format!("files={:?} {:?}", std::fs::read(&out).unwrap(), std::fs::read(&err).unwrap()));
        // A hanging child ended through its process group.
        let mut hang = spec("hang");
        hang.start_new_session = true;
        let h = api.popen(hang).unwrap();
        let pgid = i64::from(h.pid());
        seen.push(format!("poll={:?}", h.poll()));
        seen.push(format!("killpg={:?}", api.killpg(pgid, Signal::Kill)));
        seen.push(format!("wait={:?}", h.wait(&PyValue::None)));
        seen.push(format!("killpg again={:?}", api.killpg(pgid, Signal::Kill)));
        seen.push(format!("getpgid unknown={:?}", api.getpgid(99_999)));
        // subprocess.run: exit status, timeout, OSError; a harness miss is not recorded.
        seen.push(format!("run={:?}", api.run(run_spec(&["taskkill", "/F"], None))));
        seen.push(format!("run={:?}", api.run(run_spec(&["sleep"], Some(PyNum::Float(0.01))))));
        seen.push(format!("run={:?}", api.run(run_spec(&["missing"], None))));
        let harness = api.run(run_spec(&["unscripted"], None));
        seen.push(format!("harness={}", matches!(harness, Err(RunError::Popen(PopenError::Harness(_))))));
        seen
    }

    /// Popen errors, file outputs, stdin, process groups and `run` outcomes replay as recorded.
    #[test]
    fn record_then_replay_files_groups_and_run_outcomes() {
        let dir = std::env::temp_dir().join(format!("cpact_procreplay_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let inner = Arc::new(MockProcessApi::new());
        inner.expect("nope", ProcessScript::fails(PyOsError::errno(2, "No such file or directory", Some("nope".into()))));
        inner.expect("writer", ProcessScript::exits(0, "out bytes", "err bytes", 1));
        inner.expect("hang", ProcessScript::hangs("partial"));
        inner.expect("['taskkill', '/F']", ProcessScript::exits(128, "", "", 0));
        inner.expect("['sleep']", ProcessScript::hangs(""));
        inner.expect("['missing']", ProcessScript::fails(PyOsError::errno(2, "No such file or directory", None)));
        let rec = RecordingProcessApi::new(Arc::clone(&inner) as Arc<dyn ProcessApi>, CaptureSource::now("dc054283", "unit test"));
        let recorded = scenario(&rec, &dir);
        assert_eq!(inner.spawned()[0].stdin_written(), b"pw\n");
        let capture = rec.capture();
        // popen x3 (nope, writer, hang), getpgid x2, getpgrp, killpg x2, run x3 (the miss is not recorded).
        assert_eq!(capture.interactions.len(), 11);
        let text = serde_json::to_string(&capture).unwrap();
        let replay = ReplayProcessApi::new(serde_json::from_str(&text).unwrap());
        let replayed = scenario(&replay, &dir);
        assert_eq!(replayed, recorded);
        assert!(replay.unconsumed().is_empty(), "{:?}", replay.unconsumed());
        // Spot-check the recorded observations themselves.
        assert_eq!(recorded[0], format!("popen nope: {:?}", Some(PopenError::Os(PyOsError::errno(2, "No such file or directory", Some("nope".into()))))));
        assert!(recorded[1].starts_with("args=writer pid=") && recorded[1].ends_with("has_stdin=true rc=None"), "{}", recorded[1]);
        assert_eq!(recorded[2], "has_stdin=false");
        assert_eq!(recorded[4], "wait=Ok(0) rc=Some(0)");
        assert_eq!(recorded[5], format!("files={:?} {:?}", b"out bytes", b"err bytes"));
        assert_eq!(recorded[6], "poll=None");
        assert_eq!(recorded[7], "killpg=Ok(())");
        assert_eq!(recorded[8], format!("wait=Ok({KILLED_RETURNCODE})"));
        assert_eq!(recorded[9], format!("killpg again={:?}", Err::<(), _>(PyOsError::errno(3, "No such process", None))));
        assert!(recorded[11].contains("returncode: 128"), "{}", recorded[11]);
        assert!(recorded[12].starts_with("run=Err(Timeout("), "{}", recorded[12]);
        assert!(recorded[13].contains("No such file or directory"), "{}", recorded[13]);
        assert_eq!(recorded[14], "harness=true");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A capture whose response kind does not fit the request is a harness error; group
    /// calls without a recording answer like a vanished process.
    #[test]
    fn replay_mismatch_and_unrecorded_group_calls() {
        let mut capture: ProcessCapture = CaptureFile::new(BOUNDARY, CaptureSource::now("dc054283", "unit test"));
        capture.interactions.push(crate::capture::Interaction {
            key: ProcessKey::Popen(spec("build").key()),
            response: ProcessResponse::Pgrp(7),
        });
        capture.interactions.push(crate::capture::Interaction {
            key: ProcessKey::Run(run_spec(&["x"], None).key()),
            response: ProcessResponse::Unit(Ok(())),
        });
        capture.interactions.push(crate::capture::Interaction {
            key: ProcessKey::Getpgid { pid: 5 },
            response: ProcessResponse::Pgrp(7),
        });
        let replay = ReplayProcessApi::new(capture);
        let other_kind = |e: &crate::capture::ReplayMiss| e.key.ends_with("(recorded response has another kind)");
        match replay.popen(spec("build")) {
            Err(PopenError::Harness(m)) => assert!(other_kind(&m) && m.boundary == BOUNDARY, "{m:?}"),
            other => panic!("{:?}", other.err()),
        }
        match replay.run(run_spec(&["x"], None)) {
            Err(RunError::Popen(PopenError::Harness(m))) => assert!(other_kind(&m), "{m:?}"),
            other => panic!("{other:?}"),
        }
        let esrch = Err(PyOsError::errno(3, "No such process", None));
        assert_eq!(replay.getpgid(5), esrch);
        assert_eq!(replay.getpgid(6), esrch);
        assert_eq!(replay.getpgrp(), 1);
        assert_eq!(replay.killpg(5, Signal::Kill), esrch.map(|_: i64| ()));
        assert!(replay.unconsumed().is_empty());
    }
}
