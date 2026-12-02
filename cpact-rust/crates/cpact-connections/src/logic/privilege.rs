// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/system_connections/privilege.py` (`_PROMPT_RE`, `_SUDO_FAIL_RE`,
//! `_SU_FAIL_RE`, `ESCALATION_COMMANDS`, `PrivilegeEscalationError`, `PrivilegedShell`).
//!
//! Port notes:
//! * The channel is the `paramiko` boundary's [`SshChannel`] (`settimeout`, `recv`,
//!   `send`, `closed`, `eof_received`, `shutdown`, `close`). Its `settimeout`, `shutdown`
//!   and `close` cannot fail, so the `try: ... except Exception: pass` around them
//!   (privilege.py:97-100, 137-140, 361-364, 387-397) are kept as plain calls: there is no
//!   exception left to swallow.
//! * `time.time()`, `time.sleep()` and `uuid.uuid4()` go through the injected
//!   [`SysApi`] (the differential tests script them).
//! * The shell is shared (`Arc`) between a background worker (in `run`) and the thread
//!   terminating it (`interrupt` + `close`), as in Python, so the mutable attributes
//!   (`_elevated`, `_transcript`) are individually synchronized; no lock is held across a
//!   blocking channel call (the GIL never was either).
//! * `encoding`: every CPACT call site uses the default `"utf-8"`; that is the only
//!   codec implemented (`bytes.decode("utf-8", errors="ignore")` → [`decode_utf8_ignore`]).
//! * Regexes go through `cpact_pyshim::py_re` with Python's flags. A regex engine limit
//!   error (no CPython counterpart; impossible for these fixed patterns) counts as "no
//!   match".

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_index::py_str_slice;
use cpact_pyshim::py_logging::Logger;
use cpact_pyshim::py_re::{self, Flags, Regex};
use cpact_pyshim::py_str;
use cpact_pyshim::value::PyValue;

use crate::ssh::{SshChannel, SshError};

use cpact_pyshim::py_ops::int_c_long;
use super::sys_api::{SysApi, lock, timeout_operand};

/// `_PROMPT_RE` (case-insensitive, matched against a decoded tail).
/// Python reference: cpact/system_connections/privilege.py:53
pub const PROMPT_RE: &str = r"(?:\[sudo\]\s*)?password[^:\n]*:\s*$";

/// `_SUDO_FAIL_RE`. Python reference: cpact/system_connections/privilege.py:56
pub const SUDO_FAIL_RE: &str = r"(sorry, try again|authentication failure|incorrect password)";

/// `_SU_FAIL_RE`. Python reference: cpact/system_connections/privilege.py:59
pub const SU_FAIL_RE: &str = r"(su:\s*authentication failure|incorrect password)";

/// `ESCALATION_COMMANDS` (dict order kept). Python reference: cpact/system_connections/privilege.py:62
pub const ESCALATION_COMMANDS: [(&str, &str); 3] = [("sudo", "sudo -i"), ("su", "su -"), ("sudo_su", "sudo su -")];

/// `ESCALATION_COMMANDS.get(mode)`.
#[must_use]
pub fn escalation_command(mode: &str) -> Option<&'static str> {
    ESCALATION_COMMANDS.iter().find(|(m, _)| *m == mode).map(|(_, c)| *c)
}

fn compiled(cell: &'static OnceLock<Option<Regex>>, pattern: &str, flags: Flags) -> Option<&'static Regex> {
    cell.get_or_init(|| py_re::compile(pattern, flags).ok()).as_ref()
}

fn prompt_re() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    compiled(&CELL, PROMPT_RE, Flags::IGNORECASE)
}

fn sudo_fail_re() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    compiled(&CELL, SUDO_FAIL_RE, Flags::IGNORECASE)
}

fn su_fail_re() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    compiled(&CELL, SU_FAIL_RE, Flags::IGNORECASE)
}

/// `bool(regex.search(text))`.
fn found(re: Option<&Regex>, text: &str) -> bool {
    re.is_some_and(|r| matches!(r.search(text), Ok(Some(_))))
}

