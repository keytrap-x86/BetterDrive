//! Transfer rate limits chosen by the person, shared by every transfer of
//! the process. Zero means no limit.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

static DOWNLOAD: AtomicU64 = AtomicU64::new(0);
static UPLOAD: AtomicU64 = AtomicU64::new(0);
/// When the next piece may start, per direction.
static NEXT: [Mutex<Option<Instant>>; 2] = [Mutex::new(None), Mutex::new(None)];
/// Wakes in-flight `pace()` sleeps immediately whenever limits change.
static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Download = 0,
    Upload = 1,
}

/// Sets both limits, in bytes per second (0: unlimited).
pub fn set(download: u64, upload: u64) {
    DOWNLOAD.store(download, Ordering::Relaxed);
    UPLOAD.store(upload, Ordering::Relaxed);
    // Drop stale reservations made under a lower previous limit so raising or
    // removing the cap takes effect immediately.
    for slot in &NEXT {
        if let Ok(mut guard) = slot.lock() {
            *guard = None;
        }
    }
    WAKE.notify_waiters();
}

/// The limits in force: (download, upload), in bytes per second.
pub fn get() -> (u64, u64) {
    (DOWNLOAD.load(Ordering::Relaxed), UPLOAD.load(Ordering::Relaxed))
}

/// How long a transfer of `bytes` must wait so that all transfers together
/// stay under the limit. Reserves the time slot it returns.
fn reserve(direction: Direction, bytes: u64, now: Instant) -> Duration {
    let rate = match direction {
        Direction::Download => DOWNLOAD.load(Ordering::Relaxed),
        Direction::Upload => UPLOAD.load(Ordering::Relaxed),
    };
    if rate == 0 || bytes == 0 {
        return Duration::ZERO;
    }
    let secs = (bytes as f64 / rate as f64).min(3600.0);
    let cost = Duration::from_secs_f64(secs);
    let Ok(mut next) = NEXT[direction as usize].lock() else {
        return Duration::ZERO;
    };
    let start = next.map_or(now, |at| at.max(now));
    let Some(end) = start.checked_add(cost) else {
        return Duration::ZERO;
    };
    *next = Some(end);
    end.saturating_duration_since(now)
}

/// Waits as long as the limit asks for a piece of `bytes`.
/// Wakes immediately if [`set`] changes or lifts the limit while sleeping.
pub async fn pace(direction: Direction, bytes: u64) {
    loop {
        let notified = WAKE.notified();
        let wait = reserve(direction, bytes, Instant::now());
        if wait.is_zero() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => return,
            _ = notified => {
                // Limit changed while sleeping: re-evaluate immediately against the new limit.
                continue;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_queue_behind_each_other_under_a_limit() {
        // Upload only: other tests of this process may download.
        let now = Instant::now();
        assert_eq!(reserve(Direction::Upload, 1000, now), Duration::ZERO);
        UPLOAD.store(1000, Ordering::Relaxed);
        assert_eq!(reserve(Direction::Upload, 500, now), Duration::from_millis(500));
        assert_eq!(reserve(Direction::Upload, 1000, now), Duration::from_millis(1500));
        // Time that passed is not owed.
        let later = now + Duration::from_secs(10);
        assert_eq!(reserve(Direction::Upload, 1000, later), Duration::from_secs(1));
        UPLOAD.store(0, Ordering::Relaxed);
        *NEXT[Direction::Upload as usize].lock().unwrap() = None;
    }
}
