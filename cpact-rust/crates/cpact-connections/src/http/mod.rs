// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `requests` boundary (Python: `redfish_connection.py`, `tunnel_connection.py`).
//!
//! Subset CPACT uses: `requests.Session()`, `session.verify = bool | ca_bundle_path`,
//! `session.auth = HTTPBasicAuth(user, password)`, `session.mount("https://",
//! ServerHostnameAdapter(host))` (TLS SNI and certificate name checked against the
//! real BMC host while the URL targets the tunnel's localhost), `session.close()`,
//! `session.get/post/put/patch/delete(url, json=data, timeout=t)`, and on the
//! response `raise_for_status()`, `.ok`, `.content`, `.json()` (callers catch
//! `ValueError`), `.text`, `.status_code`, `.headers`, `.reason`. Exceptions are
//! turned into text with `str(e)` and `e.response.status_code`.
//!
//! Exception texts follow requests 2.33.0 / urllib3 2.8.0 and were checked against
//! the oracle on Windows for: HTTP 404/500 `raise_for_status`, invalid JSON, refused
//! connection (HTTP and HTTPS), unresolvable host, read timeout, connection reset,
//! invalid schema/port, missing CA bundle, untrusted self-signed certificate,
//! hostname mismatch with and without the adapter, and `InsecureRequestWarning`.

pub mod mock;
pub mod real;
pub mod replay;

use cpact_pyshim::py_fmt::str_repr;
use cpact_pyshim::py_str;
use cpact_pyshim::py_json::{self, DecodeError, DumpOptions};
use cpact_pyshim::value::PyValue;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::capture::{CapturedBytes, ReplayMiss};
use crate::libevents::{self, LibraryEvent, LibrarySink};
use crate::process::PyNum;
use crate::pyerr::PyOsError;

/// `requests.__version__` (oracle pin), as sent in `User-Agent`.
pub const USER_AGENT: &str = "python-requests/2.33.0";
/// `Session.max_redirects` (`requests.models.DEFAULT_REDIRECT_LIMIT`).
pub const MAX_REDIRECTS: u32 = 30;

/// `session.verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Verify {
    Bool(bool),
    /// CA bundle path (`ca_bundle`).
    Path(String),
}

/// `requests.auth.HTTPBasicAuth(username, password)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasicAuth {
    pub username: String,
    pub password: String,
}

/// HTTP verb of a session call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// `session.<method>(url, json=json, timeout=timeout)`.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    /// `json=` (`None` sends no body).
    pub json: Option<PyValue>,
    /// `timeout=` seconds (`None` waits forever); printed as given (`30`, `0.5`).
    pub timeout: Option<PyNum>,
}

impl HttpRequest {
    /// The body requests sends for `json=`: `json.dumps(json, allow_nan=False)`.
    ///
    /// # Errors
    /// `InvalidJSONError(str(ValueError))` for NaN/Infinity.
    pub fn body(&self) -> Result<Option<String>, HttpError> {
        let Some(v) = &self.json else { return Ok(None) };
        let opts = DumpOptions { allow_nan: false, ..DumpOptions::default() };
        py_json::dumps(v, &opts).map(Some).map_err(|e| HttpError::InvalidJSONError(e.to_string()))
    }
}

/// `requests.Response` (what CPACT reads of it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub status_code: u16,
    /// `response.reason` (the status line's text, as sent by the server).
    pub reason: String,
    /// Header lines in received order, names in received case (duplicates kept).
    pub headers: Vec<(String, String)>,
    /// `response.content` (after gzip decoding).
    pub content: CapturedBytes,
    /// `response.url` (final URL after redirects).
    pub url: String,
}

/// `requests.exceptions.JSONDecodeError` (a `ValueError`) or `RecursionError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JsonError {
    #[error(transparent)]
    Decode(#[from] py_json::JsonDecodeError),
    #[error("{0}")]
    Recursion(String),
}

impl JsonError {
    /// `except ValueError:` catches it (Python reference: redfish_connection.py:170).
    #[must_use]
    pub fn is_value_error(&self) -> bool {
        matches!(self, Self::Decode(_))
    }
}

impl Response {
    /// `response.ok` (`raise_for_status()` does not raise).
    #[must_use]
    pub fn ok(&self) -> bool {
        !(400..600).contains(&self.status_code)
    }

