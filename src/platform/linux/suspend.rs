//! Process-lifetime system sleep notification and transient operation epochs,
//! the Linux side of `platform/windows/suspend.rs` with the same API.
//!
//! Windows registers a power callback; here systemd-logind's
//! `PrepareForSleep(bool)` signal (true before suspend or hibernate, false
//! after resume) drives the same suspended/epoch state. Nothing is inhibited:
//! logind does not wait for us, the epoch only lets connections, transfers and
//! input that span a sleep notice it and stop. Without a system bus or logind
//! (a container, a minimal session) there is no sleep to observe through it;
//! that is logged once and the state simply never changes, rather than
//! refusing every connection.
use anyhow::{Context, Result, ensure};
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub suspended: bool,
    pub epoch: u64,
}
static VALUE: AtomicU64 = AtomicU64::new(0);
static CHANGES: OnceLock<watch::Sender<State>> = OnceLock::new();
/// Called on the logind thread after each resume. Linux only: the GUI uses it
/// to drop a GPU device the NVIDIA driver leaves slow after a sleep.
static ON_RESUME: std::sync::Mutex<Vec<Box<dyn Fn() + Send>>> = std::sync::Mutex::new(Vec::new());

/// Run `callback` after every resume from now on, and start listening.
pub(crate) fn on_resume(callback: impl Fn() + Send + 'static) {
    ON_RESUME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Box::new(callback));
    let _ = subscribe();
}

pub(crate) fn state() -> State {
    let value = VALUE.load(Ordering::Acquire);
    State {
        suspended: value & 1 != 0,
        epoch: value >> 1,
    }
}
pub(crate) fn valid(epoch: u64) -> bool {
    let now = state();
    !now.suspended && now.epoch == epoch
}

fn transition(suspended: bool) {
    let mut old = VALUE.load(Ordering::Acquire);
    loop {
        if (old & 1 != 0) == suspended {
            return;
        }
        let next = if suspended {
            old.wrapping_add(2) | 1
        } else {
            old & !1
        };
        match VALUE.compare_exchange_weak(old, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(current) => old = current,
        }
    }
    tracing::info!(
        suspended,
        epoch = state().epoch,
        "system sleep state changed"
    );
    if let Some(changes) = CHANGES.get() {
        // Consumers compare epochs as well as the current state: a rapid
        // suspend/resume must not disappear through watch-channel coalescing.
        changes.send_if_modified(|published| {
            let now = state();
            if *published == now {
                return false;
            }
            *published = now;
            true
        });
    }
    if !suspended {
        for callback in ON_RESUME.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            callback();
        }
    }
}

/// Subscribe to logind on a thread of its own, once per process.
fn listen() -> Result<()> {
    let connection = zbus::blocking::Connection::system().context("无法连接系统 D-Bus")?;
    let manager = zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .context("无法访问 systemd-logind")?;
    let signals = manager
        .receive_signal("PrepareForSleep")
        .context("无法订阅 systemd-logind 的休眠信号")?;
    std::thread::Builder::new()
        .name("logind-sleep".into())
        .spawn(move || {
            // The proxy owns the match rule; keep it with the iterator.
            let _manager = manager;
            for message in signals {
                match message.body().deserialize::<bool>() {
                    Ok(start) => transition(start),
                    Err(error) => tracing::debug!(%error, "invalid PrepareForSleep signal"),
                }
            }
            tracing::warn!("systemd-logind sleep notifications ended");
        })
        .context("无法启动休眠通知线程")?;
    Ok(())
}

pub(crate) fn subscribe() -> Result<watch::Receiver<State>> {
    let changes = CHANGES.get_or_init(|| watch::channel(state()).0);
    static REGISTRATION: OnceLock<()> = OnceLock::new();
    REGISTRATION.get_or_init(|| {
        if let Err(error) = listen() {
            tracing::warn!(
                error = %format!("{error:#}"),
                "system sleep notifications unavailable; sessions are not bound to awake periods"
            );
        }
    });
    Ok(changes.subscribe())
}

pub(crate) struct Bound {
    epoch: u64,
    changes: watch::Receiver<State>,
}
impl Bound {
    pub fn new() -> Result<Self> {
        let changes = subscribe()?;
        let initial = state();
        ensure!(!initial.suspended, "系统正在休眠，暂不建立新会话");
        Ok(Self {
            epoch: initial.epoch,
            changes,
        })
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn valid(&self) -> bool {
        valid(self.epoch)
    }
    pub async fn interrupted(&mut self) {
        while self.valid() {
            if self.changes.changed().await.is_err() {
                break;
            }
        }
    }
}

/// Bound an asynchronous connection attempt to the same awake period.
pub(crate) struct Cancellation(tokio::task::JoinHandle<()>);
impl Cancellation {
    pub fn new(cancel: &CancellationToken) -> Result<Self> {
        let mut power = Bound::new().context("准备连接的系统状态")?;
        let cancel = cancel.clone();
        Ok(Self(tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = power.interrupted() => cancel.cancel(),
                _ = cancel.cancelled() => (),
            }
        })))
    }
}
impl Drop for Cancellation {
    fn drop(&mut self) {
        self.0.abort();
    }
}
