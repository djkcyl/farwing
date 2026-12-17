//! Host-side remote speaker mute and disconnect auto-lock controls (4.51 parity).
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const ACTION_MUTE_SYSTEM: i32 = 14;
const ACTION_MUTE_RESTORE: i32 = 16;
const ACTION_MUTE_PERMANENT: i32 = 17;
const ACTION_MUTE_TEMPORARY: i32 = 18;
const ACTION_SET_AUTO_LOCK: i32 = 19;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Persisted {
    keep_mute: bool,
    mute_permanent: bool,
    auto_lock: bool,
}

impl Persisted {
    fn portable_dir() -> Option<PathBuf> {
        crate::platform::paths::local_app_data()
    }

    fn base_dir() -> Option<PathBuf> {
        if crate::platform::host_service::resident::is_owner() {
            return crate::platform::host_service::vault::root().ok();
        }
        Self::portable_dir()
    }

    fn is_valid_scope(scope: &str) -> bool {
        scope.len() == 64 && scope.bytes().all(|b| b.is_ascii_hexdigit())
    }

    fn scoped_path_in(dir: &std::path::Path, scope: &str) -> Option<PathBuf> {
        if !Self::is_valid_scope(scope) {
            return None;
        }
        Some(dir.join(format!("host-system-controls-{scope}.json")))
    }

    fn scoped_path(scope: &str) -> Option<PathBuf> {
        let dir = Self::base_dir()?;
        Self::scoped_path_in(&dir, scope)
    }

    fn read_from(path: &std::path::Path) -> Option<Self> {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    }

    fn load(scope: &str) -> Self {
        Self::scoped_path(scope)
            .as_deref()
            .and_then(Self::read_from)
            .unwrap_or_default()
    }

