//! Bounded worker pool with in-flight deduplication by key.
//!
//! Shared by both the Windows Cloud Files adapter (upload and hydration pools)
//! and the Linux FUSE adapter (upload pool) so concurrency and memory stay
//! strictly bounded under burst writes.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};

/// Outcome of attempting to enqueue a job into [`DedupPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueResult {
    /// Accepted into the queue for execution.
    Queued,
    /// A job with the same key is already queued or running; marked for re-check
    /// when the active job finishes.
    Deduplicated,
    /// The bounded queue is currently at capacity; try again when a slot frees up.
    Full,
    /// The pool has been closed for shutdown.
    Closed,
}

struct PoolState<J> {
    queue: VecDeque<(String, J)>,
    /// Keys currently queued or running, mapped to whether a duplicate submission
    /// arrived while the key was active (`dirty_again`).
    active: HashMap<String, bool>,
    /// Jobs whose `handler` returned and whose `on_done` callback is currently running.
    finishing: usize,
    /// Set when an enqueue was rejected with `EnqueueResult::Full` so completion
    /// notifies the caller to re-dispatch remaining work.
    backpressured: bool,
    max_queued: usize,
    closed: bool,
}

/// Fixed-size worker pool with bounded queue capacity and per-key in-flight
/// deduplication.
pub struct DedupPool<J> {
    state: Arc<(Mutex<PoolState<J>>, Condvar)>,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl<J: Send + 'static> DedupPool<J> {
    /// Spawns `max_workers` background threads (at least 1) bounded to `max_queued`
    /// pending items.
    ///
    /// For each job, `handler(job)` runs on a worker thread without holding the
    /// pool lock. Once `handler` finishes, the key is removed from the active set
    /// and `on_done(result, dirty_again, backpressured)` is called before idle
    /// waiters are woken.
    pub fn new<R, H, D>(name_prefix: &str, max_workers: usize, max_queued: usize, handler: H, on_done: D) -> Self
    where
        R: Send + 'static,
        H: Fn(J) -> R + Send + Sync + 'static,
        D: Fn(R, bool, bool) + Send + Sync + 'static,
    {
        let worker_count = max_workers.max(1);
        let state = Arc::new((
            Mutex::new(PoolState {
                queue: VecDeque::new(),
                active: HashMap::new(),
                finishing: 0,
                backpressured: false,
                max_queued: max_queued.max(1),
                closed: false,
            }),
            Condvar::new(),
        ));
        let handler = Arc::new(handler);
        let on_done = Arc::new(on_done);
        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let state = state.clone();
            let handler = handler.clone();
            let on_done = on_done.clone();
            let thread_name = format!("{name_prefix}-{idx}");
            if let Ok(handle) = std::thread::Builder::new().name(thread_name).spawn(move || {
                let (lock, cvar) = &*state;
                loop {
                    let (key, job) = {
                        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
                        loop {
                            if st.closed {
                                return;
                            }
                            if let Some(item) = st.queue.pop_front() {
                                break item;
                            }
                            st = cvar.wait(st).unwrap_or_else(|p| p.into_inner());
                        }
                    };
                    let started = std::time::Instant::now();
                    let result = handler(job);
                    let handler_ms = started.elapsed().as_millis() as u64;
                    if handler_ms >= 500 {
                        tracing::warn!(
                            target: "bd::pool",
                            duration_ms = handler_ms,
                            "slow dedup pool job"
                        );
                    }
                    let (dirty_again, backpressured) = {
                        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
                        let dirty_again = st.active.remove(&key).unwrap_or(false);
                        let backpressured = std::mem::take(&mut st.backpressured);
                        st.finishing += 1;
                        (dirty_again, backpressured)
                    };
                    on_done(result, dirty_again, backpressured);
                    {
                        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
                        st.finishing -= 1;
                        if st.active.is_empty() && st.finishing == 0 {
                            cvar.notify_all();
                        }
                    }
                }
            }) {
                workers.push(handle);
            }
        }
        Self {
            state,
            workers: Mutex::new(workers),
        }
    }

    /// Attempts to enqueue `job` under `key`.
    pub fn enqueue(&self, key: String, job: J) -> EnqueueResult {
        let (lock, cvar) = &*self.state;
        let lock_started = std::time::Instant::now();
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        let lock_wait_ms = lock_started.elapsed().as_millis() as u64;
        if lock_wait_ms >= 25 {
            tracing::warn!(
                target: "bd::pool",
                lock_wait_ms,
                "dedup pool enqueue lock contention"
            );
        }
        if st.closed {
            return EnqueueResult::Closed;
        }
        if let Some(dirty_again) = st.active.get_mut(&key) {
            *dirty_again = true;
            return EnqueueResult::Deduplicated;
        }
        if st.queue.len() >= st.max_queued {
            st.backpressured = true;
            tracing::warn!(
                target: "bd::pool",
                queued = st.queue.len(),
                max_queued = st.max_queued,
                "dedup pool queue full (backpressure)"
            );
            return EnqueueResult::Full;
        }
        st.active.insert(key.clone(), false);
        st.queue.push_back((key, job));
        cvar.notify_one();
        EnqueueResult::Queued
    }

    /// True if `key` is currently queued or running.
    pub fn is_active(&self, key: &str) -> bool {
        let (lock, _) = &*self.state;
        lock.lock().unwrap_or_else(|p| p.into_inner()).active.contains_key(key)
    }

    /// Marks an already-active key as needing a re-check when its active job
    /// finishes. Returns `true` if the key was active.
    pub fn mark_dirty_if_active(&self, key: &str) -> bool {
        let (lock, _) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(dirty_again) = st.active.get_mut(key) {
            *dirty_again = true;
            true
        } else {
            false
        }
    }

    /// Blocks until all queued and running jobs (and their `on_done` callbacks)
    /// have completed, or until the pool is closed.
    pub fn wait_idle(&self) {
        let (lock, cvar) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !st.closed && (!st.active.is_empty() || st.finishing > 0) {
            st = cvar.wait(st).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Signals all workers to stop accepting new work and clears queued jobs.
    /// Non-blocking; call [`DedupPool::shutdown`] to join worker threads.
    pub fn close(&self) {
        let (lock, cvar) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.closed = true;
        st.queue.clear();
        st.active.clear();
        cvar.notify_all();
    }

    /// Closes the pool and joins all worker threads.
    pub fn shutdown(&self) {
        self.close();
        let handles = std::mem::take(&mut *self.workers.lock().unwrap_or_else(|p| p.into_inner()));
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl<J> Drop for DedupPool<J> {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
            st.closed = true;
            st.queue.clear();
            st.active.clear();
            cvar.notify_all();
        }
        let handles = std::mem::take(&mut *self.workers.lock().unwrap_or_else(|p| p.into_inner()));
        for handle in handles {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn bounded_concurrency_never_exceeds_worker_limit() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicUsize::new(0));

        let active_in = active.clone();
        let peak_in = peak.clone();
        let done_in = done.clone();
        let pool = DedupPool::new(
            "test-bound",
            3,
            32,
            move |_id: usize| {
                let now = active_in.fetch_add(1, Ordering::SeqCst) + 1;
                peak_in.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(40));
                active_in.fetch_sub(1, Ordering::SeqCst);
            },
            move |(), _, _| {
                done_in.fetch_add(1, Ordering::SeqCst);
            },
        );

        for i in 0..12 {
            assert_eq!(pool.enqueue(format!("k-{i}"), i), EnqueueResult::Queued);
        }
        pool.wait_idle();
        assert_eq!(done.load(Ordering::SeqCst), 12);
        let observed_peak = peak.load(Ordering::SeqCst);
        assert!(
            observed_peak >= 2,
            "expected concurrent execution, peak={observed_peak}"
        );
        assert!(observed_peak <= 3, "exceeded worker bound: peak={observed_peak}");
        pool.shutdown();
    }

    #[test]
    fn in_flight_deduplication_collapses_duplicates_and_flags_dirty_again() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let dirty_flags = Arc::new(Mutex::new(Vec::new()));

        let gate_in = gate.clone();
        let started_in = started.clone();
        let dirty_in = dirty_flags.clone();
        let pool = DedupPool::new(
            "test-dedup",
            2,
            16,
            move |job: &'static str| {
                {
                    let mut s = started_in.0.lock().unwrap();
                    *s = true;
                    started_in.1.notify_all();
                }
                let mut g = gate_in.0.lock().unwrap();
                while !*g {
                    g = gate_in.1.wait(g).unwrap();
                }
                job
            },
            move |job, dirty_again, _| {
                dirty_in.lock().unwrap().push((job, dirty_again));
            },
        );

        assert_eq!(pool.enqueue("file-a".into(), "first"), EnqueueResult::Queued);
        {
            let mut s = started.0.lock().unwrap();
            while !*s {
                s = started.1.wait(s).unwrap();
            }
        }
        assert_eq!(pool.enqueue("file-a".into(), "second"), EnqueueResult::Deduplicated);
        assert_eq!(pool.enqueue("file-a".into(), "third"), EnqueueResult::Deduplicated);
        assert!(pool.is_active("file-a"));

        {
            let mut g = gate.0.lock().unwrap();
            *g = true;
            gate.1.notify_all();
        }
        pool.wait_idle();
        assert!(!pool.is_active("file-a"));
        assert_eq!(*dirty_flags.lock().unwrap(), vec![("first", true)]);
        pool.shutdown();
    }

    #[test]
    fn queue_cap_returns_full_and_signals_backpressure_on_completion() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let backpressured_seen = Arc::new(AtomicUsize::new(0));

        let gate_in = gate.clone();
        let started_in = started.clone();
        let bp_in = backpressured_seen.clone();
        let pool = DedupPool::new(
            "test-cap",
            1,
            1,
            move |id: usize| {
                if id == 0 {
                    {
                        let mut s = started_in.0.lock().unwrap();
                        *s = true;
                        started_in.1.notify_all();
                    }
                    let mut g = gate_in.0.lock().unwrap();
                    while !*g {
                        g = gate_in.1.wait(g).unwrap();
                    }
                }
            },
            move |(), _, bp| {
                if bp {
                    bp_in.fetch_add(1, Ordering::SeqCst);
                }
            },
        );

        assert_eq!(pool.enqueue("k0".into(), 0), EnqueueResult::Queued);
        {
            let mut s = started.0.lock().unwrap();
            while !*s {
                s = started.1.wait(s).unwrap();
            }
        }
        assert_eq!(pool.enqueue("k1".into(), 1), EnqueueResult::Queued);
        assert_eq!(pool.enqueue("k2".into(), 2), EnqueueResult::Full);

        {
            let mut g = gate.0.lock().unwrap();
            *g = true;
            gate.1.notify_all();
        }
        pool.wait_idle();
        assert!(backpressured_seen.load(Ordering::SeqCst) >= 1);
        pool.shutdown();
        assert_eq!(pool.enqueue("k3".into(), 3), EnqueueResult::Closed);
    }
}
