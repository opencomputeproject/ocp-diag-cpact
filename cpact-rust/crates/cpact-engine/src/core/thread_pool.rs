// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `concurrent.futures.ThreadPoolExecutor` as CPACT uses it (Python 3.11
//! `Lib/concurrent/futures/thread.py`, `_base.py`) on `std::thread`.
//!
//! CPACT creates `ThreadPoolExecutor(max_workers=5)` in `Orchestrator.__init__` and
//! `ScenarioRunner.__init__` (when no pool is passed), hands it down to every executor
//! and calls `shutdown(wait=True)`; no CPACT code path submits work to it (continued
//! steps run as connection background tasks, and `info.get("future")` is always
//! `None`). The pool therefore never starts a thread in a CPACT run, in Python and here.
//! The submission API is still the stdlib's, so the type is a faithful stand-in:
//!
//! * `submit(fn)` queues work in submission order and starts a worker when no worker is
//!   idle and fewer than `max_workers` exist (`_adjust_thread_count`); workers are named
//!   `ThreadPoolExecutor-<n>_<i>`;
//! * `Future::result(timeout)` blocks until the work finished (or the timeout elapsed:
//!   `TimeoutError`), then returns the value or the exception the work raised;
//! * `submit` after `shutdown` raises `RuntimeError('cannot schedule new futures after
//!   shutdown')`; `shutdown(wait=True)` lets queued work finish and joins the workers.
//!
//! Inherently racy in Python too: which worker runs which item and the interleaving of
//! log lines from concurrently running items (not reachable from CPACT).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpact_pyshim::py_exception::PyException;

type Job = Box<dyn FnOnce() + Send + 'static>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `ThreadPoolExecutor._counter`.
static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Shared {
    queue: Mutex<PoolState>,
    cond: Condvar,
}

struct PoolState {
    jobs: VecDeque<Job>,
    shutdown: bool,
    /// _idle_semaphore's value (released by a worker after each work item).
    idle: usize,
}

/// `concurrent.futures.ThreadPoolExecutor`.
pub struct ThreadPoolExecutor {
    max_workers: usize,
    name: String,
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for ThreadPoolExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadPoolExecutor").field("max_workers", &self.max_workers).finish_non_exhaustive()
    }
}

impl ThreadPoolExecutor {
    /// `ThreadPoolExecutor(max_workers=n)`.
    #[must_use]
    pub fn new(max_workers: usize) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        Self {
            max_workers,
            name: format!("ThreadPoolExecutor-{n}"),
            shared: Arc::new(Shared {
                queue: Mutex::new(PoolState { jobs: VecDeque::new(), shutdown: false, idle: 0 }),
                cond: Condvar::new(),
            }),
            threads: Mutex::new(Vec::new()),
        }
    }

    /// `executor.submit(fn)`.
    ///
    /// # Errors
    /// `RuntimeError: cannot schedule new futures after shutdown`.
    pub fn submit<T, F>(&self, f: F) -> Result<Future<T>, PyException>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, PyException> + Send + 'static,
    {
        let future = Future::<T>::new();
        let slot = Arc::clone(&future.inner);
        let job: Job = Box::new(move || {
            let outcome = f();
            let mut st = lock(&slot.state);
            *st = Some(outcome);
            slot.cond.notify_all();
        });
        let start_worker = {
            let mut st = lock(&self.shared.queue);
            if st.shutdown {
                return Err(PyException::builtin("RuntimeError", "cannot schedule new futures after shutdown"));
            }
            st.jobs.push_back(job);
            // _adjust_thread_count: if self._idle_semaphore.acquire(timeout=0): return,
            // else start a worker if fewer than max_workers exist.
            if st.idle > 0 {
                st.idle = st.idle.saturating_sub(1);
                false
            } else {
                true
            }
        };
        self.shared.cond.notify_one();
        if start_worker {
            let mut threads = lock(&self.threads);
            if threads.len() < self.max_workers {
                let shared = Arc::clone(&self.shared);
                let name = format!("{}_{}", self.name, threads.len());
                // A failed spawn leaves the item queued for an existing worker (Python
                // raises from `Thread.start`; unreachable in practice).
                if let Ok(handle) = std::thread::Builder::new().name(name).spawn(move || worker(&shared)) {
                    threads.push(handle);
                }
            }
        }
        Ok(future)
    }

    /// `executor.shutdown(wait=wait)`.
    pub fn shutdown(&self, wait: bool) {
        {
            let mut st = lock(&self.shared.queue);
            st.shutdown = true;
        }
        self.shared.cond.notify_all();
        if wait {
            let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *lock(&self.threads));
            for h in handles {
                // A panicking work item is a bug the program backstop reports.
                let _ = h.join();
            }
        }
    }
}