    /// `response.raise_for_status()`.
    ///
    /// # Errors
    /// `HTTPError("404 Client Error: Not Found for url: …", response=self)`.
    pub fn raise_for_status(&self) -> Result<(), HttpError> {
        let kind = match self.status_code {
            400..=499 => "Client",
            500..=599 => "Server",
            _ => return Ok(()),
        };
        Err(HttpError::HTTPError {
            message: format!("{} {kind} Error: {} for url: {}", self.status_code, self.reason, self.url),
            response: Box::new(self.clone()),
        })
    }

    /// `dict(response.headers)`: case-insensitive merge (first spelling wins, values
    /// of repeated headers joined with `", "` as urllib3's `HTTPHeaderDict` does).
    #[must_use]
    pub fn headers(&self) -> IndexMap<String, String> {
        let mut by_lower: IndexMap<String, (String, String)> = IndexMap::new();
        for (name, value) in &self.headers {
            by_lower
                // HTTPHeaderDict keys: `key.lower()`
                .entry(py_str::lower(name))
                .and_modify(|(_, v)| {
                    v.push_str(", ");
                    v.push_str(value);
                })
                .or_insert_with(|| (name.clone(), value.clone()));
        }
        by_lower.into_values().collect()
    }

    /// `headers.get("content-type")` on requests' `CaseInsensitiveDict` (keys compared
    /// with `str.lower()`; built from urllib3's `HTTPHeaderDict`, repeated values joined).
    fn content_type(&self) -> Option<String> {
        self.headers().into_iter().find(|(n, _)| py_str::lower(n) == "content-type").map(|(_, v)| v)
    }

    /// `response.encoding` (`requests.utils.get_encoding_from_headers`, requests 2.33.0
    /// `utils.py:529`, with `_parse_content_type_header`, `utils.py:504`).
    ///
    /// A bare `charset` parameter (no `=`) is `True` in requests' parameter dict, and
    /// `True.strip("'\"")` raises `AttributeError` inside `HTTPAdapter.build_response`;
    /// it is read here as no charset (UNVERIFIED, no Redfish server sends it).
    #[must_use]
    pub fn encoding(&self) -> Option<String> {
        // if not content_type: return None
        let ct = self.content_type().filter(|c| !c.is_empty())?;
        // tokens = header.split(";"); content_type, params = tokens[0].strip(), tokens[1:]
        let mut tokens = ct.split(';');
        let content_type = py_str::strip(tokens.next().unwrap_or_default());
        const ITEMS_TO_STRIP: &str = "\"' ";
        // params_dict["charset"]: the last parameter whose lowered key is "charset" wins.
        let mut charset: Option<Option<&str>> = None;
        for param in tokens {
            let param = py_str::strip(param);
            if param.is_empty() {
                continue;
            }
            let (key, value) = match param.split_once('=') {
                Some((k, v)) => (py_str::strip_chars(k, ITEMS_TO_STRIP), Some(py_str::strip_chars(v, ITEMS_TO_STRIP))),
                None => (param, None),
            };
            if py_str::lower(key) == "charset" {
                charset = Some(value);
            }
        }
        if let Some(Some(value)) = charset {
            return Some(py_str::strip_chars(value, "'\"").to_owned());
        }
        // `"text" in content_type` (case-sensitive: requests does not lower it)
        if content_type.contains("text") {
            return Some("ISO-8859-1".to_owned());
        }
        if content_type.contains("application/json") {
            return Some("utf-8".to_owned());
        }
        None
    }

    /// `response.text` (`str(content, encoding, errors="replace")`). Without a
    /// declared encoding requests guesses with charset_normalizer; UTF-8 is assumed
    /// here (UNVERIFIED for non-UTF-8 bodies).
    #[must_use]
    pub fn text(&self) -> String {
        // Codec lookup normalizes the name with ASCII-only lowering (`Py_TOLOWER`).
        let latin1 = self.encoding().is_some_and(|e| {
            matches!(e.to_ascii_lowercase().replace('_', "-").as_str(), "iso-8859-1" | "latin-1" | "latin1")
        });
        if latin1 {
            self.content.0.iter().map(|&b| char::from(b)).collect()
        } else {
            String::from_utf8_lossy(&self.content.0).into_owned()
        }
    }

