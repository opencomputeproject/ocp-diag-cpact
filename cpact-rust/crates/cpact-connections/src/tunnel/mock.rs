// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Scripted `SSHTunnelForwarder`: each `start()` plays one [`StartOutcome`].
//!
//! The outcome says what the library observed (transport up or not, listener bound
//! or not, which log records it wrote); the exception `start()` raises is derived
//! from it exactly as sshtunnel does, so mock, replay and real agree.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use super::{ForwarderParams, TunnelApi, TunnelError, TunnelForwarder, check_started, validate};
use crate::capture::ReplayMiss;
use crate::libevents::{self, LibraryEvent, LibrarySink, LogLevel, SSHTUNNEL_LOGGER};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one `start()` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartOutcome {
    /// Library log records written during `start()` (in order).
    #[serde(default)]
    pub logs: Vec<LibraryEvent>,
    /// `is_active` afterwards (the SSH transport to the gateway is up).
    pub transport_active: bool,
    /// The bound local listener `(host, port)`, when it came up.
    #[serde(default)]
    pub listener: Option<(String, u16)>,
}

impl StartOutcome {
    /// A tunnel that came up on `host:port`.
    #[must_use]
    pub fn up(host: &str, port: u16) -> Self {
        Self { logs: Vec::new(), transport_active: true, listener: Some((host.to_owned(), port)) }
    }

    /// The gateway could not be reached; `reason` is what sshtunnel logs after
    /// `Could not connect to gateway {host}:{port} : ` (sshtunnel.py:1229).
    #[must_use]
    pub fn gateway_error(params: &ForwarderParams, reason: &str) -> Self {
        let (host, port) = &params.ssh_address_or_host;
        Self {
            logs: vec![LibraryEvent::log(
                SSHTUNNEL_LOGGER,
                LogLevel::Error,
                format!("Could not connect to gateway {host}:{port} : {reason}"),
            )],
            transport_active: false,
            listener: None,
        }
    }
}

/// Where a scripted forwarder gets its next outcome.
pub(crate) trait OutcomeSource: Send + Sync {
    fn next_outcome(&self, params: &ForwarderParams) -> Result<StartOutcome, TunnelError>;
}

#[derive(Debug, Default)]
struct FwdState {
    active: bool,
    alive: bool,
    listener: Option<(String, u16)>,
}

/// A forwarder driven by [`StartOutcome`]s.
pub(crate) struct ScriptedForwarder {
    params: ForwarderParams,
    source: Arc<dyn OutcomeSource>,
    sink: Option<Arc<dyn LibrarySink>>,
    state: Mutex<FwdState>,
}

impl ScriptedForwarder {
    pub(crate) fn new(
        params: ForwarderParams,
        source: Arc<dyn OutcomeSource>,
        sink: Option<Arc<dyn LibrarySink>>,
    ) -> Self {
        Self { params, source, sink, state: Mutex::new(FwdState::default()) }
    }
}

impl TunnelForwarder for ScriptedForwarder {
    fn start(&self) -> Result<(), TunnelError> {
        if lock(&self.state).alive {
            // `self.logger.warning('Already started!')` (below the handler level).
            return Ok(());
        }
        let outcome = self.source.next_outcome(&self.params)?;
        for ev in outcome.logs {
            libevents::emit(self.sink.as_ref(), ev);
        }
        let mut st = lock(&self.state);
        st.active = outcome.transport_active;
        st.listener = outcome.listener;
        if !st.active {
            return Err(TunnelError::not_established());
        }
        st.alive = st.listener.is_some();
        if st.alive { Ok(()) } else { Err(TunnelError::tunnels_failed()) }
    }

    fn stop(&self) {
        *lock(&self.state) = FwdState::default();
    }

    fn is_active(&self) -> bool {
        lock(&self.state).active
    }

    fn local_bind_port(&self) -> Result<u16, TunnelError> {
        let st = lock(&self.state);
        check_started(st.active, st.alive, st.listener.is_some(), "local_bind_ports")?;
        Ok(st.listener.as_ref().map_or(0, |l| l.1))
    }

    fn local_bind_host(&self) -> Result<String, TunnelError> {
        let st = lock(&self.state);
        check_started(st.active, st.alive, st.listener.is_some(), "local_bind_hosts")?;
        Ok(st.listener.as_ref().map(|l| l.0.clone()).unwrap_or_default())
    }
}

#[derive(Default)]
struct MockScript {
    outcomes: VecDeque<StartOutcome>,
    default: Option<StartOutcome>,
    created: Vec<ForwarderParams>,
}

