//! Ordered background move/rename queue for Cloud Files callbacks.
//!
//! Keeps `Filter::finish` non-blocking on Windows' Cloud Files callback threadpool
//! while preserving strict FIFO causal order between dependent moves/renames.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::Source;

/// Maximum retries for a move that failed due to transient network/throttling issues.
const MAX_MOVE_RETRIES: u8 = 5;

#[derive(Debug, Clone)]
pub struct QueuedMove {
    pub id: String,
    pub parent_id: String,
    pub name: String,
    pub path: PathBuf,
    pub attempts: u8,
}

#[derive(Default)]
struct MoveState {
    queue: VecDeque<QueuedMove>,
    in_flight: Option<String>,
    closed: bool,
}

pub struct MoveQueue {
    state: Mutex<MoveState>,
    wake: Condvar,
}

impl MoveQueue {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MoveState::default()),
            wake: Condvar::new(),
        }
    }

    pub fn push(&self, item: QueuedMove) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.closed {
            tracing::debug!(target: "bd::cloudfiles", id = %item.id, "move_queue push ignored: queue closed");
            return;
        }
        st.queue.push_back(item);
        tracing::debug!(target: "bd::cloudfiles", queued = st.queue.len(), "enqueued CloudFiles move");
        self.wake.notify_one();
    }

    pub fn contains(&self, id: &str) -> bool {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.in_flight.as_deref() == Some(id) || st.queue.iter().any(|q| q.id == id)
    }

    pub fn close(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.closed = true;
        self.wake.notify_all();
    }
}