    /// `response.json()`.
    ///
    /// # Errors
    /// `requests.exceptions.JSONDecodeError` (same text as `json.JSONDecodeError`).
    pub fn json(&self) -> Result<PyValue, JsonError> {
        let text = if self.encoding().is_none() && self.content.0.len() > 3 {
            // guess_json_utf: a UTF-8 BOM selects utf-8-sig.
            let raw = self.content.0.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&self.content.0);
            String::from_utf8_lossy(raw).into_owned()
        } else {
            self.text()
        };
        py_json::loads(&text).map_err(|e| match e {
            DecodeError::Json(j) => JsonError::Decode(j),
            DecodeError::Recursion(_) => JsonError::Recursion(e.to_string()),
        })
    }
}

/// Exceptions the session calls raise. `Display` equals `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum HttpError {
    /// `requests.exceptions.HTTPError` (from `raise_for_status`); has `e.response`.
    #[error("{message}")]
    HTTPError { message: String, response: Box<Response> },
    /// `requests.exceptions.ConnectionError` (refused, DNS, aborted, ...).
    #[error("{0}")]
    ConnectionError(String),
    /// `requests.exceptions.SSLError` (a `ConnectionError`).
    #[error("{0}")]
    SSLError(String),
    /// `requests.exceptions.ConnectTimeout` (a `ConnectionError` and a `Timeout`).
    #[error("{0}")]
    ConnectTimeout(String),
    /// `requests.exceptions.ReadTimeout`.
    #[error("{0}")]
    ReadTimeout(String),
    /// `requests.exceptions.TooManyRedirects`.
    #[error("{0}")]
    TooManyRedirects(String),
    /// `requests.exceptions.InvalidSchema` (also a `ValueError`).
    #[error("{0}")]
    InvalidSchema(String),
    /// `requests.exceptions.MissingSchema` (also a `ValueError`).
    #[error("{0}")]
    MissingSchema(String),
    /// `requests.exceptions.InvalidURL` (also a `ValueError`).
    #[error("{0}")]
    InvalidURL(String),
    /// `requests.exceptions.InvalidJSONError` (body could not be encoded).
    #[error("{0}")]
    InvalidJSONError(String),
    /// `OSError` (`Could not find a suitable TLS CA certificate bundle, invalid path: …`).
    #[error(transparent)]
    Os(PyOsError),
    /// Mock/replay had nothing scripted (not a Python exception).
    #[error(transparent)]
    Harness(#[from] ReplayMiss),
}

impl HttpError {
    /// `getattr(e, "response", None)` (Python reference: redfish_connection.py:186).
    #[must_use]
    pub fn response(&self) -> Option<&Response> {
        match self {
            Self::HTTPError { response, .. } => Some(response),
            // CATCH-ALL: only HTTPError carries a response in the calls CPACT makes.
            _ => None,
        }
    }

    /// Class name as `traceback` prints it.
    #[must_use]
    pub fn python_type(&self) -> String {
        let name = match self {
            Self::HTTPError { .. } => "requests.exceptions.HTTPError",
            Self::ConnectionError(_) => "requests.exceptions.ConnectionError",
            Self::SSLError(_) => "requests.exceptions.SSLError",
            Self::ConnectTimeout(_) => "requests.exceptions.ConnectTimeout",
            Self::ReadTimeout(_) => "requests.exceptions.ReadTimeout",
            Self::TooManyRedirects(_) => "requests.exceptions.TooManyRedirects",
            Self::InvalidSchema(_) => "requests.exceptions.InvalidSchema",
            Self::MissingSchema(_) => "requests.exceptions.MissingSchema",
            Self::InvalidURL(_) => "requests.exceptions.InvalidURL",
            Self::InvalidJSONError(_) => "requests.exceptions.InvalidJSONError",
            Self::Os(e) => e.class.name(),
            Self::Harness(_) => "ReplayMiss",
        };
        name.to_owned()
    }
}

/// Factory for `requests.Session()`.
pub trait HttpApi: Send + Sync {
    /// `requests.Session()`.
    fn session(&self) -> Box<dyn HttpSession>;
}

