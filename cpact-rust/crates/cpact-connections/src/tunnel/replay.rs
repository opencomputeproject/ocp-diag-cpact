// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Record/replay for the sshtunnel boundary.
//!
//! Capture boundary name: `"tunnel"`. Key: the constructor arguments (password
//! recorded only as `password_set`, the expected host key as its base64). Response:
//! the [`StartOutcome`] of each `start()`, including the library log records written
//! meanwhile (collected through a [`TeeSink`] the real impl emits to). The replayed
//! forwarder opens no socket: the SSH and HTTP traffic that would cross the tunnel is
//! replayed by those boundaries, keyed by the local address.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::mock::{OutcomeSource, ScriptedForwarder, StartOutcome};
use super::{ForwarderParams, TunnelApi, TunnelError, TunnelForwarder, validate};
use crate::capture::{CaptureFile, CaptureSource, Recorder, ReplayStore};
use crate::libevents::{self, LibraryEvent, LibrarySink, TeeSink};

/// Capture `boundary` field for tunnels.
pub const BOUNDARY: &str = "tunnel";

/// Request key (one per `start()`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunnelKey {
    pub ssh_address_or_host: (String, u16),
    /// `ssh_host_key.get_base64()`.
    pub ssh_host_key: Option<String>,
    pub ssh_username: String,
    pub password_set: bool,
    pub local_bind_address: (String, u16),
    pub remote_bind_address: (String, u16),
    pub set_keepalive: f64,
}

impl TunnelKey {
    #[must_use]
    pub fn of(p: &ForwarderParams) -> Self {
        Self {
            ssh_address_or_host: p.ssh_address_or_host.clone(),
            ssh_host_key: p.ssh_host_key.as_ref().map(|k| k.get_base64().to_owned()),
            ssh_username: p.ssh_username.clone(),
            password_set: p.ssh_password.as_deref().is_some_and(|s| !s.is_empty()),
            local_bind_address: p.local_bind_address.clone(),
            remote_bind_address: p.remote_bind_address.clone(),
            set_keepalive: p.set_keepalive,
        }
    }
}

/// Capture type of the tunnel boundary.
pub type TunnelCapture = CaptureFile<TunnelKey, StartOutcome>;

/// Replays a [`TunnelCapture`].
#[derive(Clone)]
pub struct ReplayTunnelApi {
    store: Arc<ReplayStore<StartOutcome>>,
    sink: Option<Arc<dyn LibrarySink>>,
}

impl ReplayTunnelApi {
    #[must_use]
    pub fn new(capture: TunnelCapture, sink: Option<Arc<dyn LibrarySink>>) -> Self {
        Self { store: Arc::new(ReplayStore::from_capture(capture)), sink }
    }

    /// Recorded starts that were never replayed.
    #[must_use]
    pub fn unconsumed(&self) -> Vec<String> {
        self.store.unconsumed()
    }
}

struct ReplaySource(Arc<ReplayStore<StartOutcome>>);

impl OutcomeSource for ReplaySource {
    fn next_outcome(&self, params: &ForwarderParams) -> Result<StartOutcome, TunnelError> {
        Ok(self.0.take(&TunnelKey::of(params))?)
    }
}

impl TunnelApi for ReplayTunnelApi {
    fn create_logger(&self) {
        libevents::emit(self.sink.as_ref(), LibraryEvent::SshtunnelLoggerInstalled);
    }

    fn forwarder(&self, params: &ForwarderParams) -> Result<Arc<dyn TunnelForwarder>, TunnelError> {
        validate(params)?;
        Ok(Arc::new(ScriptedForwarder::new(
            params.clone(),
            Arc::new(ReplaySource(Arc::clone(&self.store))),
            self.sink.clone(),
        )))
    }
}

/// Wraps a [`TunnelApi`] whose library events go to `tap`, and records each start.
pub struct RecordingTunnelApi {
    inner: Arc<dyn TunnelApi>,
    tap: Arc<TeeSink>,
    recorder: Arc<Recorder<TunnelKey, StartOutcome>>,
}

impl RecordingTunnelApi {
    /// `tap` must be the sink `inner` emits to (e.g. `RealTunnelApi::with_sink(tap)`).
    #[must_use]
    pub fn new(inner: Arc<dyn TunnelApi>, tap: Arc<TeeSink>, source: CaptureSource) -> Self {
        Self { inner, tap, recorder: Arc::new(Recorder::new(BOUNDARY, source)) }
    }