/// `sshtunnel` double: outcomes are consumed by successive `start()` calls.
#[derive(Clone, Default)]
pub struct MockTunnelApi {
    script: Arc<Mutex<MockScript>>,
    sink: Option<Arc<dyn LibrarySink>>,
}

impl MockTunnelApi {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Report library events to `sink`.
    #[must_use]
    pub fn with_sink(mut self, sink: Arc<dyn LibrarySink>) -> Self {
        self.sink = Some(sink);
        self
    }

    /// Queue the outcome of the next `start()`.
    pub fn on_start(&self, outcome: StartOutcome) -> &Self {
        lock(&self.script).outcomes.push_back(outcome);
        self
    }

    /// Outcome for every `start()` with nothing queued.
    pub fn default_outcome(&self, outcome: StartOutcome) {
        lock(&self.script).default = Some(outcome);
    }

    /// Parameters of every forwarder built so far.
    #[must_use]
    pub fn created(&self) -> Vec<ForwarderParams> {
        lock(&self.script).created.clone()
    }
}

struct MockSource(Arc<Mutex<MockScript>>);

impl OutcomeSource for MockSource {
    fn next_outcome(&self, params: &ForwarderParams) -> Result<StartOutcome, TunnelError> {
        let mut s = lock(&self.0);
        let next = s.outcomes.pop_front().or_else(|| s.default.clone());
        next.ok_or_else(|| {
            ReplayMiss {
                boundary: "tunnel (mock)".to_owned(),
                key: format!("start {}", super::address_to_str(&params.ssh_address_or_host)),
            }
            .into()
        })
    }
}

impl TunnelApi for MockTunnelApi {
    fn create_logger(&self) {
        libevents::emit(self.sink.as_ref(), LibraryEvent::SshtunnelLoggerInstalled);
    }

    fn forwarder(&self, params: &ForwarderParams) -> Result<Arc<dyn TunnelForwarder>, TunnelError> {
        validate(params)?;
        lock(&self.script).created.push(params.clone());
        Ok(Arc::new(ScriptedForwarder::new(
            params.clone(),
            Arc::new(MockSource(Arc::clone(&self.script))),
            self.sink.clone(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libevents::CollectingSink;

    pub(crate) fn params() -> ForwarderParams {
        ForwarderParams {
            ssh_address_or_host: ("agent".into(), 22),
            ssh_host_key: None,
            ssh_username: "admin".into(),
            ssh_password: Some("pw".into()),
            local_bind_address: ("localhost".into(), 2222),
            remote_bind_address: ("10.0.0.5".into(), 22),
            set_keepalive: 30.0,
        }
    }

    #[test]
    fn outcomes_drive_sshtunnel_exceptions() {
        let sink = Arc::new(CollectingSink::new());
        let api = MockTunnelApi::new().with_sink(sink.clone());
        api.on_start(StartOutcome::gateway_error(&params(), "Unable to connect to agent: refused"));
        api.on_start(StartOutcome { logs: vec![], transport_active: true, listener: None });
        api.on_start(StartOutcome::up("127.0.0.1", 2222));
        api.create_logger();
        let f = api.forwarder(&params()).unwrap();
        assert_eq!(f.local_bind_port().unwrap_err().to_string(), "Server is not started. Please .start() first!");
        assert_eq!(f.start().unwrap_err().to_string(), "Could not establish session to SSH gateway");
        let e = f.start().unwrap_err();
        assert_eq!(e, TunnelError::HandlerSSHTunnelForwarderError("An error occurred while opening tunnels.".into()));
        assert!(f.is_active());
        assert_eq!(f.local_bind_port().unwrap_err().to_string(), "Tunnels are not started. Please .start() first!");
        f.start().unwrap();
        assert_eq!((f.local_bind_host().unwrap(), f.local_bind_port().unwrap()), ("127.0.0.1".to_owned(), 2222));
        f.stop();
        assert!(!f.is_active());
        assert!(matches!(f.start(), Err(TunnelError::Harness(_))));
        let events = sink.take();
        assert_eq!(events.first(), Some(&LibraryEvent::SshtunnelLoggerInstalled));
        assert_eq!(
            events.get(1),
            Some(&LibraryEvent::log(
                SSHTUNNEL_LOGGER,
                LogLevel::Error,
                "Could not connect to gateway agent:22 : Unable to connect to agent: refused"
            ))
        );
        let mut nopw = params();
        nopw.ssh_password = None;
        assert!(matches!(api.forwarder(&nopw), Err(TunnelError::ValueError(_))));
        assert_eq!(api.created().len(), 1);
    }
}