/// `requests.Session`.
pub trait HttpSession: Send {
    /// `session.verify` (default `True`).
    fn verify(&self) -> &Verify;
    /// `session.verify = value`.
    fn set_verify(&mut self, verify: Verify);
    /// `session.auth = HTTPBasicAuth(...)` (`None` = no auth).
    fn set_auth(&mut self, auth: Option<BasicAuth>);
    /// `session.mount(prefix, ServerHostnameAdapter(server_hostname))`
    /// (Python reference: cpact/system_connections/tunnel_connection.py:332-337).
    fn mount_server_hostname_adapter(&mut self, prefix: &str, server_hostname: &str);
    /// `session.request(method, url, json=, timeout=)`.
    ///
    /// # Errors
    /// See [`HttpError`].
    fn request(&mut self, req: &HttpRequest) -> Result<Response, HttpError>;
    /// `session.close()`.
    fn close(&mut self);
}

impl dyn HttpSession {
    /// `session.get(url, timeout=timeout)`.
    ///
    /// # Errors
    /// See [`HttpError`].
    pub fn get(&mut self, url: &str, timeout: Option<PyNum>) -> Result<Response, HttpError> {
        self.request(&HttpRequest { method: Method::Get, url: url.to_owned(), json: None, timeout })
    }
}

/// Session settings shared by every impl (`verify`, `auth`, mounted adapter).
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub verify: Verify,
    pub auth: Option<BasicAuth>,
    /// `(prefix, server_hostname)` of the mounted `ServerHostnameAdapter`.
    pub adapter: Option<(String, String)>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self { verify: Verify::Bool(true), auth: None, adapter: None }
    }
}

impl SessionConfig {
    /// `server_hostname`/`assert_hostname` for `url` (longest-prefix adapter match).
    #[must_use]
    pub fn server_hostname_for(&self, url: &str) -> Option<&str> {
        let (prefix, host) = self.adapter.as_ref()?;
        // Session.get_adapter: url.lower().startswith(prefix.lower())
        py_str::lower(url).starts_with(&py_str::lower(prefix)).then_some(host.as_str())
    }

    /// Library-side effects before a request: `InsecureRequestWarning` for every
    /// unverified HTTPS request (urllib3/connectionpool.py:1129, shown "always").
    pub fn before_request(&self, url: &UrlParts, sink: Option<&std::sync::Arc<dyn LibrarySink>>) {
        if url.https && self.verify == Verify::Bool(false) {
            libevents::emit(
                sink,
                LibraryEvent::Warning {
                    category: "InsecureRequestWarning".to_owned(),
                    message: format!(
                        "Unverified HTTPS request is being made to host '{}'. Adding certificate verification is strongly advised. See: https://urllib3.readthedocs.io/en/latest/advanced-usage.html#tls-warnings",
                        url.host
                    ),
                    filename: "urllib3/connectionpool.py".to_owned(),
                    lineno: 1129,
                },
            );
        }
    }

    /// `requests.adapters.HTTPAdapter.cert_verify` path check (HTTPS only).
    ///
    /// # Errors
    /// `OSError("Could not find a suitable TLS CA certificate bundle, invalid path: …")`.
    pub fn check_ca_bundle(&self, url: &UrlParts) -> Result<(), HttpError> {
        if let (true, Verify::Path(p)) = (url.https, &self.verify)
            && !std::path::Path::new(p).exists()
        {
            return Err(HttpError::Os(PyOsError::message(
                crate::pyerr::OsErrorClass::OSError,
                format!("Could not find a suitable TLS CA certificate bundle, invalid path: {p}"),
            )));
        }
        Ok(())
    }
}

/// The parts of a URL the requests/urllib3 messages use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlParts {
    pub https: bool,
    pub host: String,
    pub port: u16,
    /// Path + query (`/redfish/v1/`), as urllib3 prints it.
    pub path: String,
}

