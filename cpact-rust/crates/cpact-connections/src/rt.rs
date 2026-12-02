// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Private async runtime for the `russh` and `bollard` impls (architecture-patterns §18).
//!
//! Each real client owns one [`RtThread`]: a current-thread `tokio` runtime driven by
//! its own background thread. Synchronous trait methods hand futures to it with
//! [`RtThread::block_on`] (the future runs on the caller's thread while the driver
//! thread runs the I/O and timer drivers and spawned tasks, such as a russh session
//! loop or a channel pump). No future, runtime or handle crosses a trait boundary.

use std::future::Future;
use std::sync::Mutex;
use std::thread::JoinHandle;

use tokio::runtime::Handle;
use tokio::sync::oneshot;

/// A current-thread runtime running on a dedicated thread until dropped.
#[derive(Debug)]
pub struct RtThread {
    handle: Handle,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl RtThread {
    /// Start the runtime thread.
    ///
    /// # Errors
    /// Runtime construction or thread spawn failure.
    pub fn start(name: &str) -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let handle = runtime.handle().clone();
        let (tx, rx) = oneshot::channel::<()>();
        let join = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
            // Drives I/O, timers and spawned tasks until shutdown (or until every
            // sender is gone, which is the same thing).
            let _closed = runtime.block_on(rx);
            runtime.shutdown_background();
        })?;
        Ok(Self { handle, shutdown: Mutex::new(Some(tx)), join: Mutex::new(Some(join)) })
    }

    /// Run `fut` to completion from a synchronous caller.
    ///
    /// Must not be called from inside this runtime (no trait method is).
    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        self.handle.block_on(fut)
    }

    /// `block_on` with a time limit (the timer is created inside the runtime context,
    /// which `tokio::time` requires).
    ///
    /// # Errors
    /// `Elapsed` when `limit` passes first.
    pub fn block_on_timeout<F: Future>(
        &self,
        limit: std::time::Duration,
        fut: F,
    ) -> Result<F::Output, tokio::time::error::Elapsed> {
        self.handle.block_on(async move { tokio::time::timeout(limit, fut).await })
    }

    /// Spawn a background task on the runtime.
    pub fn spawn<F>(&self, fut: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle.spawn(fut)
    }

    /// The runtime handle (for code that must enter the runtime context, such as
    /// `tokio::net::TcpStream::from_std`).
    #[must_use]
    pub fn handle(&self) -> &Handle {
        &self.handle
    }
}

impl Drop for RtThread {
    fn drop(&mut self) {
        let tx = self.shutdown.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(tx) = tx {
            let _ignored = tx.send(());
        }
        let join = self.join.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(join) = join
            && join.thread().id() != std::thread::current().id()
        {
            let _ignored = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timers_and_spawned_tasks_run_while_caller_blocks() {
        let rt = RtThread::start("rt-test").unwrap();
        let (tx, rx) = oneshot::channel();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = tx.send(7);
        });
        assert_eq!(rt.block_on(rx).unwrap(), 7);
        let t = rt.block_on_timeout(Duration::from_millis(10), std::future::pending::<()>());
        assert!(t.is_err());
    }
}
