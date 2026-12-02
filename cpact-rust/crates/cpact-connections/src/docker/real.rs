// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Real docker SDK boundary over `bollard`, on a private current-thread runtime.
//!
//! Mirrors docker 7.1.0: `from_env()` reads `DOCKER_HOST` (default
//! `npipe:////./pipe/docker_engine` on Windows, `unix:///var/run/docker.sock`
//! elsewhere) and fetches the server API version; `containers.list(filters=…)` lists
//! then inspects each container; `stop()` / `remove()` (`v=False, link=False,
//! force=False`). Error texts are rebuilt from the status code, the daemon's message
//! and the URL docker-py would have used (`http+docker://localnpipe/v{api}/…`).
//!
//! Verified against the oracle: the unreachable named pipe on Windows. Everything
//! else is UNVERIFIED until a lab capture with a Docker daemon exists. Not covered:
//! `DOCKER_TLS_VERIFY`/`DOCKER_CERT_PATH` (TLS to a remote daemon; bollard's `ssl`
//! feature is not enabled) and `ssh://` hosts.

use std::collections::HashMap;
use std::time::Duration;

use bollard::Docker;
use bollard::errors::Error as BollardError;
use bollard::query_parameters::{ListContainersOptions, RemoveContainerOptions, StopContainerOptions};

use super::{Container, DockerApi, DockerClient, DockerError, api_error_message, list_query};
use crate::http::UrlParts;
use crate::pyerr::PyOsError;
use crate::rt::RtThread;

/// docker-py `DEFAULT_TIMEOUT_SECONDS`.
const SDK_TIMEOUT: Duration = Duration::from_secs(60);

/// `docker` over bollard.
#[derive(Debug, Clone, Default)]
pub struct RealDockerApi {
    host: Option<String>,
}

impl RealDockerApi {
    /// `docker.from_env()` semantics (`DOCKER_HOST` or the platform default).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Use `host` instead of `DOCKER_HOST` (tests, explicit configuration).
    #[must_use]
    pub fn with_host(host: &str) -> Self {
        Self { host: Some(host.to_owned()) }
    }

    fn host(&self) -> String {
        self.host.clone().or_else(|| std::env::var("DOCKER_HOST").ok().filter(|h| !h.is_empty())).unwrap_or_else(|| {
            if cfg!(windows) { "npipe:////./pipe/docker_engine".to_owned() } else { "unix:///var/run/docker.sock".to_owned() }
        })
    }
}

/// docker-py's `base_url` as it appears in error URLs.
fn sdk_base_url(host: &str) -> String {
    if host.starts_with("npipe://") {
        "http+docker://localnpipe".to_owned()
    } else if host.starts_with("unix://") {
        "http+docker://localhost".to_owned()
    } else if let Some(rest) = host.strip_prefix("tcp://") {
        format!("http://{}", rest.trim_end_matches('/'))
    } else {
        host.trim_end_matches('/').to_owned()
    }
}

fn io_cause<'a>(e: &'a (dyn std::error::Error + 'static)) -> Option<&'a std::io::Error> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(c) = cur {
        if let Some(io) = c.downcast_ref::<std::io::Error>() {
            return Some(io);
        }
        cur = c.source();
    }
    None
}

/// The `requests` text for a transport failure on `path` (TCP hosts), else bollard's.
fn transport_text(host: &str, path: &str, e: &BollardError) -> String {
    if let (Some(rest), Some(io)) = (host.strip_prefix("tcp://"), io_cause(e))
        && io.kind() == std::io::ErrorKind::ConnectionRefused
        && let Ok(url) = UrlParts::parse(&format!("http://{}{path}", rest.trim_end_matches('/')))
    {
        return url.new_connection_error(&PyOsError::from_io(io, None)).to_string();
    }
    // CATCH-ALL: no verified wording for other transport failures. UNVERIFIED.
    e.to_string()
}