impl UrlParts {
    /// `requests.models.PreparedRequest.prepare_url` checks, then urllib3 `parse_url`.
    ///
    /// # Errors
    /// `InvalidSchema` / `MissingSchema` / `InvalidURL` as requests raises them.
    pub fn parse(url: &str) -> Result<Self, HttpError> {
        // requests prepare_url: `":" in url and not url.lower().startswith("http")`
        let lower = py_str::lower(url);
        if url.contains(':') && !lower.starts_with("http") {
            return Err(HttpError::InvalidSchema(format!("No connection adapters were found for {}", str_repr(url))));
        }
        let Some((scheme, rest)) = url.split_once("://") else {
            return Err(HttpError::MissingSchema(format!(
                "Invalid URL {}: No scheme supplied. Perhaps you meant https://{url}?",
                str_repr(url)
            )));
        };
        // Compared with "http"/"https" only; no non-ASCII letter lowers into h/t/p/s.
        let https = match scheme.to_ascii_lowercase().as_str() {
            "https" => true,
            "http" => false,
            _ => return Err(HttpError::InvalidSchema(format!("No connection adapters were found for {}", str_repr(url)))),
        };
        let (authority, path) = match rest.find(['/', '?', '#']) {
            Some(i) => (rest.get(..i).unwrap_or_default(), rest.get(i..).unwrap_or_default()),
            None => (rest, "/"),
        };
        let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
        let (host, port_text) = if let Some(v6) = authority.strip_prefix('[') {
            match v6.split_once(']') {
                Some((h, rest)) => (h, rest.strip_prefix(':')),
                None => return Err(HttpError::InvalidURL(format!("Failed to parse: {url}"))),
            }
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            }
        };
        let port = match port_text {
            Some(p) if !p.is_empty() => {
                Some(p.parse::<u16>().map_err(|_| HttpError::InvalidURL(format!("Failed to parse: {url}")))?)
            }
            // CATCH-ALL: no port, or an empty one (`host:`), means the scheme default.
            _ => None,
        };
        if host.is_empty() {
            return Err(HttpError::InvalidURL(format!("Invalid URL {}: No host supplied", str_repr(url))));
        }
        let path = path.split('#').next().unwrap_or("/");
        let path = if path.starts_with('?') { format!("/{path}") } else { path.to_owned() };
        Ok(Self { https, host: host.to_owned(), port: port.unwrap_or(if https { 443 } else { 80 }), path })
    }

    /// `HTTPSConnectionPool(host='h', port=443)`.
    #[must_use]
    pub fn pool(&self) -> String {
        format!("{}ConnectionPool(host={}, port={})", if self.https { "HTTPS" } else { "HTTP" }, str_repr(&self.host), self.port)
    }

    /// `HTTPSConnection(host='h', port=443)`.
    #[must_use]
    pub fn conn(&self) -> String {
        format!("{}Connection(host={}, port={})", if self.https { "HTTPS" } else { "HTTP" }, str_repr(&self.host), self.port)
    }

    /// `MaxRetryError` text wrapped by requests: `{pool}: Max retries exceeded with
    /// url: {path} (Caused by {reason_repr})`.
    #[must_use]
    pub fn max_retries(&self, reason_repr: &str) -> String {
        format!("{}: Max retries exceeded with url: {} (Caused by {reason_repr})", self.pool(), self.path)
    }

    /// `NewConnectionError("{conn}: Failed to establish a new connection: {oserror}")`.
    #[must_use]
    pub fn new_connection_error(&self, os: &PyOsError) -> HttpError {
        let inner = format!("{}: Failed to establish a new connection: {os}", self.conn());
        HttpError::ConnectionError(self.max_retries(&format!("NewConnectionError({})", str_repr(&inner))))
    }

    /// `NameResolutionError("{conn}: Failed to resolve '{host}' ({gaierror})")`.
    #[must_use]
    pub fn name_resolution_error(&self, gai: &PyOsError) -> HttpError {
        let inner = format!("{}: Failed to resolve '{}' ({gai})", self.conn(), self.host);
        HttpError::ConnectionError(self.max_retries(&format!("NameResolutionError({})", str_repr(&inner))))
    }

    /// `ReadTimeout("{pool}: Read timed out. (read timeout={t})")`.
    #[must_use]
    pub fn read_timeout(&self, timeout: Option<PyNum>) -> HttpError {
        let t = timeout.map_or_else(|| "None".to_owned(), |t| t.to_string());
        HttpError::ReadTimeout(format!("{}: Read timed out. (read timeout={t})", self.pool()))
    }

    /// `ConnectTimeoutError(<urllib3.connection.HTTPSConnection object at 0x…>,
    /// 'Connection to {host} timed out. (connect timeout={t})')` (D4: the address is
    /// the Rust object's).
    #[must_use]
    pub fn connect_timeout(&self, timeout: Option<PyNum>, addr: usize) -> HttpError {
        let t = timeout.map_or_else(|| "None".to_owned(), |t| t.to_string());
        let kind = if self.https { "HTTPS" } else { "HTTP" };
        let inner = format!("Connection to {} timed out. (connect timeout={t})", self.host);
        HttpError::ConnectTimeout(self.max_retries(&format!(
            "ConnectTimeoutError(<urllib3.connection.{kind}Connection object at {addr:#x}>, {})",
            str_repr(&inner)
        )))
    }

    /// `SSLError(...)` wrapped in `MaxRetryError`.
    #[must_use]
    pub fn ssl_error(&self, inner_repr: &str) -> HttpError {
        HttpError::SSLError(self.max_retries(&format!("SSLError({inner_repr})")))
    }
}

