//! File payload budgets, separate from transport backpressure and media bitrate.
//! Official rates are bit/s; bucket capacity is 250 ms, initially empty.
use crate::protocol::entitlements::Snapshot;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(crate) type Rate = Option<f64>; // None = unlimited; Some(0) waits for a policy change.
fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}
pub(crate) fn rate(snapshot: Option<&Snapshot>, feature: &str) -> Rate {
    // C1416DCAA0: only an active server period with a real constraint can
    // limit files. Built-in fallback and paid grant_type=1 are unrestricted.
    let snapshot = snapshot?;
    if snapshot.server_time() == 0 {
        return None;
    }
    let period = snapshot.current(feature)?;
    if period.grant_type == 1 {
        return None;
    }
    // Null/missing/invalid constraints are the official unlimited fallback.
    period
        .limit
        .get("max_total_speed")?
        .as_i64()
        .filter(|bits| *bits >= 0)
        .map(|bits| bits as f64 * 0.125)
}

struct Bucket {
    rate: Rate,
    available: f64,
    at: Instant,
}
impl Bucket {
    fn capacity(rate: f64) -> f64 {
        if rate > 0.0 {
            (rate * 0.25).max(1.0)
        } else {
            0.0
        }
    }
    fn take(&mut self, rate: Rate, maximum: usize, now: Instant) -> usize {
        if let Some(old) = self.rate {
            self.available = (self.available
                + now.saturating_duration_since(self.at).as_secs_f64() * old)
                .min(Self::capacity(old));
        }
        self.at = now;
        if rate != self.rate {
            self.available = match (self.rate, rate) {
                (Some(_), Some(next)) => self.available.min(Self::capacity(next)),
                _ => 0.0,
            };
            self.rate = rate;
        }
        if rate.is_none() {
            return maximum;
        }
        let count = maximum.min(self.available.floor().max(0.0) as usize);
        self.available -= count as f64;
        count
    }
}

pub(crate) struct Limiter {
    source: Arc<dyn Fn() -> Rate + Send + Sync>,
    bucket: Mutex<Bucket>,
    changed: tokio::sync::Notify,
    blocking_changed: Condvar,
}
impl Limiter {
    pub fn new(source: impl Fn() -> Rate + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            source: Arc::new(source),
            bucket: Mutex::new(Bucket {
                rate: None,
                available: 0.0,
                at: Instant::now(),
            }),
            changed: tokio::sync::Notify::new(),
            blocking_changed: Condvar::new(),
        })
    }
    pub fn wake(&self) {
        let rate = (self.source)();
        lock(&self.bucket).take(rate, 0, Instant::now());
        self.changed.notify_waiters();
        self.blocking_changed.notify_all();
    }
    pub async fn acquire(
        &self,
        mut bytes: usize,
        permitted: impl Fn() -> bool,
    ) -> anyhow::Result<()> {
        while bytes != 0 {
            anyhow::ensure!(permitted(), "文件限速等待已取消");
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            bytes -= lock(&self.bucket).take((self.source)(), bytes, Instant::now());
            if bytes != 0 {
                tokio::select! { _=changed=>{}, _=tokio::time::sleep(Duration::from_millis(10))=>{} }
            }
        }
        anyhow::ensure!(permitted(), "文件传输许可已撤销");
        Ok(())
    }
    /// OLE reads may be shorter than requested. Metadata/size requests do not call this.
    pub fn read_size(&self, maximum: usize, permitted: impl Fn() -> bool) -> anyhow::Result<usize> {
        if maximum == 0 {
            return Ok(0);
        }
        loop {
            anyhow::ensure!(permitted(), "剪贴板文件读取已取消");
            let rate = (self.source)();
            let mut bucket = lock(&self.bucket);
            let count = bucket.take(rate, maximum, Instant::now());
            if count > 0 {
                return Ok(count);
            }
            drop(
                self.blocking_changed
                    .wait_timeout(bucket, Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
    }
}

enum Source {
    Peer(Option<Snapshot>),
    Account(tokio::sync::watch::Receiver<Option<Arc<crate::account::api::Entitlements>>>),
}
struct Policy {
    source: Source,
    host: bool,
}
impl Policy {
    fn rate(&self, feature: &str) -> Rate {
        if self.host {
            return None;
        }
        match &self.source {
            Source::Peer(snapshot) => rate(snapshot.as_ref(), feature),
            Source::Account(updates) => {
                let table = updates.borrow();
                rate(
                    table
                        .as_ref()
                        .filter(|t| t.enforced() && t.refresh_after() > Duration::from_secs(5))
                        .map(|t| &t.snapshot),
                    feature,
                )
            }
        }
    }
}
#[derive(Clone)]
pub(crate) struct Rates {
    policy: Arc<Mutex<Policy>>,
    pub file: Arc<Limiter>,
    pub clipboard: Arc<Limiter>,
}
impl Default for Rates {
    fn default() -> Self {
        let policy = Arc::new(Mutex::new(Policy {
            source: Source::Peer(None),
            host: false,
        }));
        let file = policy.clone();
        let clipboard = policy.clone();
        Self {
            policy,
            file: Limiter::new(move || lock(&file).rate("file_transport")),
            clipboard: Limiter::new(move || lock(&clipboard).rate("clipboard_file_transport")),
        }
    }
}
impl Rates {
    pub fn peer_state(
        &self,
        state: webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState,
    ) {
        use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState::{
            Closed, Failed,
        };
        // Recovering the same pair need not emit a pair-change event. QoS type
        // belongs to that pair, not to a transient connectivity indication.
        if matches!(state, Failed | Closed) {
            self.host(false);
        }
    }
    pub fn selected_pair(
        &self,
        pair: &webrtc::ice_transport::ice_candidate_pair::RTCIceCandidatePair,
    ) {
        use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType::{Host, Relay};
        // SDK B6BD60: either relay wins; otherwise QoS uses remote_type.
        // This is intentionally independent of the UI's LAN/IP classification.
        self.host(pair.local.typ != Relay && pair.remote.typ == Host);
    }
    pub fn account(
        &self,
        updates: tokio::sync::watch::Receiver<Option<Arc<crate::account::api::Entitlements>>>,
    ) {
        lock(&self.policy).source = Source::Account(updates);
        self.wake();
    }
    pub fn snapshot(&self, snapshot: Option<Snapshot>) {
        lock(&self.policy).source = Source::Peer(snapshot);
        self.wake();
    }
    pub fn host(&self, host: bool) {
        lock(&self.policy).host = host;
        self.wake();
    }
    pub fn clipboard_rate(&self) -> Rate {
        lock(&self.policy).rate("clipboard_file_transport")
    }
    pub fn file_rate(&self) -> Rate {
        lock(&self.policy).rate("file_transport")
    }
    pub fn wake(&self) {
        self.file.wake();
        self.clipboard.wake();
    }
}
