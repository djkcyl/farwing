//! Process-lifetime Windows power notification and transient operation epochs.
//! No account, configuration, or business resource is owned by the callback.
use anyhow::{Context, Result, ensure};
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use windows::Win32::{
    Foundation::HANDLE,
    System::Power::{DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification},
    UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub suspended: bool,
    pub epoch: u64,
}
static VALUE: AtomicU64 = AtomicU64::new(0);
static CHANGES: OnceLock<watch::Sender<State>> = OnceLock::new();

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
}

unsafe extern "system" fn notify(
    _: *const std::ffi::c_void,
    event: u32,
    _: *const std::ffi::c_void,
) -> u32 {
    match event {
        PBT_APMSUSPEND => transition(true),
        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => transition(false),
        _ => (),
    }
    0
}
struct Registration {
    _parameters: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
    _handle: usize,
}
// Registration and its immutable parameters live until process exit. The
// callback uses only the statics above and never dereferences Context.
unsafe impl Send for Registration {}
unsafe impl Sync for Registration {}

pub(crate) fn subscribe() -> Result<watch::Receiver<State>> {
    let changes = CHANGES.get_or_init(|| watch::channel(state()).0);
    static REGISTRATION: OnceLock<std::result::Result<Registration, String>> = OnceLock::new();
    let registered = REGISTRATION.get_or_init(|| {
        let parameters = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(notify),
            Context: std::ptr::null_mut(),
        });
        let mut handle = std::ptr::null_mut();
        let result = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                HANDLE(
                    (&*parameters as *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS)
                        .cast_mut()
                        .cast(),
                ),
                &mut handle,
            )
        };
        result.ok().map_err(|e| e.to_string())?;
        if handle.is_null() {
            return Err("电源通知句柄为空".into());
        }
        Ok(Registration {
            _parameters: parameters,
            _handle: handle as usize,
        })
    });
    if let Err(error) = registered {
        anyhow::bail!("无法接收系统休眠通知：{error}");
    }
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
        Ok(Self(crate::spawn_boxed(async move {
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