/// `repr(OSError)` as Python prints it inside `('Connection aborted.', …)`.
#[must_use]
pub fn os_error_repr(e: &PyOsError) -> String {
    let strerror = str_repr(e.strerror.as_deref().unwrap_or(""));
    match (e.errno, e.winerror) {
        (Some(n), Some(w)) => format!("{}({n}, {strerror}, None, {w}, None)", e.class.name()),
        (Some(n), None) => format!("{}({n}, {strerror})", e.class.name()),
        (None, _) => format!("{}({strerror})", e.class.name()),
    }
}

/// `('Connection aborted.', <reason>)` (`urllib3.exceptions.ProtocolError` args).
#[must_use]
pub fn connection_aborted(reason_repr: &str) -> HttpError {
    HttpError::ConnectionError(format!("('Connection aborted.', {reason_repr})"))
}

/// Identity of one session call (mock call log and replay key). The password of
/// `HTTPBasicAuth` is never part of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HttpKey {
    pub method: Method,
    pub url: String,
    /// The JSON body as sent.
    pub body: Option<String>,
    pub timeout: Option<PyNum>,
    pub verify: Verify,
    pub auth_user: Option<String>,
    /// `server_hostname` of a mounted `ServerHostnameAdapter` that applies to the URL.
    pub server_hostname: Option<String>,
}

impl HttpKey {
    #[must_use]
    pub fn of(cfg: &SessionConfig, req: &HttpRequest, body: Option<String>) -> Self {
        Self {
            method: req.method,
            url: req.url.clone(),
            body,
            timeout: req.timeout,
            verify: cfg.verify.clone(),
            auth_user: cfg.auth.as_ref().map(|a| a.username.clone()),
            server_hostname: cfg.server_hostname_for(&req.url).map(str::to_owned),
        }
    }
}

/// What requests does before the transport, in every impl: URL checks, JSON body,
/// CA bundle path check.
///
/// # Errors
/// `MissingSchema`/`InvalidSchema`/`InvalidURL`/`InvalidJSONError`/`OSError`.
pub fn prepare(cfg: &SessionConfig, req: &HttpRequest) -> Result<(UrlParts, Option<String>), HttpError> {
    let url = UrlParts::parse(&req.url)?;
    let body = req.body()?;
    cfg.check_ca_bundle(&url)?;
    Ok((url, body))
}

/// Whether urllib3 got as far as `_validate_conn` (a connection was established), the
/// point where it warns about unverified HTTPS.
#[must_use]
pub fn connection_made(result: &Result<Response, HttpError>) -> bool {
    match result {
        Ok(_) => true,
        Err(HttpError::ReadTimeout(_) | HttpError::TooManyRedirects(_)) => true,
        Err(HttpError::ConnectionError(m)) => m.starts_with("('Connection aborted.'"),
        // CATCH-ALL: connect-phase failures (refused, DNS, TLS, connect timeout).
        Err(_) => false,
    }
}