fn version_error(host: &str, e: &BollardError) -> DockerError {
    let cause = match e {
        BollardError::SocketNotFoundError(_) if host.starts_with("npipe://") => npipe_error(2, "The system cannot find the file specified"),
        BollardError::SocketNotFoundError(_) => {
            "('Connection aborted.', FileNotFoundError(2, 'No such file or directory'))".to_owned()
        }
        other => match io_cause(other) {
            Some(io) if host.starts_with("npipe://") && io.raw_os_error().is_some() => {
                let os = PyOsError::from_io(io, None);
                npipe_error(os.winerror.unwrap_or_default(), os.strerror.as_deref().unwrap_or(""))
            }
            // CATCH-ALL: TCP hosts get requests' wording, others bollard's (UNVERIFIED).
            _ => transport_text(host, "/version", other),
        },
    };
    DockerError::DockerException(format!("Error while fetching server API version: {cause}"))
}

/// `pywintypes.error(winerror, 'CreateFile', message)` as docker's npipe transport
/// lets it through (verified for winerror 2). pywin32 keeps FormatMessage's final
/// period, which CPython's `OSError` text (and [`PyOsError`]) strips.
fn npipe_error(winerror: i64, strerror: &str) -> String {
    let text = if strerror.ends_with('.') { strerror.to_owned() } else { format!("{strerror}.") };
    format!("({winerror}, 'CreateFile', {})", cpact_pyshim::py_fmt::str_repr(&text))
}

impl DockerApi for RealDockerApi {
    fn from_env(&self) -> Result<Box<dyn DockerClient>, DockerError> {
        let host = self.host();
        let rt = RtThread::start("cpact-docker").map_err(|e| DockerError::DockerException(e.to_string()))?;
        let docker = {
            let _guard = rt.handle().enter();
            Docker::connect_with_host(&host).map_err(|e| version_error(&host, &e))?.with_timeout(SDK_TIMEOUT)
        };
        let version = rt.block_on(docker.version()).map_err(|e| version_error(&host, &e))?;
        Ok(Box::new(RealDockerClient {
            base: sdk_base_url(&host),
            api: version.api_version.unwrap_or_default(),
            host,
            docker,
            rt,
        }))
    }
}

struct RealDockerClient {
    rt: RtThread,
    docker: Docker,
    host: String,
    base: String,
    /// Server API version (docker-py builds URLs with it).
    api: String,
}

impl RealDockerClient {
    fn url(&self, path: &str) -> String {
        format!("{}/v{}{path}", self.base, self.api)
    }

    fn map(&self, e: &BollardError, path: &str) -> DockerError {
        match e {
            BollardError::DockerResponseServerError { status_code, message } if *status_code >= 400 => {
                let reason = ureq::http::StatusCode::from_u16(*status_code)
                    .ok()
                    .and_then(|s| s.canonical_reason())
                    .unwrap_or_default();
                DockerError::APIError {
                    status_code: *status_code,
                    message: api_error_message(*status_code, &self.url(path), reason, message),
                }
            }
            other => DockerError::RequestsError(transport_text(&self.host, &format!("/v{}{path}", self.api), other)),
        }
    }
}

impl DockerClient for RealDockerClient {
    fn list(&self, filters: &[(String, String)]) -> Result<Vec<Container>, DockerError> {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for (k, v) in filters {
            map.entry(k.clone()).or_default().push(v.clone());
        }
        let opts = ListContainersOptions { all: false, limit: Some(-1), size: false, filters: Some(map) };
        let summaries = self
            .rt
            .block_on(self.docker.list_containers(Some(opts)))
            .map_err(|e| self.map(&e, &format!("/containers/json?{}", list_query(filters))))?;
        let mut out = Vec::new();
        for s in summaries {
            // ContainerCollection.list: `[self.get(r['Id']) for r in resp]`.
            let id = s.id.unwrap_or_default();
            let path = format!("/containers/{id}/json");
            let attrs = self.rt.block_on(self.docker.inspect_container(&id, None)).map_err(|e| self.map(&e, &path))?;
            let name = attrs.name.unwrap_or_default().trim_start_matches('/').to_owned();
            out.push(Container { id, name });
        }
        Ok(out)
    }

