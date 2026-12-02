// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Record/replay for the docker SDK boundary.
//!
//! Capture boundary name: `"docker"`. One interaction per SDK call.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{Container, DockerApi, DockerClient, DockerError};
use crate::capture::{CaptureFile, CaptureSource, ReplayMiss, Recorder, ReplayStore};

/// Capture `boundary` field for docker.
pub const BOUNDARY: &str = "docker";

/// Request key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum DockerKey {
    FromEnv,
    List { filters: Vec<(String, String)> },
    Stop { id: String },
    Remove { id: String },
}

/// Recorded response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value")]
pub enum DockerResponse {
    Unit(Result<(), DockerError>),
    List(Result<Vec<Container>, DockerError>),
}

/// Capture type of the docker boundary.
pub type DockerCapture = CaptureFile<DockerKey, DockerResponse>;

fn mismatch(key: &DockerKey) -> DockerError {
    DockerError::Harness(ReplayMiss { boundary: BOUNDARY.to_owned(), key: format!("{key:?} (recorded response has another kind)") })
}

/// Replays a [`DockerCapture`].
#[derive(Clone)]
pub struct ReplayDockerApi {
    store: Arc<ReplayStore<DockerResponse>>,
}

impl ReplayDockerApi {
    #[must_use]
    pub fn new(capture: DockerCapture) -> Self {
        Self { store: Arc::new(ReplayStore::from_capture(capture)) }
    }

    /// Recorded calls that were never replayed.
    #[must_use]
    pub fn unconsumed(&self) -> Vec<String> {
        self.store.unconsumed()
    }
}

fn unit(store: &ReplayStore<DockerResponse>, key: &DockerKey) -> Result<(), DockerError> {
    match store.take(key)? {
        DockerResponse::Unit(r) => r,
        // CATCH-ALL: corrupt capture.
        DockerResponse::List(_) => Err(mismatch(key)),
    }
}

impl DockerApi for ReplayDockerApi {
    fn from_env(&self) -> Result<Box<dyn DockerClient>, DockerError> {
        unit(&self.store, &DockerKey::FromEnv)?;
        Ok(Box::new(ReplayClient { store: Arc::clone(&self.store) }))
    }
}

struct ReplayClient {
    store: Arc<ReplayStore<DockerResponse>>,
}

impl DockerClient for ReplayClient {
    fn list(&self, filters: &[(String, String)]) -> Result<Vec<Container>, DockerError> {
        let key = DockerKey::List { filters: filters.to_vec() };
        match self.store.take(&key)? {
            DockerResponse::List(r) => r,
            // CATCH-ALL: corrupt capture.
            DockerResponse::Unit(_) => Err(mismatch(&key)),
        }
    }

    fn stop(&self, container: &Container) -> Result<(), DockerError> {
        unit(&self.store, &DockerKey::Stop { id: container.id.clone() })
    }

    fn remove(&self, container: &Container) -> Result<(), DockerError> {
        unit(&self.store, &DockerKey::Remove { id: container.id.clone() })
    }
}

/// Wraps any [`DockerApi`] and records every call.
pub struct RecordingDockerApi {
    inner: Arc<dyn DockerApi>,
    recorder: Arc<Recorder<DockerKey, DockerResponse>>,
}

impl RecordingDockerApi {
    #[must_use]
    pub fn new(inner: Arc<dyn DockerApi>, source: CaptureSource) -> Self {
        Self { inner, recorder: Arc::new(Recorder::new(BOUNDARY, source)) }
    }

    /// Everything recorded so far.
    #[must_use]
    pub fn capture(&self) -> DockerCapture {
        self.recorder.to_capture()
    }
}

fn record_unit(rec: &Recorder<DockerKey, DockerResponse>, key: DockerKey, r: &Result<(), DockerError>) {
    if !matches!(r, Err(DockerError::Harness(_))) {
        rec.record(key, DockerResponse::Unit(r.clone()));
    }
}

impl DockerApi for RecordingDockerApi {
    fn from_env(&self) -> Result<Box<dyn DockerClient>, DockerError> {
        let r = self.inner.from_env();
        let unit_result = match &r {
            Ok(_) => Ok(()),
            Err(e) => Err(e.clone()),
        };
        record_unit(&self.recorder, DockerKey::FromEnv, &unit_result);
        Ok(Box::new(RecordingClient { inner: r?, recorder: Arc::clone(&self.recorder) }))
    }
}

struct RecordingClient {
    inner: Box<dyn DockerClient>,
    recorder: Arc<Recorder<DockerKey, DockerResponse>>,
}

impl DockerClient for RecordingClient {
    fn list(&self, filters: &[(String, String)]) -> Result<Vec<Container>, DockerError> {
        let r = self.inner.list(filters);
        if !matches!(r, Err(DockerError::Harness(_))) {
            self.recorder.record(DockerKey::List { filters: filters.to_vec() }, DockerResponse::List(r.clone()));
        }
        r
    }

    fn stop(&self, container: &Container) -> Result<(), DockerError> {
        let r = self.inner.stop(container);
        record_unit(&self.recorder, DockerKey::Stop { id: container.id.clone() }, &r);
        r
    }

    fn remove(&self, container: &Container) -> Result<(), DockerError> {
        let r = self.inner.remove(container);
        record_unit(&self.recorder, DockerKey::Remove { id: container.id.clone() }, &r);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::mock::{MockDaemon, MockDockerApi};

    #[test]
    fn record_then_replay_roundtrip() {
        let mut daemon = MockDaemon::default();
        daemon.containers.push((Container { id: "a1".into(), name: "prime95".into() }, vec!["cpact.managed=true".into()]));
        daemon.stop_errors.entry("a1".into()).or_default().push_back(DockerError::RequestsError("('Connection aborted.', x)".into()));
        let rec = RecordingDockerApi::new(Arc::new(MockDockerApi::new(daemon)), CaptureSource::now("dc054283", "unit test"));
        let run = |api: &dyn DockerApi| -> Vec<String> {
            let c = api.from_env().unwrap();
            let listed = c.list(&[("label".into(), "cpact.managed=true".into())]).unwrap();
            listed.iter().map(|x| format!("{} {:?} {:?}", x.name, c.stop(x), c.remove(x))).collect()
        };
        let recorded = run(&rec);
        let text = serde_json::to_string(&rec.capture()).unwrap();
        let replay = ReplayDockerApi::new(serde_json::from_str(&text).unwrap());
        assert_eq!(run(&replay), recorded);
        assert!(replay.unconsumed().is_empty());
        assert!(matches!(replay.from_env(), Err(DockerError::Harness(_))));
    }
}
