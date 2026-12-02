// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Record/replay for the `requests` boundary.
//!
//! Capture boundary name: `"http"`. Key: [`HttpKey`] (method, URL, JSON body,
//! timeout, `verify`, basic-auth *user*, mounted `server_hostname`); response: the
//! [`Response`] or the transport exception. Local failures (bad URL, NaN body,
//! missing CA bundle) are recomputed on replay and never recorded. Secrets given to
//! the [`Redactor`] are masked in bodies (key and response); the basic-auth password
//! is never recorded.

use std::sync::Arc;

use super::{
    BasicAuth, HttpApi, HttpError, HttpKey, HttpRequest, HttpSession, Response, SessionConfig, Verify, after_request,
    prepare,
};
use crate::capture::{CaptureFile, CaptureSource, CapturedBytes, Recorder, ReplayStore};
use crate::libevents::LibrarySink;
use crate::ssh::replay::Redactor;

/// Capture `boundary` field for HTTP.
pub const BOUNDARY: &str = "http";

/// Recorded response type.
pub type HttpOutcome = Result<Response, HttpError>;
/// Capture type of the HTTP boundary.
pub type HttpCapture = CaptureFile<HttpKey, HttpOutcome>;

fn masked_key(redactor: &Redactor, mut key: HttpKey) -> HttpKey {
    key.body = key.body.map(|b| redactor.mask(&b));
    key
}

/// Replays an [`HttpCapture`].
#[derive(Clone)]
pub struct ReplayHttpApi {
    store: Arc<ReplayStore<HttpOutcome>>,
    redactor: Redactor,
    sink: Option<Arc<dyn LibrarySink>>,
}

impl ReplayHttpApi {
    #[must_use]
    pub fn new(capture: HttpCapture, redactor: Redactor, sink: Option<Arc<dyn LibrarySink>>) -> Self {
        Self { store: Arc::new(ReplayStore::from_capture(capture)), redactor, sink }
    }

    /// Recorded calls that were never replayed.
    #[must_use]
    pub fn unconsumed(&self) -> Vec<String> {
        self.store.unconsumed()
    }
}

impl HttpApi for ReplayHttpApi {
    fn session(&self) -> Box<dyn HttpSession> {
        Box::new(ReplaySession {
            cfg: SessionConfig::default(),
            store: Arc::clone(&self.store),
            redactor: self.redactor.clone(),
            sink: self.sink.clone(),
        })
    }
}

struct ReplaySession {
    cfg: SessionConfig,
    store: Arc<ReplayStore<HttpOutcome>>,
    redactor: Redactor,
    sink: Option<Arc<dyn LibrarySink>>,
}

impl HttpSession for ReplaySession {
    fn verify(&self) -> &Verify {
        &self.cfg.verify
    }

    fn set_verify(&mut self, verify: Verify) {
        self.cfg.verify = verify;
    }

    fn set_auth(&mut self, auth: Option<BasicAuth>) {
        self.cfg.auth = auth;
    }

    fn mount_server_hostname_adapter(&mut self, prefix: &str, server_hostname: &str) {
        self.cfg.adapter = Some((prefix.to_owned(), server_hostname.to_owned()));
    }

    fn request(&mut self, req: &HttpRequest) -> Result<Response, HttpError> {
        let (url, body) = prepare(&self.cfg, req)?;
        let key = masked_key(&self.redactor, HttpKey::of(&self.cfg, req, body));
        let result = self.store.take(&key).map_err(HttpError::from).and_then(|r| r);
        if !matches!(result, Err(HttpError::Harness(_))) {
            after_request(&self.cfg, &url, &result, self.sink.as_ref());
        }
        result
    }

    fn close(&mut self) {}
}

/// Wraps any [`HttpApi`] and records every call that reached its transport.
pub struct RecordingHttpApi {
    inner: Arc<dyn HttpApi>,
    recorder: Arc<Recorder<HttpKey, HttpOutcome>>,
    redactor: Redactor,
}

impl RecordingHttpApi {
    #[must_use]
    pub fn new(inner: Arc<dyn HttpApi>, source: CaptureSource, redactor: Redactor) -> Self {
        Self { inner, recorder: Arc::new(Recorder::new(BOUNDARY, source)), redactor }
    }

    /// Everything recorded so far.
    #[must_use]
    pub fn capture(&self) -> HttpCapture {
        self.recorder.to_capture()
    }
}

