// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `docker` SDK boundary (Python: `cpact/utils/docker_executor.py:225-236`).
//!
//! `stop_all_containers` is the only SDK user: `docker.from_env()`,
//! `client.containers.list(filters={"label": _MANAGED_LABEL})`, then per container
//! `container.name`, `container.stop()`, `container.remove()`. Every exception is
//! caught and re-raised as `RuntimeError(f"Error stopping containers: {e}")`, so the
//! SDK's `str(e)` reaches the output; [`DockerError`]'s `Display` is that text.
//! (The rest of `docker_executor` shells out to the `docker` CLI through the process
//! and SSH boundaries.)
//!
//! docker 7.1.0 facts every impl shares: `from_env()` asks the daemon for its API
//! version immediately (`Error while fetching server API version: …` on failure);
//! `containers.list` inspects each listed container (`self.get(id)`); API failures
//! print as `{code} Client Error for {url}: {reason} ("{explanation}")`.

pub mod mock;
pub mod real;
pub mod replay;

use serde::{Deserialize, Serialize};

use crate::capture::ReplayMiss;

/// A listed container (`docker.models.containers.Container`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
    /// `container.id`.
    pub id: String,
    /// `container.name` (`attrs["Name"].lstrip("/")`).
    pub name: String,
}

/// Exceptions the SDK calls raise. `Display` equals `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum DockerError {
    /// `docker.errors.DockerException` (e.g. `from_env()` cannot reach the daemon).
    #[error("{0}")]
    DockerException(String),
    /// `docker.errors.APIError` / `NotFound` (HTTP status >= 400).
    #[error("{message}")]
    APIError { status_code: u16, message: String },
    /// A `requests` exception the SDK lets through (connection lost mid-call).
    #[error("{0}")]
    RequestsError(String),
    /// Mock/replay had nothing scripted (not a Python exception).
    #[error(transparent)]
    Harness(#[from] ReplayMiss),
}

/// Factory for `docker.from_env()`.
pub trait DockerApi: Send + Sync {
    /// `docker.from_env()` (contacts the daemon for its API version).
    ///
    /// # Errors
    /// `DockerException("Error while fetching server API version: …")`.
    #[expect(clippy::wrong_self_convention, reason = "mirrors the Python SDK name docker.from_env()")]
    fn from_env(&self) -> Result<Box<dyn DockerClient>, DockerError>;
}

/// `docker.DockerClient` (the calls `stop_all_containers` makes).
pub trait DockerClient: Send {
    /// `client.containers.list(filters={key: value, ...})` (running containers only).
    ///
    /// # Errors
    /// `APIError`/`NotFound`, connection errors.
    fn list(&self, filters: &[(String, String)]) -> Result<Vec<Container>, DockerError>;
    /// `container.stop()`.
    ///
    /// # Errors
    /// `APIError`/`NotFound`, connection errors.
    fn stop(&self, container: &Container) -> Result<(), DockerError>;
    /// `container.remove()`.
    ///
    /// # Errors
    /// `APIError`/`NotFound`, connection errors.
    fn remove(&self, container: &Container) -> Result<(), DockerError>;
}

/// `APIError.__str__` (docker/errors.py).
#[must_use]
pub fn api_error_message(status_code: u16, url: &str, reason: &str, explanation: &str) -> String {
    let base = match status_code {
        400..=499 => format!("{status_code} Client Error for {url}: {reason}"),
        500..=599 => format!("{status_code} Server Error for {url}: {reason}"),
        // CATCH-ALL: the SDK raises APIError only for 4xx/5xx; the plain message is the
        // requests HTTPError text, which CPACT cannot reach.
        _ => format!("{status_code} {reason}"),
    };
    if explanation.is_empty() { base } else { format!("{base} (\"{explanation}\")") }
}

/// `urllib.parse.quote_plus` (requests' query encoding).
#[must_use]
pub fn quote_plus(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(char::from(b)),
            b' ' => out.push('+'),
            // CATCH-ALL: everything else is percent-encoded.
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The query string docker-py sends for `containers.list(filters=...)`:
/// `limit=-1&all=0&size=0&trunc_cmd=0&filters=<json>`.
#[must_use]
pub fn list_query(filters: &[(String, String)]) -> String {
    // utils.convert_filters: every value becomes a one-element list; json.dumps order.
    let body: Vec<String> = filters
        .iter()
        .map(|(k, v)| format!("{}: [{}]", cpact_pyshim::py_fmt::str_repr(k).replace('\'', "\""), json_str(v)))
        .collect();
    let json = format!("{{{}}}", body.join(", "));
    format!("limit=-1&all=0&size=0&trunc_cmd=0&filters={}", quote_plus(&json))
}

fn json_str(s: &str) -> String {
    let v = cpact_pyshim::value::PyValue::Str(s.to_owned());
    cpact_pyshim::py_json::dumps(&v, &cpact_pyshim::py_json::DumpOptions::default()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_texts() {
        assert_eq!(
            api_error_message(409, "http+docker://localnpipe/v1.47/containers/abc?v=False&link=False&force=False", "Conflict", "busy"),
            "409 Client Error for http+docker://localnpipe/v1.47/containers/abc?v=False&link=False&force=False: Conflict (\"busy\")"
        );
        assert_eq!(api_error_message(500, "u", "Internal Server Error", ""), "500 Server Error for u: Internal Server Error");
        assert_eq!(
            list_query(&[("label".into(), "cpact.managed=true".into())]),
            "limit=-1&all=0&size=0&trunc_cmd=0&filters=%7B%22label%22%3A+%5B%22cpact.managed%3Dtrue%22%5D%7D"
        );
    }
}
