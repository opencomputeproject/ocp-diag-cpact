// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Scripted docker SDK double.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use indexmap::IndexMap;

use super::{Container, DockerApi, DockerClient, DockerError};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The fake daemon.
#[derive(Debug, Clone, Default)]
pub struct MockDaemon {
    /// `from_env()` raises this (daemon unreachable).
    pub from_env_error: Option<DockerError>,
    /// Running containers with their labels (`key=value`).
    pub containers: Vec<(Container, Vec<String>)>,
    /// `list()` raises this.
    pub list_error: Option<DockerError>,
    /// Per container id: errors raised by successive `stop()` calls.
    pub stop_errors: IndexMap<String, VecDeque<DockerError>>,
    /// Per container id: errors raised by successive `remove()` calls.
    pub remove_errors: IndexMap<String, VecDeque<DockerError>>,
    /// Calls made, in order (`from_env`, `list label=…`, `stop <id>`, `remove <id>`).
    pub calls: Vec<String>,
}

/// `docker` double over a shared [`MockDaemon`].
#[derive(Clone, Default)]
pub struct MockDockerApi {
    daemon: Arc<Mutex<MockDaemon>>,
}

impl MockDockerApi {
    #[must_use]
    pub fn new(daemon: MockDaemon) -> Self {
        Self { daemon: Arc::new(Mutex::new(daemon)) }
    }

    /// Inspect or edit the daemon state.
    pub fn with_daemon<R>(&self, f: impl FnOnce(&mut MockDaemon) -> R) -> R {
        f(&mut lock(&self.daemon))
    }
}

impl DockerApi for MockDockerApi {
    fn from_env(&self) -> Result<Box<dyn DockerClient>, DockerError> {
        let mut d = lock(&self.daemon);
        d.calls.push("from_env".to_owned());
        if let Some(e) = d.from_env_error.clone() {
            return Err(e);
        }
        Ok(Box::new(MockDockerClient { daemon: Arc::clone(&self.daemon) }))
    }
}

struct MockDockerClient {
    daemon: Arc<Mutex<MockDaemon>>,
}

impl DockerClient for MockDockerClient {
    fn list(&self, filters: &[(String, String)]) -> Result<Vec<Container>, DockerError> {
        let mut d = lock(&self.daemon);
        let shown: Vec<String> = filters.iter().map(|(k, v)| format!("{k}={v}")).collect();
        d.calls.push(format!("list {}", shown.join(",")));
        if let Some(e) = d.list_error.clone() {
            return Err(e);
        }
        let labels: Vec<&String> = filters.iter().filter(|(k, _)| k == "label").map(|(_, v)| v).collect();
        Ok(d.containers
            .iter()
            .filter(|(_, l)| labels.iter().all(|want| l.contains(want)))
            .map(|(c, _)| c.clone())
            .collect())
    }

    fn stop(&self, container: &Container) -> Result<(), DockerError> {
        let mut d = lock(&self.daemon);
        d.calls.push(format!("stop {}", container.id));
        match d.stop_errors.get_mut(&container.id).and_then(VecDeque::pop_front) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn remove(&self, container: &Container) -> Result<(), DockerError> {
        let mut d = lock(&self.daemon);
        d.calls.push(format!("remove {}", container.id));
        if let Some(e) = d.remove_errors.get_mut(&container.id).and_then(VecDeque::pop_front) {
            return Err(e);
        }
        d.containers.retain(|(c, _)| c.id != container.id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_filter_and_errors() {
        let c = |id: &str| Container { id: id.into(), name: format!("n-{id}") };
        let mut daemon = MockDaemon::default();
        daemon.containers.push((c("a"), vec!["cpact.managed=true".into()]));
        daemon.containers.push((c("b"), vec![]));
        daemon.remove_errors.entry("a".into()).or_default().push_back(DockerError::APIError {
            status_code: 409,
            message: "409 Client Error for u: Conflict (\"busy\")".into(),
        });
        let api = MockDockerApi::new(daemon);
        let client = api.from_env().unwrap();
        let filters = [("label".to_owned(), "cpact.managed=true".to_owned())];
        let listed = client.list(&filters).unwrap();
        assert_eq!(listed, vec![c("a")]);
        client.stop(&listed[0]).unwrap();
        assert_eq!(client.remove(&listed[0]).unwrap_err().to_string(), "409 Client Error for u: Conflict (\"busy\")");
        client.remove(&listed[0]).unwrap();
        assert!(client.list(&filters).unwrap().is_empty());
        assert_eq!(api.with_daemon(|d| d.calls.clone()).len(), 6);
        api.with_daemon(|d| d.from_env_error = Some(DockerError::DockerException("Error while fetching server API version: x".into())));
        assert!(api.from_env().is_err());
    }
}