/// Library side effects after the transport (see [`SessionConfig::before_request`]).
pub fn after_request(
    cfg: &SessionConfig,
    url: &UrlParts,
    result: &Result<Response, HttpError>,
    sink: Option<&std::sync::Arc<dyn LibrarySink>>,
) {
    if connection_made(result) {
        cfg.before_request(url, sink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: u16, reason: &str, headers: &[(&str, &str)], body: &str) -> Response {
        Response {
            status_code: status,
            reason: reason.into(),
            headers: headers.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect(),
            content: body.into(),
            url: "http://127.0.0.1:60346/notfound".into(),
        }
    }

    #[test]
    fn response_semantics_match_the_oracle() {
        let r = resp(404, "Not Found", &[], "no");
        let e = r.raise_for_status().unwrap_err();
        assert_eq!(e.to_string(), "404 Client Error: Not Found for url: http://127.0.0.1:60346/notfound");
        assert_eq!(e.response().unwrap().status_code, 404);
        assert!(!r.ok());
        let r = resp(500, "Internal Oops", &[], "");
        assert!(r.raise_for_status().unwrap_err().to_string().starts_with("500 Server Error: Internal Oops for url: "));
        assert!(resp(302, "Found", &[], "").ok() && resp(600, "", &[], "").ok());
        let r = resp(200, "OK", &[("Content-Type", "application/json")], "{x}");
        let e = r.json().unwrap_err();
        assert!(e.is_value_error());
        assert_eq!(e.to_string(), "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)");
        let r = resp(200, "OK", &[("Set-Cookie", "a=1"), ("Server", "x"), ("set-cookie", "b=2")], "");
        let h = r.headers();
        assert_eq!(h.keys().collect::<Vec<_>>(), vec!["Set-Cookie", "Server"]);
        assert_eq!(h.get("Set-Cookie").unwrap(), "a=1, b=2");
        let r = resp(200, "OK", &[("Content-Type", "text/plain")], "caf\u{e9}");
        assert_eq!(r.encoding().as_deref(), Some("ISO-8859-1"));
        assert_eq!(r.text(), "caf\u{c3}\u{a9}");
    }

    #[test]
    fn url_errors_match_the_oracle() {
        assert_eq!(UrlParts::parse("htp://x/redfish").unwrap_err().to_string(), "No connection adapters were found for 'htp://x/redfish'");
        assert_eq!(UrlParts::parse("://x").unwrap_err().to_string(), "No connection adapters were found for '://x'");
        assert_eq!(UrlParts::parse("http://127.0.0.1:99999/").unwrap_err().to_string(), "Failed to parse: http://127.0.0.1:99999/");
        assert_eq!(UrlParts::parse("https://:443/redfish/v1/").unwrap_err().to_string(), "Invalid URL 'https://:443/redfish/v1/': No host supplied");
        let u = UrlParts::parse("https://localhost:8443/redfish/v1/?a=1").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.path.as_str()), ("localhost", 8443, "/redfish/v1/?a=1"));
        let os = PyOsError {
            class: crate::pyerr::OsErrorClass::ConnectionRefusedError,
            errno: Some(10061),
            winerror: Some(10061),
            strerror: Some("No connection could be made because the target machine actively refused it".into()),
            filename: None,
            errno_none_with_message: false,
        };
        assert_eq!(
            u.new_connection_error(&os).to_string(),
            "HTTPSConnectionPool(host='localhost', port=8443): Max retries exceeded with url: /redfish/v1/?a=1 (Caused by NewConnectionError(\"HTTPSConnection(host='localhost', port=8443): Failed to establish a new connection: [WinError 10061] No connection could be made because the target machine actively refused it\"))"
        );
        assert_eq!(
            u.read_timeout(Some(PyNum::Float(0.5))).to_string(),
            "HTTPSConnectionPool(host='localhost', port=8443): Read timed out. (read timeout=0.5)"
        );
        let reset = PyOsError {
            class: crate::pyerr::OsErrorClass::ConnectionResetError,
            errno: Some(10054),
            winerror: Some(10054),
            strerror: Some("An existing connection was forcibly closed by the remote host".into()),
            filename: None,
            errno_none_with_message: false,
        };
        assert_eq!(
            connection_aborted(&os_error_repr(&reset)).to_string(),
            "('Connection aborted.', ConnectionResetError(10054, 'An existing connection was forcibly closed by the remote host', None, 10054, None))"
        );
    }
}