/// `b[-200:]` (code points).
fn tail200(b: &str) -> &str {
    py_str_slice(b, Some(-200), None)
}

/// `bytes.decode("utf-8", errors="ignore")`: invalid sequences (maximal subparts, as
/// CPython's decoder delimits them) are dropped.
#[must_use]
pub fn decode_utf8_ignore(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
    }
    out
}

/// `class PrivilegeEscalationError(Exception)`. `Display` is `str(e)`.
/// Python reference: cpact/system_connections/privilege.py:69
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PrivilegeEscalationError(pub String);

impl PrivilegeEscalationError {
    /// The Python exception (`cpact.system_connections.privilege.PrivilegeEscalationError`).
    #[must_use]
    pub fn to_py(&self) -> PyException {
        PyException::new("cpact.system_connections.privilege", "PrivilegeEscalationError", self.0.clone())
    }
}

fn esc(msg: &str) -> PrivError {
    PrivError::Escalation(PrivilegeEscalationError(msg.to_owned()))
}

/// What the `PrivilegedShell` methods raise: CPACT's own error, the channel's exceptions
/// (`send` on a closed channel), or a Python built-in (`time.sleep`, `int()`).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PrivError {
    #[error(transparent)]
    Escalation(PrivilegeEscalationError),
    #[error(transparent)]
    Ssh(SshError),
    #[error("{}", .0.message)]
    Py(PyException),
}

impl From<SshError> for PrivError {
    fn from(e: SshError) -> Self {
        Self::Ssh(e)
    }
}

impl From<PyException> for PrivError {
    fn from(e: PyException) -> Self {
        Self::Py(e)
    }
}

/// `class PrivilegedShell`: drives one interactive shell channel through privilege
/// escalation and command execution. Python reference: cpact/system_connections/privilege.py:73
pub struct PrivilegedShell {
    chan: Arc<dyn SshChannel>,
    password: String,
    log: Logger,
    sys: Arc<dyn SysApi>,
    prompt_timeout: f64,
    command_timeout: f64,
    marker_prefix: String,
    elevated: AtomicBool,
    /// Redacted-on-read rolling capture of what the shell sent.
    transcript: Mutex<String>,
}

impl fmt::Debug for PrivilegedShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivilegedShell")
            .field("marker_prefix", &self.marker_prefix)
            .field("elevated", &self.elevated())
            .finish_non_exhaustive()
    }
}

/// `uuid.uuid4().hex[:n]`.
fn uuid_hex(sys: &dyn SysApi, n: i64) -> String {
    let hex: String = sys.uuid4().chars().filter(|c| *c != '-').collect();
    py_str_slice(&hex, None, Some(n)).to_owned()
}

/// `max(0.05, min(x, 0.5))` as a channel timeout.
fn bounded_timeout(remaining: f64) -> f64 {
    let m = if remaining < 0.5 { remaining } else { 0.5 };
    if 0.05 >= m { 0.05 } else { m }
}

impl PrivilegedShell {
    /// `PrivilegedShell(channel, password, logger)` with the default `prompt_timeout=15.0`,
    /// `command_timeout=60.0`, `encoding="utf-8"` (the only form CPACT constructs).
    /// Python reference: cpact/system_connections/privilege.py:79
    #[must_use]
    pub fn new(channel: Arc<dyn SshChannel>, password: &str, logger: Logger, sys: Arc<dyn SysApi>) -> Self {
        Self::with_timeouts(channel, password, logger, sys, 15.0, 60.0)
    }