    fn stop(&self, container: &Container) -> Result<(), DockerError> {
        let path = format!("/containers/{}/stop", container.id);
        self.rt
            .block_on(self.docker.stop_container(&container.id, None::<StopContainerOptions>))
            .map_err(|e| self.map(&e, &path))
    }

    fn remove(&self, container: &Container) -> Result<(), DockerError> {
        let path = format!("/containers/{}?v=False&link=False&force=False", container.id);
        let opts = RemoveContainerOptions { v: false, force: false, link: false };
        self.rt.block_on(self.docker.remove_container(&container.id, Some(opts))).map_err(|e| self.map(&e, &path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn missing_daemon_matches_the_oracle() {
        if cfg!(windows) {
            let e = RealDockerApi::with_host("npipe:////./pipe/cpact_test_no_such_pipe").from_env().err().unwrap();
            assert_eq!(
                e.to_string(),
                "Error while fetching server API version: (2, 'CreateFile', 'The system cannot find the file specified.')"
            );
        } else {
            let e = RealDockerApi::with_host("unix:///tmp/cpact_test_no_such.sock").from_env().err().unwrap();
            assert!(e.to_string().starts_with("Error while fetching server API version: "));
        }
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let e = RealDockerApi::with_host(&format!("tcp://127.0.0.1:{port}")).from_env().err().unwrap();
        assert!(
            e.to_string().starts_with(&format!(
                "Error while fetching server API version: HTTPConnectionPool(host='127.0.0.1', port={port}): Max retries exceeded with url: /version (Caused by NewConnectionError("
            )),
            "{e}"
        );
    }

    fn respond(request: &str) -> String {
        let line = request.lines().next().unwrap_or_default();
        let (status, body) = if line.contains("/version") {
            ("200 OK", r#"{"ApiVersion":"1.47","Version":"27.0.0"}"#.to_owned())
        } else if line.starts_with("GET") && line.contains("/containers/json") {
            assert!(line.contains("filters="), "{line}");
            ("200 OK", r#"[{"Id":"abc123","Names":["/cpact-prime95"]}]"#.to_owned())
        } else if line.starts_with("GET") && line.contains("/containers/abc123/json") {
            ("200 OK", r#"{"Id":"abc123","Name":"/cpact-prime95"}"#.to_owned())
        } else if line.starts_with("POST") && line.contains("/containers/abc123/stop") {
            ("304 Not Modified", String::new())
        } else if line.starts_with("DELETE") {
            ("409 Conflict", r#"{"message":"You cannot remove a running container"}"#.to_owned())
        } else {
            ("404 Not Found", r#"{"message":"page not found"}"#.to_owned())
        };
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn fake_daemon_list_stop_remove() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = s.read(&mut chunk) else { break };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let _ = s.write_all(respond(&String::from_utf8_lossy(&buf)).as_bytes());
            }
        });
        let client = RealDockerApi::with_host(&format!("tcp://127.0.0.1:{port}")).from_env().unwrap();
        let listed = client.list(&[("label".into(), "cpact.managed=true".into())]).unwrap();
        assert_eq!(listed, vec![Container { id: "abc123".into(), name: "cpact-prime95".into() }]);
        client.stop(&listed[0]).unwrap();
        let e = client.remove(&listed[0]).unwrap_err();
        assert_eq!(
            e.to_string(),
            format!(
                "409 Client Error for http://127.0.0.1:{port}/v1.47/containers/abc123?v=False&link=False&force=False: Conflict (\"You cannot remove a running container\")"
            )
        );
    }
}