    /// Everything recorded so far.
    #[must_use]
    pub fn capture(&self) -> TunnelCapture {
        self.recorder.to_capture()
    }
}

impl TunnelApi for RecordingTunnelApi {
    fn create_logger(&self) {
        self.inner.create_logger();
    }

    fn forwarder(&self, params: &ForwarderParams) -> Result<Arc<dyn TunnelForwarder>, TunnelError> {
        let inner = self.inner.forwarder(params)?;
        Ok(Arc::new(RecordingForwarder {
            inner,
            key: TunnelKey::of(params),
            tap: Arc::clone(&self.tap),
            recorder: Arc::clone(&self.recorder),
        }))
    }
}

struct RecordingForwarder {
    inner: Arc<dyn TunnelForwarder>,
    key: TunnelKey,
    tap: Arc<TeeSink>,
    recorder: Arc<Recorder<TunnelKey, StartOutcome>>,
}

impl TunnelForwarder for RecordingForwarder {
    fn start(&self) -> Result<(), TunnelError> {
        if self.inner.local_bind_port().is_ok() {
            // Already started: sshtunnel only logs a warning; nothing to record.
            return self.inner.start();
        }
        let _before = self.tap.drain();
        let r = self.inner.start();
        if matches!(r, Err(TunnelError::Harness(_))) {
            return r;
        }
        let listener = match (self.inner.local_bind_host(), self.inner.local_bind_port()) {
            (Ok(h), Ok(p)) => Some((h, p)),
            // CATCH-ALL: no listener came up.
            _ => None,
        };
        let outcome = StartOutcome { logs: self.tap.drain(), transport_active: self.inner.is_active(), listener };
        self.recorder.record(self.key.clone(), outcome);
        r
    }

    fn stop(&self) {
        self.inner.stop();
    }

    fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    fn local_bind_port(&self) -> Result<u16, TunnelError> {
        self.inner.local_bind_port()
    }

    fn local_bind_host(&self) -> Result<String, TunnelError> {
        self.inner.local_bind_host()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libevents::{CollectingSink, LogLevel, SSHTUNNEL_LOGGER};
    use crate::tunnel::mock::MockTunnelApi;

    fn params(local_port: u16) -> ForwarderParams {
        ForwarderParams {
            ssh_address_or_host: ("agent".into(), 22),
            ssh_host_key: None,
            ssh_username: "admin".into(),
            ssh_password: Some("secret".into()),
            local_bind_address: ("localhost".into(), local_port),
            remote_bind_address: ("10.0.0.5".into(), 22),
            set_keepalive: 30.0,
        }
    }

    #[test]
    fn record_then_replay_roundtrip() {
        let tap = Arc::new(TeeSink::new(None));
        let mock = MockTunnelApi::new().with_sink(tap.clone());
        mock.on_start(StartOutcome::gateway_error(&params(2222), "Unable to connect to agent: refused"));
        mock.on_start(StartOutcome::up("127.0.0.1", 2222));
        let rec = RecordingTunnelApi::new(Arc::new(mock), tap, CaptureSource::now("dc054283", "unit test"));
        let run = |api: &dyn TunnelApi| -> Vec<String> {
            let f = api.forwarder(&params(2222)).unwrap();
            let mut seen = vec![format!("{:?}", f.start())];
            let g = api.forwarder(&params(2222)).unwrap();
            seen.push(format!("{:?}", g.start()));
            seen.push(format!("{:?} {:?} {}", g.local_bind_host(), g.local_bind_port(), g.is_active()));
            g.stop();
            seen.push(format!("{}", g.is_active()));
            seen
        };
        let recorded = run(&rec);
        let text = serde_json::to_string(&rec.capture()).unwrap();
        assert!(!text.contains("secret"));
        let sink = Arc::new(CollectingSink::new());
        let replay = ReplayTunnelApi::new(serde_json::from_str(&text).unwrap(), Some(sink.clone()));
        assert_eq!(run(&replay), recorded);
        assert!(replay.unconsumed().is_empty());
        assert!(sink.take().contains(&LibraryEvent::log(
            SSHTUNNEL_LOGGER,
            LogLevel::Error,
            "Could not connect to gateway agent:22 : Unable to connect to agent: refused"
        )));
        let f = replay.forwarder(&params(9999)).unwrap();
        assert!(matches!(f.start(), Err(TunnelError::Harness(_))));
    }
}
