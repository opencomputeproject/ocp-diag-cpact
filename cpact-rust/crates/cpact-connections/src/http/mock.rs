// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Scripted `requests` double: responses (or exceptions) queued per `(method, url)`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use indexmap::IndexMap;

use super::{
    BasicAuth, HttpApi, HttpError, HttpKey, HttpRequest, HttpSession, Method, Response, SessionConfig, Verify,
    after_request, prepare,
};
use crate::capture::ReplayMiss;
use crate::libevents::LibrarySink;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

type Outcome = Result<Response, HttpError>;

#[derive(Default)]
struct Routes {
    queued: IndexMap<(Method, String), VecDeque<Outcome>>,
    default: Option<Outcome>,
    calls: Vec<HttpKey>,
    sessions_closed: usize,
}

/// `requests` double shared by every session it creates.
#[derive(Clone, Default)]
pub struct MockHttpApi {
    routes: Arc<Mutex<Routes>>,
    sink: Option<Arc<dyn LibrarySink>>,
}

impl MockHttpApi {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Report library events (`InsecureRequestWarning`) to `sink`.
    #[must_use]
    pub fn with_sink(mut self, sink: Arc<dyn LibrarySink>) -> Self {
        self.sink = Some(sink);
        self
    }

    /// Queue the outcome of the next `method url` call.
    pub fn on(&self, method: Method, url: &str, outcome: Outcome) -> &Self {
        lock(&self.routes).queued.entry((method, url.to_owned())).or_default().push_back(outcome);
        self
    }

    /// Outcome of every call with nothing queued.
    pub fn default_outcome(&self, outcome: Outcome) {
        lock(&self.routes).default = Some(outcome);
    }

    /// Every call that reached the transport, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<HttpKey> {
        lock(&self.routes).calls.clone()
    }

    /// Number of `session.close()` calls.
    #[must_use]
    pub fn closed_sessions(&self) -> usize {
        lock(&self.routes).sessions_closed
    }
}

impl Response {
    /// A response for scripts: `status` with its standard reason and a JSON body.
    #[must_use]
    pub fn json_body(url: &str, status: u16, reason: &str, body: &str) -> Self {
        Self {
            status_code: status,
            reason: reason.to_owned(),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            content: body.into(),
            url: url.to_owned(),
        }
    }
}

impl HttpApi for MockHttpApi {
    fn session(&self) -> Box<dyn HttpSession> {
        Box::new(MockSession { cfg: SessionConfig::default(), routes: Arc::clone(&self.routes), sink: self.sink.clone() })
    }
}

struct MockSession {
    cfg: SessionConfig,
    routes: Arc<Mutex<Routes>>,
    sink: Option<Arc<dyn LibrarySink>>,
}

impl HttpSession for MockSession {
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
        let result = {
            let mut routes = lock(&self.routes);
            routes.calls.push(HttpKey::of(&self.cfg, req, body));
            let queued = routes.queued.get_mut(&(req.method, req.url.clone())).and_then(VecDeque::pop_front);
            queued.or_else(|| routes.default.clone()).unwrap_or_else(|| {
                Err(ReplayMiss { boundary: "http (mock)".to_owned(), key: format!("{} {}", req.method.as_str(), req.url) }.into())
            })
        };
        after_request(&self.cfg, &url, &result, self.sink.as_ref());
        result
    }

    fn close(&mut self) {
        let mut routes = lock(&self.routes);
        routes.sessions_closed = routes.sessions_closed.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libevents::{CollectingSink, LibraryEvent};
    use crate::process::PyNum;

    #[test]
    fn scripted_session_follows_requests_semantics() {
        let sink = Arc::new(CollectingSink::new());
        let api = MockHttpApi::new().with_sink(sink.clone());
        let root = "https://localhost:8443/redfish/v1/";
        api.on(Method::Get, root, Ok(Response::json_body(root, 200, "OK", r#"{"Name": "Root"}"#)));
        api.on(Method::Get, root, Ok(Response::json_body(root, 401, "Unauthorized", "{}")));
        let mut s = api.session();
        s.set_verify(Verify::Bool(false));
        s.set_auth(Some(BasicAuth { username: "admin".into(), password: "pw".into() }));
        let r = s.get(root, Some(PyNum::Int(30))).unwrap();
        assert!(r.ok());
        assert_eq!(r.json().unwrap().get("Name").and_then(|v| v.as_str()), Some("Root"));
        let r = s.get(root, Some(PyNum::Int(30))).unwrap();
        assert_eq!(r.raise_for_status().unwrap_err().to_string(), format!("401 Client Error: Unauthorized for url: {root}"));
        assert!(matches!(s.get(root, None), Err(HttpError::Harness(_))));
        assert_eq!(s.get("htp://x", None).unwrap_err().to_string(), "No connection adapters were found for 'htp://x'");
        let calls = api.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].auth_user.as_deref(), Some("admin"));
        assert_eq!(calls[0].timeout, Some(PyNum::Int(30)));
        let warnings = sink.take();
        assert_eq!(warnings.len(), 2, "one InsecureRequestWarning per request that connected");
        assert!(matches!(&warnings[0], LibraryEvent::Warning { category, message, .. }
            if category == "InsecureRequestWarning" && message.starts_with("Unverified HTTPS request is being made to host 'localhost'.")));
        s.close();
        assert_eq!(api.closed_sessions(), 1);
    }
}