    fn save_in(self, dir: &std::path::Path, scope: &str) {
        let Some(path) = Self::scoped_path_in(dir, scope) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(bytes) = serde_json::to_vec(&self) else {
            return;
        };
        let tmp = dir.join(format!(
            ".host-sysctrl-{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        if std::fs::write(&tmp, bytes).is_ok() {
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    fn save(self, scope: &str) {
        let Some(dir) = Self::base_dir() else {
            return;
        };
        self.save_in(&dir, scope);
    }
}

#[cfg(not(windows))]
pub(crate) fn transfer_preferences(_to_service: bool) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
pub(crate) fn transfer_preferences(to_service: bool) -> Result<()> {
    let Some(portable) = Persisted::portable_dir() else {
        return Ok(());
    };
    let service = crate::platform::windows::host_service::vault::root()?;
    let (from, to) = if to_service {
        (portable, service)
    } else {
        (service, portable)
    };
    if !from.exists() {
        return Ok(());
    }
    use crate::platform::windows::components::files::reject_reparse;
    reject_reparse(&from)?;
    for entry in std::fs::read_dir(&from)? {
        let entry = entry?;
        let name = entry.file_name();
        let text = name.to_string_lossy();
        let Some(rest) = text.strip_prefix("host-system-controls-") else {
            continue;
        };
        let Some(scope) = rest.strip_suffix(".json") else {
            continue;
        };
        if !Persisted::is_valid_scope(scope) {
            continue;
        }
        reject_reparse(&entry.path())?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(target) = Persisted::scoped_path_in(&to, scope) else {
            continue;
        };
        if to_service && target.exists() {
            continue;
        }
        if let Some(value) = Persisted::read_from(&entry.path()) {
            value.save_in(&to, scope);
        }
    }
    Ok(())
}

struct State {
    is_assistance: bool,
    scope: String,
    has_viewed: bool,
    session_started: Instant,
    persisted: Persisted,
    /// `Some(was_muted)` if this session modified the local endpoint mute state.
    saved_mute_state: Option<bool>,
    keep_mute: bool,
    mute_permanent: bool,
    auto_lock: bool,
    capture_quit_applied: bool,
    closed: bool,
}

enum Work {
    InitialMute,
    SetMute {
        mute: bool,
        done: tokio::sync::oneshot::Sender<()>,
    },
    Save(Persisted),
    Disconnect {
        restore_mute: Option<bool>,
        should_lock: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MetricSnapshot {
    pub keep_mute: bool,
    pub mute_permanent: bool,
    pub auto_lock: bool,
    pub private_screen_type: i32,
}

#[derive(Clone)]
pub(crate) struct SystemControls {
    state: Arc<Mutex<State>>,
    /// Single serialized COM/WASAPI + persistence worker eliminates all ordering races.
    worker: std::sync::mpsc::Sender<Work>,
}

impl SystemControls {
    pub(crate) fn new(is_assistance: bool, is_viewing: bool, scope: String) -> Self {
        let persisted = if is_assistance {
            Persisted::default()
        } else {
            Persisted::load(&scope)
        };
        let state = Arc::new(Mutex::new(State {
            is_assistance,
            scope,
            has_viewed: is_viewing,
            session_started: Instant::now(),
            persisted,
            saved_mute_state: None,
            keep_mute: persisted.keep_mute,
            mute_permanent: persisted.mute_permanent,
            auto_lock: persisted.auto_lock,
            capture_quit_applied: false,
            closed: false,
        }));
        let (worker, rx) = std::sync::mpsc::channel::<Work>();
        let worker_state = Arc::clone(&state);
        let _ = std::thread::Builder::new()
            .name("host-system-controls".into())
            .spawn(move || run_worker(worker_state, rx));
        let controls = Self { state, worker };
        if !is_assistance && is_viewing && persisted.keep_mute {
            let _ = controls.worker.send(Work::InitialMute);
        }
        controls
    }

    pub(crate) fn snapshot(&self) -> MetricSnapshot {
        let state = super::lock(&self.state);
        MetricSnapshot {
            keep_mute: state.keep_mute,
            mute_permanent: state.mute_permanent,
            auto_lock: state.auto_lock,
            private_screen_type: 1,
        }
    }

    /// Called when viewing starts or resumes after `QUIT_CAPTURE (21)` on a shared peer.
    pub(crate) fn on_capture_started(&self) {
        let should_mute = {
            let mut state = super::lock(&self.state);
            if state.closed {
                return;
            }
            state.has_viewed = true;
            state.capture_quit_applied = false;
            !state.is_assistance && state.persisted.keep_mute && state.saved_mute_state.is_none()
        };
        if should_mute {
            let _ = self.worker.send(Work::InitialMute);
        }
    }

    pub(crate) async fn handle_action(&self, action: i32, value: Option<u32>) -> bool {
        match action {
            ACTION_MUTE_SYSTEM | ACTION_MUTE_RESTORE => {
                let (done, rx) = tokio::sync::oneshot::channel();
                if self
                    .worker
                    .send(Work::SetMute {
                        mute: action == ACTION_MUTE_SYSTEM,
                        done,
                    })
                    .is_ok()
                {
                    let _ = rx.await;
                }
                true
            }
            ACTION_MUTE_PERMANENT => {
                let save = {
                    let mut state = super::lock(&self.state);
                    if state.is_assistance {
                        tracing::info!("ignoring permanent mute mutation in assistance session");
                        None
                    } else {
                        state.mute_permanent = true;
                        state.persisted.mute_permanent = true;
                        Some(state.persisted)
                    }
                };
                if let Some(persisted) = save {
                    let _ = self.worker.send(Work::Save(persisted));
                }
                true
            }
            ACTION_MUTE_TEMPORARY => {
                let save = {
                    let mut state = super::lock(&self.state);
                    if state.is_assistance {
                        None
                    } else {
                        state.mute_permanent = false;
                        state.persisted.mute_permanent = false;
                        Some(state.persisted)
                    }
                };
                if let Some(persisted) = save {
                    let _ = self.worker.send(Work::Save(persisted));
                }
                true
            }
            ACTION_SET_AUTO_LOCK => {
                let enabled = match value {
                    Some(2) => true,
                    Some(1) => false,
                    _ => return true,
                };
                let save = {
                    let mut state = super::lock(&self.state);
                    if state.is_assistance {
                        tracing::info!(
                            enabled,
                            "ignoring disconnect auto-lock mutation in assistance session"
                        );
                        None
                    } else {
                        state.auto_lock = enabled;
                        state.persisted.auto_lock = enabled;
                        Some(state.persisted)
                    }
                };
                if let Some(persisted) = save {
                    let _ = self.worker.send(Work::Save(persisted));
                    tracing::info!(enabled, "host disconnect auto-lock updated");
                }
                true
            }
            _ => false,
        }
    }

    /// Official 4.51 `VideoSession::quitCapture` (S14047D990): restores temporary
    /// host mute and triggers disconnect auto-lock when viewing ends on a shared peer.
    pub(crate) fn on_capture_quit(&self) {
        let (restore_mute, should_lock) = {
            let mut state = super::lock(&self.state);
            if state.closed || state.capture_quit_applied {
                return;
            }
            state.capture_quit_applied = true;
            let restore = if !state.mute_permanent {
                let prev = state.saved_mute_state.take();
                if let Some(prev_muted) = prev {
                    state.keep_mute = prev_muted;
                }
                prev
            } else {
                None
            };
            let lock = state.has_viewed
                && !state.is_assistance
                && state.auto_lock
                && state.session_started.elapsed() > Duration::from_secs(3);
            (restore, lock)
        };
        if restore_mute.is_some() || should_lock {
            let _ = self.worker.send(Work::Disconnect {
                restore_mute,
                should_lock,
            });
        }
    }

    pub(crate) fn on_session_closed(&self) {
        let (restore_mute, should_lock) = {
            let mut state = super::lock(&self.state);
            if state.closed {
                return;
            }
            state.closed = true;
            let restore = if !state.mute_permanent {
                let prev = state.saved_mute_state.take();
                if let Some(prev_muted) = prev {
                    state.keep_mute = prev_muted;
                }
                prev
            } else {
                None
            };
            let lock = state.has_viewed
                && !state.capture_quit_applied
                && !state.is_assistance
                && state.auto_lock
                && state.session_started.elapsed() > Duration::from_secs(3);
            (restore, lock)
        };
        if restore_mute.is_some() || should_lock {
            let _ = self.worker.send(Work::Disconnect {
                restore_mute,
                should_lock,
            });
        }
    }
}

fn run_worker(state: Arc<Mutex<State>>, rx: std::sync::mpsc::Receiver<Work>) {
    while let Ok(work) = rx.recv() {
        match work {
            Work::InitialMute => {
                let needed = {
                    let guard = super::lock(&state);
                    !guard.closed
                        && !guard.capture_quit_applied
                        && guard.persisted.keep_mute
                        && guard.saved_mute_state.is_none()
                };
                if !needed {
                    continue;
                }
                match set_default_endpoint_mute(true) {
                    Ok(previous) => {
                        let mut guard = super::lock(&state);
                        if guard.closed || guard.capture_quit_applied || !guard.persisted.keep_mute
                        {
                            let restore = !guard.mute_permanent;
                            drop(guard);
                            if restore {
                                let _ = set_default_endpoint_mute(previous);
                            }
                            continue;
                        }
                        // Always record the pre-session mute state so a later switch from
                        // permanent to temporary mute can still restore it on disconnect.
                        guard.saved_mute_state.get_or_insert(previous);
                        guard.keep_mute = true;
                    }
                    Err(error) => {
                        tracing::debug!(%error, "initial host speaker mute unavailable");
                    }
                }
            }
            Work::SetMute { mute, done } => {
                if mute {
                    match set_default_endpoint_mute(true) {
                        Ok(previous) => {
                            let persisted = {
                                let mut guard = super::lock(&state);
                                if guard.closed || guard.capture_quit_applied {
                                    let restore = !guard.mute_permanent;
                                    drop(guard);
                                    if restore {
                                        let _ = set_default_endpoint_mute(previous);
                                    }
                                    let _ = done.send(());
                                    continue;
                                }
                                guard.saved_mute_state.get_or_insert(previous);
                                guard.keep_mute = true;
                                if guard.is_assistance {
                                    None
                                } else {
                                    guard.persisted.keep_mute = true;
                                    Some((guard.persisted, guard.scope.clone()))
                                }
                            };
                            if let Some((persisted, scope)) = persisted {
                                persisted.save(&scope);
                            }
                            tracing::info!("host speaker muted by remote controller");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "host speaker mute failed");
                        }
                    }
                } else {
                    super::lock(&state).saved_mute_state = None;
                    match set_default_endpoint_mute(false) {
                        Ok(_) => {
                            let persisted = {
                                let mut guard = super::lock(&state);
                                guard.keep_mute = false;
                                if guard.is_assistance {
                                    None
                                } else {
                                    guard.persisted.keep_mute = false;
                                    Some((guard.persisted, guard.scope.clone()))
                                }
                            };
                            if let Some((persisted, scope)) = persisted {
                                persisted.save(&scope);
                            }
                            tracing::info!("host speaker unmuted by remote controller");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "host speaker unmute failed");
                        }
                    }
                }
                let _ = done.send(());
            }
            Work::Save(persisted) => {
                let scope = super::lock(&state).scope.clone();
                persisted.save(&scope);
            }
            Work::Disconnect {
                restore_mute,
                should_lock,
            } => apply_disconnect_controls(restore_mute, should_lock),
        }
    }
}

fn apply_disconnect_controls(restore_mute: Option<bool>, should_lock: bool) {
    if let Some(previous_muted) = restore_mute {
        if let Err(error) = set_default_endpoint_mute(previous_muted) {
            tracing::warn!(%error, "host speaker mute restore on disconnect failed");
        } else {
            tracing::info!(
                previous_muted,
                "host speaker mute restored on session disconnect"
            );
        }
    }
    if should_lock {
        #[cfg(windows)]
        {
            if crate::platform::windows::host_service::process::session(std::process::id()).ok()
                == Some(0)
            {
                tracing::warn!("skipping LockWorkStation in Session 0 (no interactive desktop)");
                return;
            }
            tracing::info!("host locking workstation after remote session disconnect");
            if let Err(error) = unsafe { windows::Win32::System::Shutdown::LockWorkStation() } {
                tracing::warn!(%error, "LockWorkStation on disconnect failed");
            }
        }
        #[cfg(not(windows))]
        {
            tracing::info!("host locking session after remote session disconnect");
            crate::platform::privacy_screen::lock_workstation();
        }
    }
}

/// Sets the default render audio endpoint's mute state and returns its previous mute state.
#[cfg(not(windows))]
fn set_default_endpoint_mute(mute: bool) -> Result<bool> {
    use anyhow::{Context, bail};
    use std::process::Command;

    if let Ok(out) = Command::new("pactl")
        .args(["get-sink-mute", "@DEFAULT_SINK@"])
        .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let previous = text.to_ascii_lowercase().contains("yes");
        let status = Command::new("pactl")
            .args([
                "set-sink-mute",
                "@DEFAULT_SINK@",
                if mute { "1" } else { "0" },
            ])
            .status()
            .context("执行 pactl 设置静音失败")?;
        if !status.success() {
            bail!("pactl 设置默认输出静音失败（退出码 {:?}）", status.code());
        }
        return Ok(previous);
    }

    if let Ok(out) = Command::new("wpctl")
        .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let previous = text.contains("[MUTED]");
        let status = Command::new("wpctl")
            .args([
                "set-mute",
                "@DEFAULT_AUDIO_SINK@",
                if mute { "1" } else { "0" },
            ])
            .status()
            .context("执行 wpctl 设置静音失败")?;
        if !status.success() {
            bail!("wpctl 设置默认输出静音失败（退出码 {:?}）", status.code());
        }
        return Ok(previous);
    }

    bail!("未找到可用的音频静音控制命令（pactl / wpctl）")
}

/// Sets the default render audio endpoint's mute state and returns its previous mute state.
#[cfg(windows)]
fn set_default_endpoint_mute(mute: bool) -> Result<bool> {
    use windows::Win32::{
        Media::Audio::{
            Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole,
            eRender,
        },
        System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
        },
    };
    let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let result = (|| -> Result<bool> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?;
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }?;
        let volume: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }?;
        let previous = unsafe { volume.GetMute() }?.as_bool();
        unsafe { volume.SetMute(mute, std::ptr::null()) }?;
        Ok(previous)
    })();
    if com_initialized {
        unsafe { CoUninitialize() };
    }
    result
}
