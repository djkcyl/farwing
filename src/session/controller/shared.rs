//! One network owner per device; viewing and TCP mapping hold separate leases.
use super::*;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, Weak};
use tokio::sync::watch;

#[derive(Clone)]
struct End {
    message: String,
    signal: Option<SignalFailure>,
}

struct LeaseState {
    leases: usize,
    closing: bool,
    pool_key: Option<String>,
    assist_pool_key: Option<String>,
}

pub(super) struct Session {
    account: String,
    pub peer: Arc<NativePeer>,
    forwarder: Mutex<Option<RtpForwarder>>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    ended: watch::Receiver<Option<Option<End>>>,
    viewing: AtomicBool,
    lease_state: Mutex<LeaseState>,
    owner: Mutex<Option<CancellationToken>>,
    power_epoch: u64,
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn pool() -> &'static Mutex<HashMap<String, Weak<Session>>> {
    static POOL: OnceLock<Mutex<HashMap<String, Weak<Session>>>> = OnceLock::new();
    POOL.get_or_init(Mutex::default)
}
/// Separate shared-session pool for active MCP remote-assistance sessions so
/// the Control Center GUI viewer can attach for live supervision without
/// re-authorizing or colliding with ordinary account-owned device leases.
pub(super) struct AssistSharedEntry {
    pub session: Weak<Session>,
    pub alias: String,
    pub platform: i32,
    pub version: String,
}
fn assist_pool() -> &'static Mutex<HashMap<String, AssistSharedEntry>> {
    static POOL: OnceLock<Mutex<HashMap<String, AssistSharedEntry>>> = OnceLock::new();
    POOL.get_or_init(Mutex::default)
}
pub(super) fn key(controller: &str, target: &str) -> String {
    format!("{controller}:{target}")
}
pub(super) fn register_assist(
    key: String,
    session: &Arc<Session>,
    owner: CancellationToken,
    alias: String,
    platform: i32,
    version: String,
) {
    *lock(&session.owner) = Some(owner);
    let mut pool = lock(assist_pool());
    lock(&session.lease_state).assist_pool_key = Some(key.clone());
    pool.retain(|_, e| e.session.strong_count() > 0);
    pool.insert(
        key,
        AssistSharedEntry {
            session: Arc::downgrade(session),
            alias,
            platform,
            version,
        },
    );
}
pub(super) fn get_assist(key: &str) -> Option<(Arc<Session>, String, i32, String)> {
    let mut pool = lock(assist_pool());
    pool.retain(|_, e| e.session.strong_count() > 0);
    let entry = pool.get(key)?;
    let session = entry.session.upgrade().filter(|s| {
        s.ended.borrow().is_none()
            && !lock(&s.lease_state).closing
            && crate::platform::suspend::valid(s.power_epoch)
            && lock(&s.owner)
                .as_ref()
                .is_none_or(|owner| !owner.is_cancelled())
    })?;
    Some((
        session,
        entry.alias.clone(),
        entry.platform,
        entry.version.clone(),
    ))
}
pub(super) fn get(key: &str) -> Option<Arc<Session>> {
    let mut pool = lock(pool());
    pool.retain(|_, s| s.strong_count() > 0);
    pool.get(key).and_then(Weak::upgrade).filter(|s| {
        s.ended.borrow().is_none()
            && !lock(&s.lease_state).closing
            && crate::platform::suspend::valid(s.power_epoch)
            && lock(&s.owner)
                .as_ref()
                .is_none_or(|owner| !owner.is_cancelled())
    })
}
pub(super) fn register(key: String, session: &Arc<Session>, owner: CancellationToken) {
    *lock(&session.owner) = Some(owner);
    let mut pool = lock(pool());
    lock(&session.lease_state).pool_key = Some(key.clone());
    pool.insert(key, Arc::downgrade(session));
}
pub(super) fn connection_gate(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut gates = lock(GATES.get_or_init(Mutex::default));
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(key).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    gates.insert(key.into(), Arc::downgrade(&gate));
    gate
}
pub(super) struct ConnectionGuard {
    _mutex: tokio::sync::OwnedMutexGuard<()>,
    _power: crate::platform::suspend::Cancellation,
}
pub(super) async fn acquire_connection(
    key: &str,
    cancel: &CancellationToken,
) -> Result<ConnectionGuard> {
    let power = crate::platform::suspend::Cancellation::new(cancel)?;
    let mutex = cancellable(cancel, async {
        Ok(connection_gate(key).lock_owned().await)
    })
    .await?;
    Ok(ConnectionGuard {
        _mutex: mutex,
        _power: power,
    })
}
fn jobs() -> &'static Mutex<Vec<(Weak<Session>, CancellationToken)>> {
    static JOBS: OnceLock<Mutex<Vec<(Weak<Session>, CancellationToken)>>> = OnceLock::new();
    JOBS.get_or_init(Mutex::default)
}
pub(super) async fn shutdown_all() {
    let jobs = std::mem::take(&mut *lock(jobs()));
    for (session, _) in &jobs {
        if let Some(session) = session.upgrade() {
            session.request_close();
        }
    }
    for (_, done) in jobs {
        done.cancelled().await;
    }
}
impl Session {
    pub(super) fn activity(&self) -> super::LocalConnectionActivity {
        super::LocalConnectionActivity {
            viewing: self.viewing.load(Ordering::Acquire),
            controlling: self.peer.stream_control_handle().mouse().mode()
                != crate::features::remote_input::MouseMode::View,
        }
    }
    pub fn new(
        account: String,
        peer: Arc<NativePeer>,
        forwarder: RtpForwarder,
        shutdown: oneshot::Sender<()>,
        task: tokio::task::JoinHandle<Result<()>>,
        power_epoch: u64,
    ) -> Arc<Self> {
        let (tx, ended) = watch::channel(None);
        let done = CancellationToken::new();
        let finish = done.clone();
        crate::spawn_boxed(async move {
            let _finish = finish.drop_guard();
            let result = flatten_signal_task(task.await);
            tx.send_replace(Some(result.err().map(|e| End {
                signal: e.downcast_ref::<SignalFailure>().cloned(),
                message: format!("{e:#}"),
            })));
        });
        let session = Arc::new(Self {
            account,
            peer,
            forwarder: Mutex::new(Some(forwarder)),
            shutdown: Mutex::new(Some(shutdown)),
            ended,
            viewing: AtomicBool::new(false),
            lease_state: Mutex::new(LeaseState {
                leases: 0,
                closing: false,
                pool_key: None,
                assist_pool_key: None,
            }),
            owner: Mutex::new(None),
            power_epoch,
        });
        {
            let mut jobs = lock(jobs());
            jobs.retain(|(_, done)| !done.is_cancelled());
            jobs.push((Arc::downgrade(&session), done));
        }
        session
    }
    pub fn lease(self: &Arc<Self>, viewing: bool) -> Result<ForwarderLease> {
        anyhow::ensure!(
            crate::platform::suspend::valid(self.power_epoch),
            "系统休眠使原连接失效，请重新连接"
        );
        let mut state = lock(&self.lease_state);
        anyhow::ensure!(!state.closing, "设备连接正在关闭，请重新连接");
        let forwarder = if viewing {
            anyhow::ensure!(
                self.viewing
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok(),
                "该设备的观看窗口已打开"
            );
            lock(&self.forwarder).take()
        } else {
            None
        };
        state.leases += 1;
        drop(state);
        Ok(ForwarderLease {
            session: Arc::clone(self),
            forwarder,
            viewing,
            released: false,
        })
    }
    pub async fn ended(&self) -> Result<()> {
        self.end_waiter().await
    }
    pub fn end_waiter(
        &self,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static + use<> {
        let mut rx = self.ended.clone();
        async move {
            loop {
                if let Some(end) = rx.borrow_and_update().clone() {
                    return match end {
                        None => Ok(()),
                        Some(e) => Err(e
                            .signal
                            .map(anyhow::Error::new)
                            .unwrap_or_else(|| anyhow!(e.message))),
                    };
                }
                if rx.changed().await.is_err() {
                    bail!("设备连接已结束");
                }
            }
        }
    }
    pub fn request_close(&self) {
        if let Some(tx) = lock(&self.shutdown).take() {
            let _ = tx.send(());
        }
    }
}

pub(super) fn viewing_count(account: &str) -> usize {
    lock(jobs())
        .iter()
        .filter_map(|(s, _)| s.upgrade())
        .filter(|s| {
            s.account == account && s.viewing.load(Ordering::Acquire) && s.ended.borrow().is_none()
        })
        .count()
}
impl Drop for Session {
    fn drop(&mut self) {
        self.request_close();
    }
}
pub(super) struct ForwarderLease {
    pub session: Arc<Session>,
    forwarder: Option<RtpForwarder>,
    pub viewing: bool,
    released: bool,
}
impl ForwarderLease {
    /// Atomically releases this lease ONLY if it is the sole remaining lease on
    /// the session, initiating teardown and removing the entry from the pool.
    /// Returns false without releasing `viewing` or decrementing `leases` when
    /// another business lease is still active (allowing the caller to send
    /// `quit_capture().await` before giving up the viewing slot).
    pub fn release_if_last(&mut self) -> bool {
        if self.released {
            return false;
        }
        let mut pool = lock(pool());
        let mut state = lock(&self.session.lease_state);
        if state.leases > 1 {
            return false;
        }
        self.released = true;
        state.leases = state.leases.saturating_sub(1);
        state.closing = true;
        if let Some(key) = state.pool_key.take() {
            if pool
                .get(&key)
                .is_some_and(|weak| Weak::ptr_eq(weak, &Arc::downgrade(&self.session)))
            {
                pool.remove(&key);
            }
        }
        let assist_key = state.assist_pool_key.take();
        drop(state);
        drop(pool);
        if let Some(key) = assist_key {
            let mut apool = lock(assist_pool());
            if apool
                .get(&key)
                .is_some_and(|entry| Weak::ptr_eq(&entry.session, &Arc::downgrade(&self.session)))
            {
                apool.remove(&key);
            }
        }
        if self.viewing {
            *lock(&self.session.forwarder) = self.forwarder.take();
            self.session.viewing.store(false, Ordering::Release);
        }
        self.session.request_close();
        true
    }
    /// Atomically releases this lease and, if it was the last lease, marks the
    /// session closing, removes it from the shared pool, and triggers teardown.
    /// Returns true iff this call initiated teardown and should await `ended()`.
    pub fn release(&mut self) -> bool {
        if self.released {
            return false;
        }
        self.released = true;
        if self.viewing {
            *lock(&self.session.forwarder) = self.forwarder.take();
            self.session.viewing.store(false, Ordering::Release);
        }
        let mut pool = lock(pool());
        let mut state = lock(&self.session.lease_state);
        state.leases = state.leases.saturating_sub(1);
        if state.leases > 0 {
            return false;
        }
        state.closing = true;
        if let Some(key) = state.pool_key.take() {
            if pool
                .get(&key)
                .is_some_and(|weak| Weak::ptr_eq(weak, &Arc::downgrade(&self.session)))
            {
                pool.remove(&key);
            }
        }
        let assist_key = state.assist_pool_key.take();
        drop(state);
        drop(pool);
        if let Some(key) = assist_key {
            let mut apool = lock(assist_pool());
            if apool
                .get(&key)
                .is_some_and(|entry| Weak::ptr_eq(&entry.session, &Arc::downgrade(&self.session)))
            {
                apool.remove(&key);
            }
        }
        self.session.request_close();
        true
    }
    /// Forcefully terminates the underlying shared session regardless of any
    /// remaining viewer or auxiliary leases, removing it from both shared pools.
    pub fn force_close(&mut self) -> bool {
        if !self.released {
            self.released = true;
            if self.viewing {
                *lock(&self.session.forwarder) = self.forwarder.take();
                self.session.viewing.store(false, Ordering::Release);
            }
        }
        let mut pool = lock(pool());
        let mut state = lock(&self.session.lease_state);
        state.leases = state.leases.saturating_sub(1);
        state.closing = true;
        if let Some(key) = state.pool_key.take() {
            if pool
                .get(&key)
                .is_some_and(|weak| Weak::ptr_eq(weak, &Arc::downgrade(&self.session)))
            {
                pool.remove(&key);
            }
        }
        let assist_key = state.assist_pool_key.take();
        drop(state);
        drop(pool);
        if let Some(key) = assist_key {
            let mut apool = lock(assist_pool());
            if apool
                .get(&key)
                .is_some_and(|entry| Weak::ptr_eq(&entry.session, &Arc::downgrade(&self.session)))
            {
                apool.remove(&key);
            }
        }
        self.session.request_close();
        true
    }
}
impl std::ops::Deref for ForwarderLease {
    type Target = RtpForwarder;
    fn deref(&self) -> &Self::Target {
        self.forwarder
            .as_ref()
            .expect("viewing lease owns media receiver")
    }
}
impl std::ops::DerefMut for ForwarderLease {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.forwarder
            .as_mut()
            .expect("viewing lease owns media receiver")
    }
}
impl Drop for ForwarderLease {
    fn drop(&mut self) {
        if !self.released {
            if self.viewing {
                *lock(&self.session.forwarder) = self.forwarder.take();
                self.session.viewing.store(false, Ordering::Release);
            }
            let mut state = lock(&self.session.lease_state);
            state.leases = state.leases.saturating_sub(1);
        }
    }
}
