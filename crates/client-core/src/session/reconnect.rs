//! Waits before the next attempt to reach the server, kept in one place so
//! the device centre can show when the next attempt is due and start it at
//! once ("立即重连").
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use farwing_net::signal::Retry;

struct Wait {
    id: u64,
    at: Instant,
    retry: Option<Retry>,
}

static WAITS: Mutex<Vec<Wait>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
static NOW: Notify = Notify::const_new();
/// The next attempt of the background service, in service mode.
static REMOTE: Mutex<Option<Instant>> = Mutex::new(None);

fn waits() -> std::sync::MutexGuard<'static, Vec<Wait>> {
    WAITS.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Pending(u64);
impl Drop for Pending {
    fn drop(&mut self) {
        waits().retain(|wait| wait.id != self.0);
    }
}

fn register(delay: Duration, retry: Option<Retry>) -> Pending {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    waits().push(Wait {
        id,
        at: Instant::now() + delay,
        retry,
    });
    Pending(id)
}

pub fn signal_wait(delay: Duration, retry: Retry) -> Pending {
    register(delay, Some(retry))
}

/// Wait `delay` before trying the server again, or less if [`now`] is called.
pub async fn wait(delay: Duration) {
    // Registered before it is polled, so a `now()` from here on is not missed.
    let woken = NOW.notified();
    let _pending = register(delay, None);
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = woken => {}
    }
}

/// When the earliest pending attempt is due; `None` while none is waiting.
pub fn next() -> Option<Instant> {
    let local = waits().iter().map(|wait| wait.at).min();
    let remote = *REMOTE.lock().unwrap_or_else(|e| e.into_inner());
    local.into_iter().chain(remote).min()
}

/// Start every waiting attempt now.
pub fn now() {
    for retry in waits().iter().filter_map(|wait| wait.retry.as_ref()) {
        retry.now();
    }
    NOW.notify_waiters();
}

/// The background service's next attempt, from its snapshot.
pub fn set_remote(at: Option<Instant>) {
    *REMOTE.lock().unwrap_or_else(|e| e.into_inner()) = at;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn now_ends_the_wait_and_clears_it() {
        let waiting = tokio::spawn(wait(Duration::from_secs(30)));
        while next().is_none() {
            tokio::task::yield_now().await;
        }
        now();
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("woken at once")
            .unwrap();
        assert!(next().is_none());
    }
}