pub fn spawn_move_worker<F>(
    moves: Arc<MoveQueue>,
    source: Arc<dyn Source>,
    stale: Arc<AtomicBool>,
    retry_base: Duration,
    mut on_success: F,
) -> Option<std::thread::JoinHandle<()>>
where
    F: FnMut(&QueuedMove) + Send + 'static,
{
    std::thread::Builder::new()
        .name("betterdrive-moves".into())
        .spawn(move || loop {
            let mut item = {
                let mut st = moves.state.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    if st.closed {
                        return;
                    }
                    if let Some(next) = st.queue.pop_front() {
                        st.in_flight = Some(next.id.clone());
                        break next;
                    }
                    st = moves.wake.wait(st).unwrap_or_else(|p| p.into_inner());
                }
            };

            // Execute in-place with bounded retries on transient errors so causal
            // order for subsequent dependent moves in `queue` is strictly preserved.
            loop {
                let move_started = Instant::now();
                match source.move_item(&item.id, &item.parent_id, &item.name) {
                    Ok(()) => {
                        tracing::debug!(
                            target: "bd::cloudfiles",
                            id = %item.id,
                            parent_id = %item.parent_id,
                            attempts = item.attempts,
                            duration_ms = move_started.elapsed().as_millis() as u64,
                            "CloudFiles queued move succeeded"
                        );
                        on_success(&item);
                        break;
                    }
                    Err(err) => {
                        if err.passing && item.attempts < MAX_MOVE_RETRIES {
                            item.attempts += 1;
                            let mult = u32::from(item.attempts).min(5);
                            let wait = retry_base.saturating_mul(mult);
                            tracing::debug!(
                                target: "bd::cloudfiles",
                                id = %item.id,
                                attempt = item.attempts,
                                retry_ms = wait.as_millis() as u64,
                                err = %err.message,
                                "CloudFiles queued move retrying after transient error"
                            );
                            let deadline = Instant::now() + wait;
                            let mut st = moves.state.lock().unwrap_or_else(|p| p.into_inner());
                            while !st.closed {
                                let now = Instant::now();
                                if now >= deadline {
                                    break;
                                }
                                let (guard, _) = moves
                                    .wake
                                    .wait_timeout(st, deadline.saturating_duration_since(now))
                                    .unwrap_or_else(|p| p.into_inner());
                                st = guard;
                            }
                            if st.closed {
                                st.in_flight = None;
                                return;
                            }
                            continue;
                        }
                        tracing::warn!(
                            target: "bd::cloudfiles",
                            id = %item.id,
                            parent_id = %item.parent_id,
                            attempts = item.attempts,
                            passing = err.passing,
                            err = %err.message,
                            "CloudFiles queued move failed; marking mount stale"
                        );
                        stale.store(true, Ordering::SeqCst);
                        source.refused("move", &item.name, &err);
                        break;
                    }
                }
            }

            let mut st = moves.state.lock().unwrap_or_else(|p| p.into_inner());
            st.in_flight = None;
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entry, SourceError};
    use std::sync::atomic::AtomicUsize;

    struct MockMoveSource {
        log: Mutex<Vec<String>>,
        refused: Mutex<Vec<(String, String, String)>>,
        fail_id: Option<String>,
        transient_failures: AtomicUsize,
    }

    impl MockMoveSource {
        fn new() -> Self {
            Self {
                log: Mutex::new(Vec::new()),
                refused: Mutex::new(Vec::new()),
                fail_id: None,
                transient_failures: AtomicUsize::new(0),
            }
        }
    }

    impl Source for MockMoveSource {
        fn children(&self, _folder_id: &str) -> Result<Vec<Entry>, String> {
            Ok(Vec::new())
        }

        fn read(&self, _file_id: &str, _offset: u64, _len: u64) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }

        fn move_item(&self, id: &str, parent_id: &str, name: &str) -> Result<(), SourceError> {
            if self.transient_failures.load(Ordering::SeqCst) > 0 {
                self.transient_failures.fetch_sub(1, Ordering::SeqCst);
                return Err(SourceError::passing("temporary network outage"));
            }
            if self.fail_id.as_deref() == Some(id) {
                return Err(SourceError::refused("name conflict"));
            }
            self.log.lock().unwrap().push(format!("{id}->{parent_id}/{name}"));
            Ok(())
        }

        fn refused(&self, action: &str, what: &str, err: &SourceError) {
            self.refused
                .lock()
                .unwrap()
                .push((action.into(), what.into(), err.message.clone()));
        }
    }

    fn wait_empty(queue: &MoveQueue) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let st = queue.state.lock().unwrap();
            if st.queue.is_empty() && st.in_flight.is_none() {
                return;
            }
            drop(st);
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("MoveQueue did not drain in time");
    }

    #[test]
    fn move_queue_preserves_causal_order_and_marks_success() {
        let queue = Arc::new(MoveQueue::new());
        let source = Arc::new(MockMoveSource::new());
        let stale = Arc::new(AtomicBool::new(false));
        let succeeded = Arc::new(Mutex::new(Vec::new()));
        let succeeded_in = succeeded.clone();

        let worker = spawn_move_worker(
            queue.clone(),
            source.clone(),
            stale.clone(),
            Duration::from_millis(5),
            move |item| {
                succeeded_in.lock().unwrap().push(item.name.clone());
            },
        )
        .unwrap();

        queue.push(QueuedMove {
            id: "dir1".into(),
            parent_id: "root".into(),
            name: "RenamedDir".into(),
            path: PathBuf::from("/RenamedDir"),
            attempts: 0,
        });
        queue.push(QueuedMove {
            id: "file1".into(),
            parent_id: "dir1".into(),
            name: "a.txt".into(),
            path: PathBuf::from("/RenamedDir/a.txt"),
            attempts: 0,
        });
        queue.push(QueuedMove {
            id: "file1".into(),
            parent_id: "dir1".into(),
            name: "b.txt".into(),
            path: PathBuf::from("/RenamedDir/b.txt"),
            attempts: 0,
        });

        wait_empty(&queue);
        queue.close();
        worker.join().unwrap();

        assert!(!stale.load(Ordering::SeqCst));
        assert_eq!(
            *source.log.lock().unwrap(),
            vec!["dir1->root/RenamedDir", "file1->dir1/a.txt", "file1->dir1/b.txt"]
        );
        assert_eq!(*succeeded.lock().unwrap(), vec!["RenamedDir", "a.txt", "b.txt"]);
    }

    #[test]
    fn move_queue_retries_transient_errors_in_order_and_marks_stale_on_refusal() {
        let queue = Arc::new(MoveQueue::new());
        let mut src = MockMoveSource::new();
        src.fail_id = Some("bad".into());
        src.transient_failures.store(2, Ordering::SeqCst);
        let source = Arc::new(src);
        let stale = Arc::new(AtomicBool::new(false));

        let worker = spawn_move_worker(
            queue.clone(),
            source.clone(),
            stale.clone(),
            Duration::from_millis(5),
            |_| {},
        )
        .unwrap();

        queue.push(QueuedMove {
            id: "first".into(),
            parent_id: "root".into(),
            name: "first.txt".into(),
            path: PathBuf::from("/first.txt"),
            attempts: 0,
        });
        queue.push(QueuedMove {
            id: "bad".into(),
            parent_id: "root".into(),
            name: "bad.txt".into(),
            path: PathBuf::from("/bad.txt"),
            attempts: 0,
        });
        queue.push(QueuedMove {
            id: "after".into(),
            parent_id: "root".into(),
            name: "after.txt".into(),
            path: PathBuf::from("/after.txt"),
            attempts: 0,
        });

        wait_empty(&queue);
        queue.close();
        worker.join().unwrap();

        assert!(stale.load(Ordering::SeqCst));
        assert_eq!(
            *source.log.lock().unwrap(),
            vec!["first->root/first.txt", "after->root/after.txt"]
        );
        let refused = source.refused.lock().unwrap();
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0], ("move".into(), "bad.txt".into(), "name conflict".into()));
    }
}