fn worker(shared: &Shared) {
    loop {
        let job = {
            let mut st = lock(&shared.queue);
            loop {
                if let Some(job) = st.jobs.pop_front() {
                    break Some(job);
                }
                if st.shutdown {
                    break None;
                }
                st = shared.cond.wait(st).unwrap_or_else(PoisonError::into_inner);
            }
        };
        match job {
            Some(job) => {
                job();
                // executor._idle_semaphore.release()
                let mut st = lock(&shared.queue);
                st.idle = st.idle.saturating_add(1);
            }
            None => return,
        }
    }
}

struct FutureInner<T> {
    state: Mutex<Option<Result<T, PyException>>>,
    cond: Condvar,
}

/// `concurrent.futures.Future`.
pub struct Future<T> {
    inner: Arc<FutureInner<T>>,
}

impl<T> std::fmt::Debug for Future<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Future").finish_non_exhaustive()
    }
}

impl<T> Future<T> {
    fn new() -> Self {
        Self { inner: Arc::new(FutureInner { state: Mutex::new(None), cond: Condvar::new() }) }
    }

    /// `future.done()`.
    #[must_use]
    pub fn done(&self) -> bool {
        lock(&self.inner.state).is_some()
    }
}

impl<T: Clone> Future<T> {
    /// `future.result(timeout)`.
    ///
    /// # Errors
    /// `TimeoutError` when not done within `timeout` seconds; the work's exception.
    pub fn result(&self, timeout: Option<f64>) -> Result<T, PyException> {
        let deadline = timeout.map(|t| Instant::now().checked_add(Duration::try_from_secs_f64(t.max(0.0)).unwrap_or(Duration::ZERO)));
        let mut st = lock(&self.inner.state);
        loop {
            if let Some(outcome) = st.as_ref() {
                return outcome.clone();
            }
            match deadline {
                None | Some(None) => st = self.inner.cond.wait(st).unwrap_or_else(PoisonError::into_inner),
                Some(Some(d)) => {
                    let now = Instant::now();
                    if now >= d {
                        return Err(PyException::builtin("TimeoutError", ""));
                    }
                    st = self.inner.cond.wait_timeout(st, d.saturating_duration_since(now)).unwrap_or_else(PoisonError::into_inner).0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submit_result_shutdown() {
        let pool = ThreadPoolExecutor::new(2);
        let futures: Vec<Future<i64>> = (0..5).map(|i| pool.submit(move || Ok(i * 10)).unwrap()).collect();
        let values: Vec<i64> = futures.iter().map(|f| f.result(None).unwrap()).collect();
        assert_eq!(values, [0, 10, 20, 30, 40]);
        let failing = pool.submit(|| -> Result<i64, PyException> { Err(PyException::builtin("ValueError", "x")) }).unwrap();
        assert_eq!(failing.result(Some(10.0)).unwrap_err().final_line(), "ValueError: x");
        let slow = pool
            .submit(|| {
                std::thread::sleep(Duration::from_millis(200));
                Ok(1)
            })
            .unwrap();
        assert_eq!(slow.result(Some(0.01)).unwrap_err().final_line(), "TimeoutError");
        pool.shutdown(true);
        assert!(slow.done());
        assert_eq!(
            pool.submit(|| Ok(0)).unwrap_err().message,
            "cannot schedule new futures after shutdown"
        );
    }

    #[test]
    fn unused_pool_starts_no_thread() {
        let pool = ThreadPoolExecutor::new(5);
        pool.shutdown(true);
        assert!(lock(&pool.threads).is_empty());
    }
}