    /// `PrivilegedShell(channel, password, logger, prompt_timeout, command_timeout)`.
    #[must_use]
    pub fn with_timeouts(
        channel: Arc<dyn SshChannel>,
        password: &str,
        logger: Logger,
        sys: Arc<dyn SysApi>,
        prompt_timeout: f64,
        command_timeout: f64,
    ) -> Self {
        // Python reference: cpact/system_connections/privilege.py:94
        let marker_prefix = format!("__CPACT_{}__", uuid_hex(sys.as_ref(), 12));
        let shell = Self {
            chan: channel,
            password: password.to_owned(),
            log: logger,
            sys,
            prompt_timeout,
            command_timeout,
            marker_prefix,
            elevated: AtomicBool::new(false),
            transcript: Mutex::new(String::new()),
        };
        // `try: self._chan.settimeout(1.0) except Exception: pass` (cannot fail here).
        // Python reference: cpact/system_connections/privilege.py:98
        shell.chan.settimeout(Some(Duration::from_secs(1)));
        shell
    }

    // ------------------------------------------------------------------ diagnostics

    /// `_redact(text)`: scrub the password out of any text before it is logged.
    /// Python reference: cpact/system_connections/privilege.py:105
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        if self.password.is_empty() { text.to_owned() } else { text.replace(&self.password, "***") }
    }

    /// `diagnostics(tail=500)`: a redacted tail of the shell transcript.
    /// Python reference: cpact/system_connections/privilege.py:111
    #[must_use]
    pub fn diagnostics(&self, tail: i64) -> String {
        let red = self.redact(&lock(&self.transcript));
        py_str_slice(&red, Some(tail.saturating_neg()), None).to_owned()
    }

    // ------------------------------------------------------------------ low-level IO

    /// `_read_until(predicate, timeout)`: accumulate decoded output until
    /// `predicate(buffer)` holds or the deadline passes.
    /// Python reference: cpact/system_connections/privilege.py:118
    ///
    /// # Errors
    /// `time.sleep` errors (none for the fixed 0.02 s poll).
    pub fn read_until(&self, predicate: &dyn Fn(&str) -> bool, timeout: f64) -> Result<String, PrivError> {
        let deadline = self.sys.time() + timeout;
        let mut buf = String::new();
        while self.sys.time() < deadline {
            let mut got = false;
            let remaining = deadline - self.sys.time();
            // Python reference: cpact/system_connections/privilege.py:138 (cannot fail)
            self.chan.settimeout(Duration::try_from_secs_f64(bounded_timeout(remaining)).ok());
            // Python reference: cpact/system_connections/privilege.py:142
            match self.chan.recv(4096) {
                Ok(chunk) if !chunk.is_empty() => {
                    let decoded = decode_utf8_ignore(&chunk);
                    buf.push_str(&decoded);
                    lock(&self.transcript).push_str(&decoded);
                    got = true;
                }
                Ok(_) => {
                    if self.channel_closed() {
                        // EOF on a closed channel: nothing more will ever arrive.
                        return Ok(buf);
                    }
                }
                Err(e) if e.is_socket_timeout() => {}
                Err(_) => {
                    // transient read error / closed channel — keep polling until the
                    // deadline, then return what we have.
                    if self.channel_closed() {
                        return Ok(buf);
                    }
                }
            }
            if predicate(&buf) {
                return Ok(buf);
            }
            if !got {
                self.sys.sleep(0.02)?;
            }
        }
        Ok(buf)
    }

    /// `_channel_closed()`: the channel is closed or the remote end sent EOF.
    /// Python reference: cpact/system_connections/privilege.py:165
    #[must_use]
    pub fn channel_closed(&self) -> bool {
        self.chan.closed() || self.chan.eof_received()
    }

    /// `_send_line(text)`. Python reference: cpact/system_connections/privilege.py:171
    ///
    /// # Errors
    /// The channel's `send` exception.
    pub fn send_line(&self, text: &str) -> Result<(), PrivError> {
        self.chan.send(format!("{text}\n").as_bytes())?;
        Ok(())
    }

    /// `_send_secret_line(secret)`: same as `_send_line`, never logged.
    /// Python reference: cpact/system_connections/privilege.py:174
    fn send_secret_line(&self, secret: &str) -> Result<(), PrivError> {
        self.chan.send(format!("{secret}\n").as_bytes())?;
        Ok(())
    }

    // ------------------------------------------------------------------ escalation

    /// `escalate(mode)`: `sudo`, `su` or `sudo_su`. `Ok(true)` on success.
    /// Python reference: cpact/system_connections/privilege.py:181
    ///
    /// # Errors
    /// `PrivilegeEscalationError` on failure; channel / sleep errors.
    pub fn escalate(&self, mode: &str) -> Result<bool, PrivError> {
        let Some(escalation_cmd) = escalation_command(mode) else {
            // Python reference: cpact/system_connections/privilege.py:189
            return Err(PrivError::Escalation(PrivilegeEscalationError(format!("Unknown privilege mode: {mode}"))));
        };

        // Python reference: cpact/system_connections/privilege.py:191
        self.log.info(format!("Escalating privileges via '{escalation_cmd}'"));

        // Drain any login banner already sitting in the buffer.
        self.read_until(&|_| false, 0.2)?;

        self.send_line(escalation_cmd)?;

        let prompt_or_settled =
            |b: &str| found(prompt_re(), tail200(b)) || (found(sudo_fail_re(), b) || found(su_fail_re(), b));

        let out = self.read_until(&prompt_or_settled, self.prompt_timeout)?;

        if found(sudo_fail_re(), &out) || found(su_fail_re(), &out) {
            // Python reference: cpact/system_connections/privilege.py:206
            return Err(esc("privilege escalation refused before password"));
        }

        if found(prompt_re(), tail200(&out)) {
            if self.password.is_empty() {
                // Python reference: cpact/system_connections/privilege.py:210
                return Err(esc("password prompt received but no privilege password configured"));
            }
            self.send_secret_line(&self.password)?;
            // After sending the password, wait for either an explicit failure line, a
            // *repeated* password prompt (wrong password / retry), or the shell to settle.
            let failed_or_reprompt =
                |b: &str| found(sudo_fail_re(), b) || found(su_fail_re(), b) || found(prompt_re(), tail200(b));

            let settle = self.read_until(&failed_or_reprompt, 1.5)?;
            if found(sudo_fail_re(), &settle) || found(su_fail_re(), &settle) {
                // Python reference: cpact/system_connections/privilege.py:227
                return Err(esc("privilege escalation failed: bad password"));
            }
            if found(prompt_re(), tail200(&settle)) {
                // Python reference: cpact/system_connections/privilege.py:232
                return Err(esc(
                    "privilege escalation failed: password not accepted (shell is still prompting for a password)",
                ));
            }
        } else {
            // Python reference: cpact/system_connections/privilege.py:237
            self.log.info("No password prompt detected; assuming passwordless escalation");
        }

        if !self.verify_elevated()? {
            let red = self.redact(&lock(&self.transcript));
            let hint = py_str::strip(py_str_slice(&red, Some(-400), None)).to_owned();
            // Python reference: cpact/system_connections/privilege.py:242
            self.log.error(format!(
                "Privilege escalation could not be confirmed as root. Last shell output (password redacted):\n{hint}"
            ));
            // Python reference: cpact/system_connections/privilege.py:246
            return Err(esc(
                "privilege escalation did not result in a root shell; see log for the shell transcript tail",
            ));
        }

        self.elevated.store(true, Ordering::SeqCst);
        // Python reference: cpact/system_connections/privilege.py:252
        self.log.info("Privilege escalation successful (uid 0 confirmed)");
        Ok(true)
    }

    /// `_verify_elevated()`: `id -u` == 0, tried three times with a short drain between.
    /// Python reference: cpact/system_connections/privilege.py:255
    fn verify_elevated(&self) -> Result<bool, PrivError> {
        for _attempt in 0..3 {
            let (stdout, _code) = self.run("id -u", Some(self.prompt_timeout))?;
            if py_str::strip(&stdout) == "0" {
                return Ok(true);
            }
            // Drain any late banner output, then retry.
            self.read_until(&|_| false, 0.3)?;
        }
        Ok(false)
    }

    // ------------------------------------------------------------------ commands

    /// `run(command, timeout=None)` → `(stdout, exit_code)`; `-1` when the marker never
    /// arrived (the command is then interrupted). Python reference: cpact/system_connections/privilege.py:274
    ///
    /// # Errors
    /// Channel `send` errors; `int()` of an exit code beyond `i64`; sleep errors.
    pub fn run(&self, command: &str, timeout: Option<f64>) -> Result<(String, i64), PrivError> {
        self.run_py(command, &timeout.map_or(PyValue::None, PyValue::Float))
    }

    /// [`Self::run`] with `timeout` as the Python value passed: `timeout or
    /// self._command_timeout` keeps any truthy value, and `_read_until` adds it to
    /// `time.time()` after the wrapped command was sent (a `TypeError`/`OverflowError`
    /// then, checked against the oracle's arithmetic).
    ///
    /// # Errors
    /// As [`Self::run`]; the `timeout` arithmetic.
    pub fn run_py(&self, command: &str, timeout: &PyValue) -> Result<(String, i64), PrivError> {
        // `timeout or self._command_timeout` (0, False, None, "" ... are falsy; NaN is truthy).
        let timeout = if timeout.is_truthy() { timeout_operand(timeout) } else { Ok(self.command_timeout) };
        let marker = format!("{}{}", self.marker_prefix, uuid_hex(self.sys.as_ref(), 8));
        // Emit marker + exit code on its own line after the command runs.
        // Python reference: cpact/system_connections/privilege.py:286
        let wrapped = format!("{command}; echo {marker}:$?");
        self.send_line(&wrapped)?;

        let marker_re = py_re::compile(&format!("{}{}", py_re::escape(&marker), r":(\-?\d+)"), Flags::NONE).ok();

        // `_read_until`: `deadline = time.time() + timeout` raises here.
        let timeout = timeout?;
        let out = self.read_until(&|b| found(marker_re.as_ref(), b), timeout)?;
        let m = marker_re.as_ref().and_then(|r| r.search(&out).ok().flatten());
        let Some(m) = m else {
            let tail = py_str::strip(py_str_slice(&self.redact(&out), Some(-400), None)).to_owned();
            // Python reference: cpact/system_connections/privilege.py:294
            self.log.warning(format!(
                "Command marker not found before timeout. Last shell output (password redacted):\n{tail}"
            ));
            // Stop the command so the (shared) shell is usable again.
            self.interrupt(5.0)?;
            return Ok((self.strip_echo(&out, &wrapped, &marker), -1));
        };

        let exit_code = int_c_long(&PyValue::Str(m.group(1).unwrap_or_default().to_owned()))?;
        let start = m.byte_range(0).map_or(0, |r| r.start);
        let body = out.get(..start).unwrap_or_default();
        Ok((self.strip_echo(body, &wrapped, &marker), exit_code))
    }

    /// `interrupt(resync_timeout=5.0)`: Ctrl+C, then wait for the shell to answer a resync
    /// marker. Python reference: cpact/system_connections/privilege.py:308
    ///
    /// # Errors
    /// Sleep errors only (`send` failures return `False`, as in Python).
    pub fn interrupt(&self, resync_timeout: f64) -> Result<bool, PrivError> {
        if self.channel_closed() {
            return Ok(false);
        }
        // Python reference: cpact/system_connections/privilege.py:315
        if self.chan.send(b"\x03").is_err() {
            return Ok(false);
        }
        self.read_until(&|_| false, 0.3)?;
        // The PTY echoes our input, so wait for text only execution can produce.
        let resync = format!("{}resync_{}", self.marker_prefix, uuid_hex(self.sys.as_ref(), 8));
        if self.send_line(&format!("echo {resync}_$((40+2))")).is_err() {
            return Ok(false);
        }
        let want = format!("{resync}_42");
        let out = self.read_until(&|b| b.contains(&want), resync_timeout)?;
        let ok = out.contains(&want);
        if !ok {
            // Python reference: cpact/system_connections/privilege.py:328
            self.log.warning("Shell did not respond after interrupting a timed-out command");
        }
        Ok(ok)
    }

    /// `_strip_echo(text, wrapped_cmd, marker)`: drop the echoed command line.
    /// Python reference: cpact/system_connections/privilege.py:331
    #[must_use]
    pub fn strip_echo(&self, text: &str, wrapped_cmd: &str, marker: &str) -> String {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut cleaned: Vec<&str> = Vec::new();
        for line in normalized.split('\n') {
            let stripped = py_str::strip(line);
            if stripped.is_empty() {
                cleaned.push(line);
                continue;
            }
            // Drop the PTY echo of the command we sent.
            if line.contains(wrapped_cmd) || (line.contains(marker) && line.contains("echo")) {
                continue;
            }
            cleaned.push(line);
        }
        cleaned.join("\n").trim_matches('\n').to_owned()
    }

    // ------------------------------------------------------------------ teardown

    /// `deescalate()`: exit the elevated shell layer. Python reference: cpact/system_connections/privilege.py:353
    ///
    /// # Errors
    /// Sleep errors.
    pub fn deescalate(&self) -> Result<(), PrivError> {
        if self.elevated() {
            self.best_effort_exit()?;
            self.elevated.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    /// `_best_effort_exit()`: a single `exit`, never blocking.
    /// Python reference: cpact/system_connections/privilege.py:359
    fn best_effort_exit(&self) -> Result<(), PrivError> {
        // Python reference: cpact/system_connections/privilege.py:366 (cannot fail)
        self.chan.settimeout(Some(Duration::from_millis(300)));
        // `try: send(b"exit\n") except Exception: pass`.
        // Python reference: cpact/system_connections/privilege.py:370
        if self.chan.send(b"exit\n").is_err() {
            // swallowed, as in Python
        }
        // Tiny, bounded drain so a clean exit is acknowledged; never required.
        self.read_until(&|_| false, 0.15)?;
        Ok(())
    }

    /// `close()`: exit everything and force the channel closed. Never blocks.
    /// Python reference: cpact/system_connections/privilege.py:376
    pub fn close(&self) {
        let exits = || -> Result<(), PrivError> {
            if self.elevated() {
                self.best_effort_exit()?; // leave the root shell
                self.elevated.store(false, Ordering::SeqCst);
            }
            self.best_effort_exit() // leave the login shell
        };
        // `except Exception: pass`.
        if exits().is_err() {
            // swallowed, as in Python
        }
        // Force the channel down regardless of shell state.
        // Python reference: cpact/system_connections/privilege.py:387-397
        self.chan.shutdown(2); // SHUT_RDWR
        self.chan.close();
    }

    /// `elevated` property. Python reference: cpact/system_connections/privilege.py:399
    #[must_use]
    pub fn elevated(&self) -> bool {
        self.elevated.load(Ordering::SeqCst)
    }

    /// `_marker_prefix` (diagnostics/tests).
    #[must_use]
    pub fn marker_prefix(&self) -> &str {
        &self.marker_prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regexes_match_python() {
        assert!(found(prompt_re(), "[sudo] password for root: "));
        assert!(found(prompt_re(), "Password:\n"));
        assert!(!found(prompt_re(), "password: x"));
        assert!(found(sudo_fail_re(), "Sorry, try again."));
        assert!(found(su_fail_re(), "su: Authentication failure"));
        assert_eq!(escalation_command("sudo_su"), Some("sudo su -"));
        assert_eq!(escalation_command("x"), None);
    }

    #[test]
    fn decode_ignore_drops_invalid() {
        assert_eq!(decode_utf8_ignore(b"a\xffb\xe2\x82"), "ab");
        assert_eq!(decode_utf8_ignore("é".as_bytes()), "é");
    }

    #[test]
    fn timeout_bounds() {
        assert!((bounded_timeout(10.0) - 0.5).abs() < f64::EPSILON);
        assert!((bounded_timeout(0.01) - 0.05).abs() < f64::EPSILON);
        assert!((bounded_timeout(f64::INFINITY) - 0.5).abs() < f64::EPSILON);
    }
}