impl HttpApi for RecordingHttpApi {
    fn session(&self) -> Box<dyn HttpSession> {
        Box::new(RecordingSession {
            inner: self.inner.session(),
            cfg: SessionConfig::default(),
            recorder: Arc::clone(&self.recorder),
            redactor: self.redactor.clone(),
        })
    }
}

struct RecordingSession {
    inner: Box<dyn HttpSession>,
    /// Mirror of the inner session's settings (to build keys).
    cfg: SessionConfig,
    recorder: Arc<Recorder<HttpKey, HttpOutcome>>,
    redactor: Redactor,
}

impl HttpSession for RecordingSession {
    fn verify(&self) -> &Verify {
        self.inner.verify()
    }

    fn set_verify(&mut self, verify: Verify) {
        self.cfg.verify = verify.clone();
        self.inner.set_verify(verify);
    }

    fn set_auth(&mut self, auth: Option<BasicAuth>) {
        self.cfg.auth = auth.clone();
        self.inner.set_auth(auth);
    }

    fn mount_server_hostname_adapter(&mut self, prefix: &str, server_hostname: &str) {
        self.cfg.adapter = Some((prefix.to_owned(), server_hostname.to_owned()));
        self.inner.mount_server_hostname_adapter(prefix, server_hostname);
    }

    fn request(&mut self, req: &HttpRequest) -> Result<Response, HttpError> {
        let local = prepare(&self.cfg, req);
        let r = self.inner.request(req);
        if let Ok((_, body)) = local
            && !matches!(r, Err(HttpError::Harness(_)))
        {
            let key = masked_key(&self.redactor, HttpKey::of(&self.cfg, req, body));
            let recorded = match &r {
                Ok(resp) => {
                    let mut resp = resp.clone();
                    if let Ok(text) = std::str::from_utf8(&resp.content.0) {
                        resp.content = CapturedBytes(self.redactor.mask(text).into_bytes());
                    }
                    Ok(resp)
                }
                Err(e) => Err(e.clone()),
            };
            self.recorder.record(key, recorded);
        }
        r
    }

    fn close(&mut self) {
        self.inner.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Method;
    use crate::http::mock::MockHttpApi;
    use crate::process::PyNum;
    use cpact_pyshim::value::{PyDict, PyKey, PyValue};

    fn patch_body() -> PyValue {
        let mut d = PyDict::new();
        d.insert(PyKey::str("Password"), PyValue::Str("s3cret".into()));
        PyValue::Dict(d)
    }

    #[test]
    fn record_then_replay_roundtrip() {
        let mock = MockHttpApi::new();
        let url = "https://bmc:443/redfish/v1/AccountService/Accounts/2";
        mock.on(Method::Patch, url, Ok(Response::json_body(url, 200, "OK", r#"{"ok": true}"#)));
        mock.on(Method::Get, url, Err(HttpError::ReadTimeout("x: Read timed out. (read timeout=30)".into())));
        let redactor = Redactor::new(&["s3cret".to_owned()]);
        let rec = RecordingHttpApi::new(Arc::new(mock), CaptureSource::now("dc054283", "unit test"), redactor.clone());
        let run = |api: &dyn HttpApi| -> Vec<String> {
            let mut s = api.session();
            s.set_auth(Some(BasicAuth { username: "admin".into(), password: "pw-not-recorded".into() }));
            let patch = HttpRequest { method: Method::Patch, url: url.into(), json: Some(patch_body()), timeout: Some(PyNum::Int(30)) };
            vec![
                format!("{:?}", s.request(&patch).map(|r| r.status_code)),
                format!("{:?}", s.get(url, Some(PyNum::Int(30))).map_err(|e| e.to_string())),
                format!("{:?}", s.get("https://:1/", None).map_err(|e| e.to_string())),
            ]
        };
        let recorded = run(&rec);
        let text = serde_json::to_string(&rec.capture()).unwrap();
        assert!(!text.contains("s3cret") && !text.contains("pw-not-recorded"), "{text}");
        assert_eq!(rec.capture().interactions.len(), 2, "local URL errors are not recorded");
        let replay = ReplayHttpApi::new(serde_json::from_str(&text).unwrap(), redactor, None);
        assert_eq!(run(&replay), recorded);
        assert!(replay.unconsumed().is_empty());
    }
}
