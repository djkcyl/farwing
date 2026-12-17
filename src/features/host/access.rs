//! Device access policy, account lifetime and individual connection leases.
use super::{capture, lock, settings};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Status {
    #[serde(default)]
    pub connection: Option<ConnectionInfo>,
    pub ended_connection: Option<EndedConnection>,
    #[serde(default)]
    pub power_message: Option<String>,
    #[serde(default)]
    pub wol: super::wol::Status,
    #[serde(default)]
    pub wol_setup: super::wol::setup::Status,
    pub ready: bool,
    pub connected: bool,
    pub session_active: bool,
    pub assistance: bool,
    pub message: String,
    pub error: Option<String>,
    pub settings_error: Option<String>,
    pub input_backend: Option<String>,
    pub input_error: Option<String>,
    #[serde(default)]
    pub clipboard: super::clipboard::Status,
    #[serde(default)]
    pub files: super::files::Status,
    #[serde(default)]
    pub file_transfers: Vec<crate::features::file_transfer::host::notices::Notice>,
    #[serde(default)]
    pub ports: crate::features::port_mapping::host::Status,
    #[serde(default)]
    pub audio: super::audio::Status,
    #[serde(default)]
    pub microphone: super::microphone::Status,
    /// Active host privacy screen mode: 1=off, 2=normal overlay, 3=enhanced virtual-only.
    #[serde(default = "default_privacy_mode")]
    pub privacy_mode: i32,
    #[serde(default)]
    pub direct_display: DirectDisplayStatus,
    pub saving: bool,
    pub encoder: Option<(i32, (u32, u32))>,
    pub capture: Option<String>,
    pub screen: Option<capture::Screen>,
    pub video: Option<ActiveEncoding>,
    pub streams: std::collections::BTreeMap<usize, StreamStatus>,
}

fn default_privacy_mode() -> i32 {
    1
}

#[derive(Clone, Default, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct DirectDisplayStatus {
    /// 0 = inactive / CCD fallback, 1 = Tier 1 Specialization, 2 = Tier 2 EDID Override.
    pub tier: u8,
    pub target_count: u32,
    pub note: Option<String>,
}

impl Status {
    pub(crate) fn disconnect_target(&self) -> Option<&str> {
        self.connection
            .as_ref()
            .filter(|c| self.session_active && !c.observation_lost && !c.session_id.is_empty())
            .map(|c| c.session_id.as_str())
    }
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ConnectionInfo {
    #[serde(default)]
    pub session_id: String,
    pub device_id: String,
    pub client_id: String,
    pub elapsed_seconds: Option<u64>,
    pub observation_lost: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct EndedConnection {
    pub id: String,
    pub connection: ConnectionInfo,
    pub assistance: bool,
    pub ended_at: i64,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct StreamStatus {
    pub encoder: Option<(i32, (u32, u32))>,
    pub capture: Option<String>,
    pub screen: Option<capture::Screen>,
    pub video: Option<ActiveEncoding>,
}

fn update_media_summary(status: &mut Status) {
    let current = status
        .streams
        .values()
        .find(|s| s.video.is_some())
        .or_else(|| status.streams.values().next());
    status.encoder = current.and_then(|s| s.encoder);
    status.capture = current.and_then(|s| s.capture.clone());
    status.screen = current.and_then(|s| s.screen.clone());
    status.video = current.and_then(|s| s.video);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ActiveEncoding {
    #[serde(default)]
    pub preferred_gpu: Option<crate::media::selection::GpuId>,
    #[serde(default)]
    pub preferred_codec: Option<i32>,
    #[serde(default)]
    pub selection: crate::media::selection::SelectionReason,
    pub backend: super::format::Backend,
    pub adapter: u64,
    pub format: super::format::Format,
    pub size: (u32, u32),
    pub fps: u32,
    pub target_bps: u32,
}

#[derive(Clone)]
pub(crate) struct AccessRequest {
    generation: u64,
}

pub(crate) enum RemoteAction {
    Retry,
    Disconnect(String),
}
struct Ownership {
    permission: u64,
    settings_revision: u64,
    encoding: super::EncodingSettings,
    clipboard: super::clipboard::Settings,
    file_transfer: bool,
    port_mapping: bool,
    remote_terminal: bool,
    remote_power: bool,
    wol: bool,
    power_executing: bool,
    port_revision: u64,
    terminal_revision: u64,
    audio_device: watch::Sender<Option<super::audio::Device>>,
    audio_defaults: super::audio::DefaultDevices,
    audio_quality: crate::media::audio::encoder::Quality,
    audio_inventory: super::audio::Inventory,
    media: u64,
    stream_generations: std::collections::BTreeMap<usize, u64>,
    allowed: bool,
    policies: super::policy::DevicePolicies,
    /// 远程协助的开关。单独存一份是为了让上线判定不必再进去拿协助那边的锁
    /// （那条路径是反方向加锁的）。
    assist_enabled: bool,
    active: bool,
    dirty: bool,
    last_controlled: Option<std::time::Instant>,
    connected_since: Option<std::time::Instant>,
    remote_action: Option<RemoteAction>,
    updating: bool,
    update_notice: Option<Arc<super::peer::UpdateNotice>>,
    privacy_emergency: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    status: Status,
}

/// 同账号远程控制这一路是否开着：总开关，或者被单独放行的设备。
fn control_online(state: &Ownership) -> bool {
    state.active && (state.allowed || super::policy::any_allowed(&state.policies))
}

/// 本机要不要对服务端保持「可被控」。远程协助开着也得在线，否则协助根本连不进来。
fn want_online(state: &Ownership) -> bool {
    control_online(state) || (state.active && state.assist_enabled)
}

#[derive(Clone)]
pub(crate) struct Handle {
    pub(crate) wol: super::wol::Handle,
    pub(crate) wol_setup: super::wol::setup::Handle,
    pub(crate) power: super::power::Handle,
    pub(crate) assistance: super::assist::Handle,
    desired: watch::Sender<Option<AccessRequest>>,
    port_changed: watch::Sender<u64>,
    terminal_changed: watch::Sender<u64>,
    ownership: Arc<Mutex<Ownership>>,
    store: Option<settings::Store>,
    saving: Arc<tokio::sync::Mutex<()>>,
    media: Arc<super::desktop::Cache>,
    scope: String,
    account: String,
    device: String,
    guest: bool,
}

impl Default for Handle {
    fn default() -> Self {
        Self {
            wol: Default::default(),
            wol_setup: Default::default(),
            power: Default::default(),
            assistance: Default::default(),
            desired: watch::channel(None).0,
            port_changed: watch::channel(0).0,
            terminal_changed: watch::channel(0).0,
            ownership: Arc::new(Mutex::new(Ownership {
                permission: 0,
                settings_revision: 0,
                encoding: Default::default(),
                clipboard: Default::default(),
                file_transfer: true,
                port_mapping: false,
                remote_terminal: true,
                remote_power: false,
                wol: false,
                power_executing: false,
                port_revision: 0,
                terminal_revision: 0,
                audio_device: watch::channel(None).0,
                audio_defaults: Default::default(),
                audio_quality: Default::default(),
                audio_inventory: Default::default(),
                media: 0,
                stream_generations: Default::default(),
                allowed: false,
                policies: Default::default(),
                assist_enabled: false,
                active: true,
                dirty: false,
                last_controlled: None,
                connected_since: None,
                remote_action: None,
                updating: false,
                update_notice: None,
                privacy_emergency: None,
                status: Status::default(),
            })),
            store: None,
            saving: Arc::new(tokio::sync::Mutex::new(())),
            media: Arc::default(),
            scope: String::new(),
            account: String::new(),
            device: String::new(),
            guest: false,
        }
    }
}

fn finish_session(state: &mut Ownership) {
    // Only the session owner has this clock. A GUI observer losing its IPC
    // connection must not manufacture a remote-session termination event.
    if let (Some(since), Some(connection)) = (state.connected_since, &state.status.connection) {
        let mut connection = connection.clone();
        connection.elapsed_seconds = Some(since.elapsed().as_secs());
        connection.observation_lost = false;
        state.status.ended_connection = Some(EndedConnection {
            id: uuid::Uuid::new_v4().simple().to_string(),
            connection,
            assistance: state.status.assistance,
            ended_at: chrono::Utc::now().timestamp(),
        });
    }
    for notice in &mut state.status.file_transfers {
        notice.interrupt();
    }
    clear_session(state);
}

fn disconnect_session(state: &mut Ownership, expected: &str, managed: bool) -> bool {
    if !state.active || state.status.disconnect_target() != Some(expected) {
        return false;
    }
    if managed {
        state.remote_action = Some(RemoteAction::Disconnect(expected.to_owned()));
    } else {
        state.media = state.media.wrapping_add(1);
        finish_session(state);
        state.status.message = "等待连接".into();
    }
    true
}
fn clear_session(state: &mut Ownership) {
    state.connected_since = None;
    state.status.connection = None;
    state.update_notice = None;
    state.privacy_emergency = None;
    state.status.privacy_mode = 1;
    state.status.direct_display = Default::default();
    if state.status.connected {
        state.last_controlled = Some(std::time::Instant::now());
    }
    state.status.connected = false;
    state.status.session_active = false;
    state.status.clipboard = Default::default();
    state.status.files = Default::default();
    state.status.ports = Default::default();
    state.status.assistance = false;
    state.status.encoder = None;
    state.status.capture = None;
    state.status.screen = None;
    state.status.video = None;
    state.status.input_backend = None;
    state.status.input_error = None;
    state.status.audio = Default::default();
    state.status.microphone = Default::default();
    state.status.streams.clear();
    state.stream_generations.clear();
}

impl Handle {
    pub(crate) async fn prepare_update(&self) -> anyhow::Result<()> {
        let notice = {
            let mut state = lock(&self.ownership);
            state.updating = true;
            if state.status.connected && !state.status.assistance {
                Some(
                    state
                        .update_notice
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("更新通知尚未准备完成")),
                )
            } else {
                None
            }
        };
        let result = match notice {
            Some(Ok(notice)) => notice.send().await,
            Some(Err(error)) => Err(error),
            None => Ok(()),
        };
        if let Err(error) = result {
            // PrepareUpdate closes admission, not a remote-consent gate. A
            // controller that cannot acknowledge must not veto a local update.
            // Pause/deployment still owns and verifies actual process exit.
            tracing::warn!(error=%format!("{error:#}"), "update notification unavailable; continuing local shutdown");
        }
        Ok(())
    }
    pub(crate) fn scope(&self) -> &str {
        &self.scope
    }
    pub(crate) fn cancel_update(&self) {
        let mut state = lock(&self.ownership);
        state.updating = false;
        if let Some(notice) = &state.update_notice {
            notice.reset();
        }
        drop(state);
        if let Err(error) = super::update_resume::clear(&self.scope) {
            tracing::warn!(%error, "cancelled update media handoff cleanup failed");
        }
    }
    pub(crate) fn bind_account(&mut self, account: String) {
        self.account = account;
    }
    pub(crate) fn take_remote_action(&self) -> Option<RemoteAction> {
        lock(&self.ownership).remote_action.take()
    }
    pub(crate) async fn apply_remote(
        &self,
        snapshot: crate::platform::windows::host_service::resident::Snapshot,
    ) {
        self.media.replace(snapshot.capabilities).await;
        let mut state = lock(&self.ownership);
        if !state.active {
            return;
        }
        if state.dirty {
            // Pending local preferences must not freeze the observed live session.
            let mut status = snapshot.status;
            status.saving = state.status.saving;
            status.settings_error = state.status.settings_error.clone();
            state.status = status;
            return;
        }
        state.allowed = snapshot.allowed;
        state.policies = snapshot.device_policies;
        state.assist_enabled = snapshot.assistance.settings.enabled;
        state.encoding = snapshot.encoding;
        state.audio_device.send_replace(snapshot.audio_device);
        state.audio_defaults = snapshot.audio_defaults;
        state.audio_quality = snapshot.audio_quality;
        state.clipboard = snapshot.clipboard;
        state.file_transfer = snapshot.file_transfer;
        state.port_mapping = snapshot.port_mapping;
        state.remote_terminal = snapshot.remote_terminal;
        state.remote_power = snapshot.remote_power;
        state.wol = snapshot.wol;
        state.status = snapshot.status;
        self.assistance.replace(snapshot.assistance);
    }
    pub(crate) fn remote_failed(&self, error: String) {
        let mut state = lock(&self.ownership);
        let observed = state.status.connection.clone();
        clear_session(&mut state);
        // Losing the IPC observer is not evidence that remote access ended.
        state.status.connection = observed
            .filter(|c| c.elapsed_seconds.is_some())
            .map(|mut c| {
                c.observation_lost = true;
                c
            });
        state.status.ready = false;
        state.status.error = Some(error);
        state.status.message = "后台连接中断".into();
    }
    pub(crate) async fn prepare_startup(
        &self,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        if crate::platform::windows::host_service::resident::managed() {
            return Ok(());
        }
        tokio::task::spawn_blocking(super::displays::recovery::recover_abandoned).await??;
        let screens = capture::screens()?;
        let Some(screen) = screens
            .iter()
            .find(|s| s.primary)
            .or(screens.first())
            .cloned()
        else {
            return Ok(());
        };
        let owner = self.clone();
        self.media
            .prepare(
                screen,
                self.encoding_settings().gpu_compatibility,
                move || !cancel.is_cancelled() && lock(&owner.ownership).active,
            )
            .await?;
        Ok(())
    }
    pub(crate) async fn invalidate_media(&self) {
        self.media.invalidate().await;
    }
    pub(crate) fn load(account: &str, device: &str) -> Self {
        Self::load_store(account, device, false, settings::Store::new(account, device))
    }
    pub(crate) fn load_guest(device: &str) -> Self {
        Self::load_store("guest", device, true, settings::Store::guest(device))
    }
    pub(crate) fn is_guest(&self) -> bool {
        self.guest
    }
    fn load_store(
        account: &str,
        device: &str,
        guest: bool,
        store: anyhow::Result<settings::Store>,
    ) -> Self {
        use sha2::{Digest, Sha256};
        let mut handle = Self::default();
        handle.scope = format!("{:x}", Sha256::digest(format!("{account}\0{device}")));
        handle.account = account.to_owned();
        handle.device = device.to_owned();
        handle.guest = guest;
        let result = store.and_then(|store| {
            handle.store = Some(store.clone());
            store.load()
        });
        match result {
            Ok((
                allowed,
                encoding,
                audio_device,
                audio_defaults,
                audio_quality,
                assistance,
                clipboard,
                file_transfer,
                port_mapping,
                remote_terminal,
                remote_power,
                wol,
                policies,
            )) => {
                let assist_enabled = assistance.enabled;
                let _ = handle.assistance.configure(assistance);
                let request = {
                    let mut state = lock(&handle.ownership);
                    // 游客模式以前会把协助开关映射写进 allow_control，加载时忽略遗留值，
                    // 避免升级后关闭协助时本机仍然挂在线上。
                    state.allowed = if guest { false } else { allowed };
                    state.policies = if guest { Default::default() } else { policies };
                    state.assist_enabled = assist_enabled;
                    state.encoding = encoding;
                    // An unavailable encoder choice must remain editable without
                    // discarding unrelated saved permissions and device settings.
                    state.status.settings_error =
                        encoding.validate().err().map(|error| error.to_string());
                    state.audio_device.send_replace(audio_device);
                    state.audio_defaults = audio_defaults;
                    state.audio_quality = audio_quality;
                    state.clipboard = clipboard;
                    state.file_transfer = file_transfer;
                    state.port_mapping = port_mapping;
                    state.remote_terminal = remote_terminal;
                    state.remote_power = remote_power;
                    state.wol = wol;
                    state.dirty = false;
                    state.status.saving = false;
                    let online = want_online(&state);
                    if online {
                        state.permission = state.permission.wrapping_add(1);
                        state.status.message = "正在启用被控…".into();
                        Some(AccessRequest {
                            generation: state.permission,
                        })
                    } else {
                        state.status.message = "已禁止被控".into();
                        None
                    }
                };
                handle.desired.send_replace(request);
            }
            Err(error) => lock(&handle.ownership).status.settings_error = Some(error.to_string()),
        }
        handle
    }
    pub(crate) fn allowed(&self) -> bool {
        lock(&self.ownership).allowed
    }
    pub(crate) fn audio_device(&self) -> Option<super::audio::Device> {
        lock(&self.ownership).audio_device.borrow().clone()
    }
    pub(crate) fn audio_defaults(&self) -> super::audio::DefaultDevices {
        lock(&self.ownership).audio_defaults
    }
    pub(crate) fn file_transfer_allowed(&self) -> bool {
        lock(&self.ownership).file_transfer
    }
    pub(crate) fn set_file_transfer_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.file_transfer != allowed {
            state.file_transfer = allowed;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn wol_allowed(&self) -> bool {
        lock(&self.ownership).wol
    }
    pub(crate) fn wol_setup_status(&self, status: super::wol::setup::Status) {
        let mut s = lock(&self.ownership);
        if s.active {
            s.status.wol_setup = status;
        }
    }
    pub(crate) fn wol_setup_action(&self, action: super::wol::setup::Action) -> anyhow::Result<()> {
        anyhow::ensure!(!self.guest && lock(&self.ownership).active, "请先登录");
        use crate::platform::windows::host_service::resident;
        if resident::managed() {
            resident::call(resident::Request::WolSetup {
                account: self.account.clone(),
                action,
            })
            .map(|_| ())
        } else {
            self.wol_setup.act(action)
        }
    }
    pub(crate) fn wol_permitted(&self) -> bool {
        let s = lock(&self.ownership);
        // 只要本机还挂在同账号控制线上就成立，总开关或单台设备的放行都算。
        !self.guest && control_online(&s) && s.wol
    }
    pub(crate) fn wol_registration_permitted(&self) -> bool {
        let s = lock(&self.ownership);
        !self.guest && control_online(&s) && (s.wol || self.wol_setup.enabled())
    }
    pub(crate) fn set_wol_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut s = lock(&self.ownership);
        anyhow::ensure!(
            s.active && (!allowed || !self.guest),
            "当前账号不可启用局域网唤醒协助"
        );
        if s.wol != allowed {
            s.wol = allowed;
            s.settings_revision = s.settings_revision.wrapping_add(1);
            s.dirty = true;
            s.status.saving = true;
            s.status.settings_error = None;
            self.wol.change();
        }
        Ok(())
    }
    pub(crate) fn wol_status(&self, revision: u64, status: super::wol::Status) {
        let mut s = lock(&self.ownership);
        if s.active && self.wol.revision() == revision {
            s.status.wol = status;
        }
    }
    pub(crate) fn power_allowed(&self) -> bool {
        lock(&self.ownership).remote_power
    }
    pub(crate) fn power_permitted(&self) -> bool {
        let state = lock(&self.ownership);
        !self.guest && control_online(&state) && state.remote_power && !state.updating
    }
    pub(crate) fn set_power_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.active && (!allowed || !self.guest),
            "当前账号不可启用远程电源操作"
        );
        if state.remote_power != allowed {
            state.remote_power = allowed;
            state.power_executing = false;
            state.status.power_message = None;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
            self.power.invalidate();
        }
        Ok(())
    }
    pub(crate) fn begin_power(&self) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            !self.guest && control_online(&state) && state.remote_power && !state.updating,
            "远程电源许可已撤销"
        );
        state.power_executing = true;
        state.status.power_message = Some("正在结束连接并执行电源操作…".into());
        Ok(())
    }
    pub(crate) fn power_result(&self, result: Result<(), String>) {
        let mut state = lock(&self.ownership);
        // Windows may allow the user to cancel shutdown for unsaved applications.
        // Do not leave remote access permanently disabled after API acceptance.
        state.power_executing = false;
        match result {
            Ok(()) => state.status.power_message = Some("Windows 已接受电源请求".into()),
            Err(error) => {
                state.power_executing = false;
                state.status.power_message = Some(error);
            }
        }
    }
    pub(crate) fn port_mapping_allowed(&self) -> bool {
        lock(&self.ownership).port_mapping
    }
    pub(crate) fn set_port_mapping_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.port_mapping != allowed {
            state.port_mapping = allowed;
            state.port_revision = state.port_revision.wrapping_add(1);
            self.port_changed.send_replace(state.port_revision);
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn terminal_allowed(&self) -> bool {
        lock(&self.ownership).remote_terminal
    }
    pub(crate) fn set_terminal_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.active && (!allowed || !self.guest),
            "当前账号不可启用远程终端"
        );
        if state.remote_terminal != allowed {
            state.remote_terminal = allowed;
            state.terminal_revision = state.terminal_revision.wrapping_add(1);
            self.terminal_changed.send_replace(state.terminal_revision);
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn clipboard_settings(&self) -> super::clipboard::Settings {
        lock(&self.ownership).clipboard
    }
    pub(crate) fn set_clipboard_settings(
        &self,
        settings: super::clipboard::Settings,
    ) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.clipboard != settings {
            state.clipboard = settings;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        lock(&self.ownership).audio_quality
    }
    pub(crate) fn set_audio_quality(
        &self,
        quality: crate::media::audio::encoder::Quality,
    ) -> anyhow::Result<()> {
        quality.validate()?;
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.audio_quality != quality {
            state.audio_quality = quality;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn set_audio_defaults(
        &self,
        selected: super::audio::DefaultDevices,
    ) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.audio_defaults != selected {
            state.audio_defaults = selected;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn set_audio_device(
        &self,
        device: Option<super::audio::Device>,
    ) -> anyhow::Result<()> {
        if let Some(device) = &device {
            device.validate()?;
        }
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        let changed = *state.audio_device.borrow() != device;
        if changed {
            state.audio_device.send_replace(device);
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn audio_devices(&self) -> super::audio::Inventory {
        lock(&self.ownership).audio_inventory.clone()
    }
    pub(crate) fn request_audio_devices(&self) -> bool {
        let mut state = lock(&self.ownership);
        let list = &mut state.audio_inventory;
        if list.pending
            || list
                .updated
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(2))
        {
            return false;
        }
        list.pending = true;
        true
    }
    pub(crate) fn audio_devices_failed(&self) {
        let mut state = lock(&self.ownership);
        state.audio_inventory.pending = false;
        state.audio_inventory.updated = Some(std::time::Instant::now());
        state.audio_inventory.error = Some("读取播放设备失败".into());
    }
    pub(crate) async fn refresh_audio_devices(&self) {
        let result =
            tokio::task::spawn_blocking(|| -> anyhow::Result<Vec<super::audio::Device>> {
                let devices = crate::platform::windows::loopback::Devices::new()?;
                let mut result: Vec<_> = devices
                    .list()?
                    .into_iter()
                    .map(|device| super::audio::Device {
                        name: device.name(),
                        id: device.id,
                    })
                    .collect();
                result.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
                Ok(result)
            })
            .await;
        let mut state = lock(&self.ownership);
        let list = &mut state.audio_inventory;
        list.pending = false;
        list.updated = Some(std::time::Instant::now());
        match result {
            Ok(Ok(devices)) => {
                list.devices = devices;
                list.error = None;
            }
            Ok(Err(error)) => list.error = Some(format!("读取播放设备失败：{error:#}")),
            Err(_) => list.error = Some("读取播放设备任务中断".into()),
        }
    }
    pub(crate) fn encoding_settings(&self) -> super::EncodingSettings {
        lock(&self.ownership).encoding
    }
    pub(crate) fn set_encoding_settings(
        &self,
        encoding: super::EncodingSettings,
    ) -> anyhow::Result<()> {
        encoding.validate()?;
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.encoding != encoding {
            state.encoding = encoding;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn capabilities(&self) -> Option<Arc<super::desktop::Capabilities>> {
        self.media.snapshot()
    }
    pub(crate) fn set_allowed(&self, allowed: bool) {
        let (control_lost, revoke) = {
            let mut state = lock(&self.ownership);
            if !state.active || state.allowed == allowed {
                return;
            }
            let was_online = want_online(&state);
            state.allowed = allowed;
            let online = want_online(&state);
            let control_active = control_online(&state);
            self.wol.change();
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
            let mut revoke = false;
            if online != was_online {
                state.permission = state.permission.wrapping_add(1);
                finish_session(&mut state);
                state.status.ready = false;
                state.status.error = None;
                state.status.message = if online {
                    "正在启用被控…"
                } else {
                    "已禁止被控"
                }
                .into();
                self.desired.send_replace(online.then_some(AccessRequest {
                    generation: state.permission,
                }));
            } else if online && !state.status.assistance {
                // 关掉总开关但白名单里还有设备时，保留房间只踢掉不在白名单里的会话。
                let controller = state
                    .status
                    .connection
                    .as_ref()
                    .map(|c| c.device_id.as_str())
                    .filter(|id| !id.is_empty());
                revoke = controller.is_some_and(|id| {
                    !super::policy::admits(&state.policies, id, state.allowed)
                });
            }
            (!control_active, revoke)
        };
        if control_lost {
            self.power.invalidate();
            if !crate::platform::windows::host_service::resident::managed() {
                if let Err(error) = super::update_resume::clear(&self.scope) {
                    tracing::warn!(%error, "revoked update media handoff cleanup failed");
                }
            }
        }
        if revoke && !crate::platform::windows::host_service::resident::managed() {
            self.disconnect();
        }
    }
    /// 同账号设备的单独许可。总开关是默认值，这里存的是偏离它的部分。
    pub(crate) fn device_policies(&self) -> super::policy::DevicePolicies {
        lock(&self.ownership).policies.clone()
    }
    pub(crate) fn set_device_policy(
        &self,
        device: &str,
        policy: super::policy::DevicePolicy,
    ) -> anyhow::Result<()> {
        let mut policies = self.device_policies();
        super::policy::insert(&mut policies, device, policy);
        self.set_device_policies(policies)
    }
    pub(crate) fn set_device_policies(
        &self,
        policies: super::policy::DevicePolicies,
    ) -> anyhow::Result<()> {
        let (revoke, control_lost) = {
            let mut state = lock(&self.ownership);
            anyhow::ensure!(state.active, "账号会话已结束");
            if state.policies == policies {
                return Ok(());
            }
            anyhow::ensure!(!self.guest, "游客模式不支持按设备设置权限");
            let was_online = want_online(&state);
            let was_control = control_online(&state);
            state.policies = policies;
            let online = want_online(&state);
            let control_active = control_online(&state);
            if control_active != was_control {
                self.wol.change();
            }
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
            let mut revoke = false;
            if online != was_online {
                state.permission = state.permission.wrapping_add(1);
                finish_session(&mut state);
                state.status.ready = false;
                state.status.error = None;
                state.status.message = if online {
                    "正在启用被控…"
                } else {
                    "已禁止被控"
                }
                .into();
                self.desired.send_replace(online.then_some(AccessRequest {
                    generation: state.permission,
                }));
            } else if online && !state.status.assistance {
                // 已经连着的那台设备被改成禁止时，改完就该断开，而不是等它下一次接入。
                let controller = state
                    .status
                    .connection
                    .as_ref()
                    .map(|c| c.device_id.as_str())
                    .filter(|id| !id.is_empty());
                revoke = controller.is_some_and(|id| {
                    !super::policy::admits(&state.policies, id, state.allowed)
                });
            }
            (revoke, !control_active)
        };
        if control_lost {
            self.power.invalidate();
        }
        // 装成服务时由常驻端自己按新策略断开；这台观察端再发一次，那边会撞上
        // 「该连接已结束或已更换」。
        if revoke && !crate::platform::windows::host_service::resident::managed() {
            self.disconnect();
        }
        Ok(())
    }
    pub(crate) fn set_assistance(&self, settings: super::assist::Settings) -> anyhow::Result<()> {
        let active = lock(&self.ownership).active;
        anyhow::ensure!(active, "账号会话已结束");
        let enabled = settings.enabled;
        // 协助那边的锁不在这把锁里拿：它的后台线程恰好是反方向加锁的。
        let changed = self.assistance.configure(settings)?;
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        let was_online = want_online(&state);
        state.assist_enabled = enabled;
        if changed {
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        // 协助开关自己就能把本机拉上线，反过来也要能放下去。
        let online = want_online(&state);
        if online != was_online {
            state.permission = state.permission.wrapping_add(1);
            finish_session(&mut state);
            state.status.ready = false;
            state.status.error = None;
            state.status.message = if online {
                "正在启用被控…"
            } else {
                "已禁止被控"
            }
            .into();
            self.desired.send_replace(online.then_some(AccessRequest {
                generation: state.permission,
            }));
        }
        Ok(())
    }
    pub(crate) async fn persist_settings(&self) {
        let _saving = self.saving.lock().await;
        loop {
            let (
                revision,
                allowed,
                encoding,
                audio_device,
                audio_defaults,
                audio_quality,
                assistance,
                clipboard,
                file_transfer,
                port_mapping,
                remote_terminal,
                remote_power,
                wol,
                device_policies,
            ) = {
                let state = lock(&self.ownership);
                if !state.dirty {
                    return;
                }
                (
                    state.settings_revision,
                    state.allowed,
                    state.encoding,
                    state.audio_device.borrow().clone(),
                    state.audio_defaults,
                    state.audio_quality,
                    self.assistance.settings(),
                    state.clipboard,
                    state.file_transfer,
                    state.port_mapping,
                    state.remote_terminal,
                    state.remote_power,
                    state.wol,
                    state.policies.clone(),
                )
            };
            let result = if crate::platform::windows::host_service::resident::managed() {
                crate::platform::windows::host_service::resident::request(
                    crate::platform::windows::host_service::resident::Request::Settings {
                        account: self.account.clone(),
                        allowed,
                        encoding,
                        audio_device,
                        audio_defaults,
                        audio_quality,
                        assistance,
                        clipboard,
                        file_transfer,
                        port_mapping,
                        remote_terminal,
                        remote_power,
                        wol,
                        device_policies,
                    },
                )
                .await
                .map(|_| ())
            } else if let Some(store) = self.store.clone() {
                tokio::task::spawn_blocking(move || {
                    store.save(
                        allowed,
                        encoding,
                        audio_device,
                        audio_defaults,
                        audio_quality,
                        assistance,
                        clipboard,
                        file_transfer,
                        port_mapping,
                        remote_terminal,
                        remote_power,
                        wol,
                        device_policies,
                    )
                })
                .await
                .map_err(|_| anyhow::anyhow!("被控设置保存任务中断"))
                .and_then(|r| r)
            } else {
                Err(anyhow::anyhow!("被控设置存储不可用"))
            };
            let mut state = lock(&self.ownership);
            if state.settings_revision != revision {
                continue;
            }
            state.dirty = false;
            state.status.saving = false;
            state.status.settings_error = result.err().map(|e| e.to_string());
            return;
        }
    }
    pub(crate) fn retry(&self) {
        if crate::platform::windows::host_service::resident::managed() {
            lock(&self.ownership).remote_action = Some(RemoteAction::Retry);
            return;
        }
        let mut state = lock(&self.ownership);
        if !want_online(&state) {
            return;
        }
        state.permission = state.permission.wrapping_add(1);
        finish_session(&mut state);
        state.status.ready = false;
        state.status.error = None;
        state.status.message = "正在启用被控…".into();
        self.desired.send_replace(Some(AccessRequest {
            generation: state.permission,
        }));
    }
    pub(crate) fn retire(&self) {
        self.wol.online(false);
        self.power.invalidate();
        self.assistance.unavailable();
        let mut state = lock(&self.ownership);
        let clear_update =
            !state.updating && !crate::platform::windows::host_service::resident::managed();
        state.active = false;
        state.permission = state.permission.wrapping_add(1);
        finish_session(&mut state);
        state.status.ready = false;
        state.status.message = "本机离线".into();
        self.desired.send_replace(None);
        drop(state);
        if clear_update {
            if let Err(error) = super::update_resume::clear(&self.scope) {
                tracing::warn!(%error, "retired update media handoff cleanup failed");
            }
        }
    }
    pub(crate) fn room_closed(&self) {
        self.assistance.unavailable();
        let mut state = lock(&self.ownership);
        state.permission = state.permission.wrapping_add(1);
        finish_session(&mut state);
        state.status.ready = false;
        state.status.message = "本机离线".into();
        let online = want_online(&state);
        self.desired.send_replace(online.then_some(AccessRequest {
            generation: state.permission,
        }));
    }
    pub(crate) fn disconnect(&self) {
        let session = lock(&self.ownership)
            .status
            .connection
            .as_ref()
            .map(|c| c.session_id.clone());
        if let Some(session) = session {
            self.disconnect_session(&session);
        }
    }
    pub(crate) fn disconnect_session(&self, session: &str) -> bool {
        let managed = crate::platform::windows::host_service::resident::managed();
        disconnect_session(&mut lock(&self.ownership), session, managed)
    }
    pub(crate) fn disable_privacy_and_lock(&self) -> bool {
        if crate::platform::windows::host_service::resident::managed() {
            return crate::platform::windows::host_service::resident::call(
                crate::platform::windows::host_service::resident::Request::DisablePrivacyAndLock {
                    account: self.account.clone(),
                },
            )
            .is_ok();
        }
        let cb = lock(&self.ownership).privacy_emergency.clone();
        cb.is_some_and(|cb| cb())
    }
    pub(crate) fn requested(&self) -> bool {
        let state = lock(&self.ownership);
        want_online(&state)
            && !state.power_executing
            && !crate::platform::suspend::state().suspended
    }
    /// 同账号远程控制这一路是否开着。总开关或被单独放行的设备都算，
    /// 唤醒协助、关机等能力只跟这一路走。
    pub(crate) fn remotely_controllable(&self) -> bool {
        control_online(&lock(&self.ownership))
    }
    pub(crate) fn subscribe(&self) -> watch::Receiver<Option<AccessRequest>> {
        self.desired.subscribe()
    }
    pub(crate) fn status(&self) -> Status {
        let state = lock(&self.ownership);
        let mut status = state.status.clone();
        if let (Some(connection), Some(since)) = (&mut status.connection, state.connected_since) {
            connection.elapsed_seconds = Some(since.elapsed().as_secs());
        }
        status
    }
    pub(crate) fn update(&self, ready: bool, connected: bool, message: impl Into<String>) {
        Self::update_locked(&mut lock(&self.ownership), ready, connected, message.into());
    }
    fn update_locked(state: &mut Ownership, ready: bool, connected: bool, message: String) {
        if connected && state.status.connection.is_some() && state.connected_since.is_none() {
            state.connected_since = Some(std::time::Instant::now());
        }
        if connected || state.status.connected {
            state.last_controlled = Some(std::time::Instant::now());
        }
        state.status.ready = ready;
        state.status.connected = connected;
        state.status.message = message;
    }
    pub(crate) fn lease(&self, request: &AccessRequest) -> Lease {
        Lease {
            handle: self.clone(),
            permission: request.generation,
            admitted: false,
            media: None,
            track: 0,
            stream_generation: None,
            stop: None,
            assistance: None,
            power_epoch: None,
        }
    }
    pub(crate) fn last_controlled_interval(&self) -> i64 {
        lock(&self.ownership)
            .last_controlled
            .map_or(-1, |at| at.elapsed().as_secs().min(i64::MAX as u64) as i64)
    }
}

#[derive(Clone)]
pub(crate) struct Lease {
    handle: Handle,
    permission: u64,
    /// 这条许可已经按设备策略判定过：总开关关着也照常放行。
    admitted: bool,
    media: Option<u64>,
    track: usize,
    stream_generation: Option<u64>,
    stop: Option<tokio_util::sync::CancellationToken>,
    assistance: Option<tokio_util::sync::CancellationToken>,
    power_epoch: Option<u64>,
}

/// Unique connection owner. Callback clones only hold the checked lease.
pub(crate) struct SessionLease(Lease);
impl std::ops::Deref for SessionLease {
    type Target = Lease;
    fn deref(&self) -> &Lease {
        &self.0
    }
}
impl Drop for SessionLease {
    fn drop(&mut self) {
        self.0.finish();
    }
}
impl Lease {
    pub(crate) fn controller(&self, device_id: &str, client_id: &str) {
        self.modify(|state| {
            let session_id = state
                .status
                .connection
                .as_ref()
                .map(|c| c.session_id.clone())
                .unwrap_or_default();
            state.status.connection = Some(ConnectionInfo {
                session_id,
                device_id: if crate::account::api::validate_device_id(device_id).is_ok() {
                    device_id.to_owned()
                } else {
                    String::new()
                },
                client_id: client_id.to_owned(),
                ..Default::default()
            });
        });
    }
    pub(crate) fn for_assistance(&self) -> anyhow::Result<Self> {
        let mut lease = self.clone();
        lease.assistance = Some(self.handle.assistance.admission()?);
        Ok(lease)
    }
    pub(crate) fn is_assistance(&self) -> bool {
        self.assistance.is_some()
    }
    /// Explicit extra-display requests are account-only. This is separate
    /// from resolution conversion, headless recovery and releasing a screen.
    pub(crate) fn display_expansion_allowed(&self) -> bool {
        self.requested() && !self.is_assistance()
    }
    pub(crate) fn set_update_notice(&self, notice: Arc<super::peer::UpdateNotice>) {
        let mut state = lock(&self.handle.ownership);
        if self.current(&state) {
            state.update_notice = Some(notice);
        }
    }
    pub(crate) fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        self.handle.audio_quality()
    }
    pub(crate) fn audio_defaults(&self) -> super::audio::DefaultDevices {
        self.handle.audio_defaults()
    }
    pub(crate) fn audio_device_changes(&self) -> watch::Receiver<Option<super::audio::Device>> {
        lock(&self.handle.ownership).audio_device.subscribe()
    }
    pub(crate) fn with_cancellation(&self, stop: tokio_util::sync::CancellationToken) -> Self {
        let mut lease = self.clone();
        lease.stop = Some(stop);
        lease
    }
    pub(crate) fn display_scope(&self) -> &str {
        &self.handle.scope
    }
    pub(crate) fn begin_stream(&self, track: usize) -> anyhow::Result<Self> {
        let mut state = lock(&self.handle.ownership);
        anyhow::ensure!(self.current(&state), "本次被控许可已失效");
        let generation = state.stream_generations.entry(track).or_default();
        *generation = generation.wrapping_add(1);
        let mut lease = self.clone();
        lease.track = track;
        lease.stream_generation = Some(*generation);
        Ok(lease)
    }
    pub(crate) fn clear_stream(&self) {
        let mut state = lock(&self.handle.ownership);
        if self.current_owner(&state) {
            state.status.streams.remove(&self.track);
            let generation = state.stream_generations.entry(self.track).or_default();
            *generation = generation.wrapping_add(1);
            update_media_summary(&mut state.status);
        }
    }
    pub(crate) fn video(&self, encoding: Option<ActiveEncoding>) {
        self.modify(|state| {
            state.status.streams.entry(self.track).or_default().video = encoding;
            update_media_summary(&mut state.status);
        });
    }
    pub(crate) async fn prepare_media(
        &self,
        screen: capture::Screen,
        gpu_compatibility: bool,
    ) -> anyhow::Result<Arc<super::desktop::Capabilities>> {
        let lease = self.clone();
        self.handle
            .media
            .prepare(screen, gpu_compatibility, move || lease.requested())
            .await
    }
    fn current(&self, state: &Ownership) -> bool {
        self.current_owner(state)
            && !crate::platform::suspend::state().suspended
            && self.power_epoch.is_none_or(crate::platform::suspend::valid)
            && self.stop.as_ref().is_none_or(|stop| !stop.is_cancelled())
            && self
                .assistance
                .as_ref()
                .is_none_or(|stop| !stop.is_cancelled())
    }
    fn current_owner(&self, state: &Ownership) -> bool {
        let permitted = if self.is_assistance() {
            state.active && state.assist_enabled
        } else if self.admitted {
            control_online(state)
        } else {
            want_online(state)
        };
        permitted
            && self.permission == state.permission
            && self.media.is_none_or(|m| m == state.media)
            && self
                .stream_generation
                .is_none_or(|g| state.stream_generations.get(&self.track) == Some(&g))
    }
    fn modify(&self, update: impl FnOnce(&mut Ownership)) {
        let mut state = lock(&self.handle.ownership);
        if self.current(&state) {
            update(&mut state);
        }
    }
    /// 按主控设备 ID 判一次许可。判定通过后这条 lease 不再随总开关失效，
    /// 「总开关关掉、只放行某几台」才算数。
    pub(crate) fn admit(&self, controller: &str) -> anyhow::Result<Self> {
        // 标识由主控自报，必须先按 `controller()` 同样的口径校验：一个空串或
        // 随便编的 ID 查不到条目就会落到「跟随全局」，把禁止绕过去。
        anyhow::ensure!(
            crate::account::api::validate_device_id(controller).is_ok(),
            "主控设备标识无效"
        );
        let mut lease = self.clone();
        let state = lock(&self.handle.ownership);
        anyhow::ensure!(
            state.active && self.permission == state.permission,
            "本次被控许可已失效"
        );
        anyhow::ensure!(
            super::policy::admits(&state.policies, controller, state.allowed),
            "本机已禁止这台设备控制"
        );
        lease.admitted = true;
        Ok(lease)
    }
    pub(crate) fn peer_lease(&self) -> anyhow::Result<SessionLease> {
        let power = crate::platform::suspend::Bound::new()?;
        let mut state = lock(&self.handle.ownership);
        anyhow::ensure!(self.current(&state), "本次被控许可已失效");
        anyhow::ensure!(!state.updating, "被控端正在更新，请稍后重新连接");
        anyhow::ensure!(!state.power_executing, "被控端正在执行电源操作");
        state.media = state.media.wrapping_add(1);
        finish_session(&mut state);
        state.status.session_active = true;
        state.status.connection = Some(ConnectionInfo {
            session_id: uuid::Uuid::new_v4().simple().to_string(),
            ..Default::default()
        });
        state.status.assistance = self.is_assistance();
        state.status.error = None;
        Ok(SessionLease(Self {
            handle: self.handle.clone(),
            permission: self.permission,
            admitted: self.admitted,
            media: Some(state.media),
            track: 0,
            stream_generation: None,
            stop: None,
            assistance: self.assistance.clone(),
            power_epoch: Some(power.epoch()),
        }))
    }
    pub(crate) fn finish(&self) {
        let mut state = lock(&self.handle.ownership);
        if self.current_owner(&state) {
            if self.media.is_some() {
                state.media = state.media.wrapping_add(1);
            }
            finish_session(&mut state);
            state.status.message = "等待连接".into();
        }
    }
    pub(crate) fn source(&self, screen: &capture::Screen, backend: &str) {
        self.modify(|state| {
            let stream = state.status.streams.entry(self.track).or_default();
            stream.capture = Some(backend.into());
            stream.screen = Some(screen.clone());
            update_media_summary(&mut state.status);
        });
    }
    pub(crate) fn encoder(
        &self,
        implementation: i32,
        maximum: (u32, u32),
        screen: &capture::Screen,
        capture: &str,
    ) {
        self.modify(|state| {
            let stream = state.status.streams.entry(self.track).or_default();
            stream.encoder = Some((implementation, maximum));
            stream.capture = Some(capture.into());
            stream.screen = Some(screen.clone());
            update_media_summary(&mut state.status);
        });
    }
    pub(crate) fn requested(&self) -> bool {
        self.current(&lock(&self.handle.ownership))
    }
    pub(crate) fn updating(&self) -> bool {
        lock(&self.handle.ownership).updating
    }
    pub(crate) fn update(&self, ready: bool, connected: bool, message: impl Into<String>) {
        self.modify(|state| Handle::update_locked(state, ready, connected, message.into()));
    }
    pub(crate) fn frame(&self) {
        self.modify(|state| {
            state.status.error = None;
            state.status.message = "正在被远程访问".into();
        });
    }
    pub(crate) fn audio_status(&self, audio: super::audio::Status) {
        self.modify(|state| state.status.audio = audio);
    }
    pub(crate) fn clipboard_settings(&self) -> super::clipboard::Settings {
        self.handle.clipboard_settings()
    }
    pub(crate) fn port_changes(&self) -> watch::Receiver<u64> {
        self.handle.port_changed.subscribe()
    }
    pub(crate) fn terminal_changes(&self) -> watch::Receiver<u64> {
        self.handle.terminal_changed.subscribe()
    }
    pub(crate) fn terminal_access(&self) -> bool {
        let state = lock(&self.handle.ownership);
        self.current(&state)
            && self.assistance.is_none()
            && !self.handle.guest
            && state.remote_terminal
    }
    pub(crate) fn port_policy(&self) -> (bool, u64) {
        let state = lock(&self.handle.ownership);
        (
            self.current(&state)
                && self.assistance.is_none()
                && !self.handle.guest
                && state.port_mapping,
            state.port_revision,
        )
    }
    pub(crate) fn port_status(&self, status: crate::features::port_mapping::host::Status) {
        self.modify(|s| s.status.ports = status);
    }
    pub(crate) fn diagnostic_input(&self) -> crate::diagnostics::bundle::Input {
        let status = self.handle.status();
        let mut private_values = vec![self.handle.scope.clone()];
        if !self.handle.account.is_empty() && self.handle.account != "guest" {
            private_values.push(self.handle.account.clone());
        }
        if !self.handle.device.is_empty() {
            private_values.push(self.handle.device.clone());
        }
        if let Some(connection) = &status.connection {
            if !connection.device_id.is_empty() {
                private_values.push(connection.device_id.clone());
            }
            if !connection.client_id.is_empty() {
                private_values.push(connection.client_id.clone());
            }
        }
        crate::diagnostics::bundle::Input {
            summary: serde_json::json!({"host": status, "source": "remote_host"}),
            private_values,
        }
    }
    pub(crate) fn file_access(&self) -> bool {
        self.requested()
            && self.assistance.is_none()
            && !self.handle.guest
            && self.handle.file_transfer_allowed()
    }
    pub(crate) fn file_scope(&self) -> String {
        let state = lock(&self.handle.ownership);
        format!(
            "{}:{}",
            self.handle.scope,
            state
                .status
                .connection
                .as_ref()
                .map_or("", |c| c.device_id.as_str())
        )
    }
    pub(crate) fn file_notices(
        &self,
        updates: Vec<crate::features::file_transfer::host::notices::Notice>,
    ) {
        if updates.is_empty() {
            return;
        }
        let mut state = lock(&self.handle.ownership);
        // Permit this owner's final cancellation report, but never resurrect an old account/session.
        if !self.current_owner(&state) {
            return;
        }
        let notices = &mut state.status.file_transfers;
        let now = chrono::Utc::now().timestamp();
        notices.retain(|v| v.state == 0 || now.saturating_sub(v.updated) < 120);
        for value in updates {
            if let Some(old) = notices.iter_mut().find(|n| n.id == value.id) {
                *old = value;
            } else {
                if notices.len() >= 24 {
                    let index = notices.iter().position(|n| n.state != 0).unwrap_or(0);
                    notices.remove(index);
                }
                notices.push(value);
            }
        }
    }
    pub(crate) fn file_status(&self, status: super::files::Status) {
        self.modify(|s| s.status.files = status);
    }
    pub(crate) fn clipboard_status(&self, status: super::clipboard::Status) {
        self.modify(|s| s.status.clipboard = status);
    }
    pub(crate) fn microphone_status(&self, microphone: super::microphone::Status) {
        self.modify(|state| state.status.microphone = microphone);
    }
    pub(crate) fn input_status(&self, backend: Option<&str>, error: Option<String>) {
        self.modify(|state| {
            state.status.input_backend = backend.map(str::to_owned);
            state.status.input_error = error;
        });
    }
    pub(crate) fn privacy_mode(&self, mode: i32) {
        self.modify(|state| {
            state.status.privacy_mode = mode;
        });
    }
    pub(crate) fn direct_display_status(&self, status: DirectDisplayStatus) {
        self.modify(|state| {
            state.status.direct_display = status;
        });
    }
    pub(crate) fn set_privacy_emergency(&self, cb: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.modify(|state| {
            state.privacy_emergency = Some(cb);
        });
    }
    pub(crate) fn recovery_failed(&self, error: impl Into<String>) {
        let mut state = lock(&self.handle.ownership);
        if self.media == Some(state.media) {
            state.status.error = Some(error.into());
        }
    }
    pub(crate) fn fail(&self, error: impl Into<String>) {
        let error = error.into();
        self.modify(|state| {
            tracing::warn!(track = self.track, %error, "host media operation failed");
            state.status.error = Some(error);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::host::policy::DevicePolicy;

    const ALLOWED_ID: &str = "1111111111111111";
    const OTHER_ID: &str = "2222222222222222";

    #[test]
    fn whitelisted_device_keeps_host_online_when_switch_off() {
        let handle = Handle::default();
        assert!(!handle.requested());
        assert!(!handle.remotely_controllable());

        handle
            .set_device_policy(ALLOWED_ID, DevicePolicy::Allow)
            .unwrap();
        assert!(handle.requested());
        assert!(handle.remotely_controllable());

        let request = handle
            .subscribe()
            .borrow()
            .clone()
            .expect("whitelist must request host room");
        let lease = handle.lease(&request);
        assert!(lease.requested());

        lease.update(true, false, "等待连接");
        assert!(handle.status().ready);

        let admitted = lease.admit(ALLOWED_ID).expect("whitelisted device admitted");
        assert!(admitted.requested());
        assert!(admitted.peer_lease().is_ok());

        assert!(lease.admit(OTHER_ID).is_err());
        assert!(lease.admit("").is_err());
        assert!(lease.admit("invalid").is_err());
    }

    #[test]
    fn turning_switch_off_keeps_room_and_disconnects_unlisted_controller() {
        let handle = Handle::default();
        handle.set_allowed(true);
        handle
            .set_device_policy(ALLOWED_ID, DevicePolicy::Allow)
            .unwrap();

        let request = handle.subscribe().borrow().clone().unwrap();
        let initial_gen = request.generation;
        let lease = handle.lease(&request);
        let session = lease.admit(OTHER_ID).unwrap().peer_lease().unwrap();
        session.controller(OTHER_ID, "client-1");
        assert!(handle.status().session_active);

        handle.set_allowed(false);
        assert!(handle.requested());
        assert_eq!(
            handle.subscribe().borrow().as_ref().map(|r| r.generation),
            Some(initial_gen),
            "room generation must stay intact while whitelist keeps host online"
        );
        assert!(
            !handle.status().session_active,
            "non-whitelisted active session must be disconnected"
        );
    }

    #[test]
    fn denying_connected_device_disconnects_and_clearing_whitelist_retires_room() {
        let handle = Handle::default();
        handle
            .set_device_policy(ALLOWED_ID, DevicePolicy::Allow)
            .unwrap();

        let request = handle.subscribe().borrow().clone().unwrap();
        let lease = handle.lease(&request);
        let session = lease.admit(ALLOWED_ID).unwrap().peer_lease().unwrap();
        session.controller(ALLOWED_ID, "client-1");
        assert!(handle.status().session_active);

        handle
            .set_device_policy(ALLOWED_ID, DevicePolicy::Deny)
            .unwrap();
        assert!(!handle.requested());
        assert!(!handle.remotely_controllable());
        assert!(handle.subscribe().borrow().is_none());
        assert!(!handle.status().session_active);
    }

    #[test]
    fn assistance_works_without_control_switch() {
        let handle = Handle::default();
        assert!(!handle.requested());
        assert!(!handle.remotely_controllable());

        let mut assist = handle.assistance.settings();
        assist.enabled = true;
        assist.refresh_code();
        handle.set_assistance(assist).unwrap();

        assert!(handle.requested());
        assert!(!handle.remotely_controllable());

        let request = handle
            .subscribe()
            .borrow()
            .clone()
            .expect("assistance must request host room");
        let lease = handle.lease(&request);
        assert!(lease.requested());
        lease.update(true, false, "等待连接");
        assert!(handle.status().ready);

        let mut snapshot = handle.assistance.snapshot();
        snapshot.ready = true;
        handle.assistance.replace(snapshot);

        assert!(lease.admit(ALLOWED_ID).is_err());
        let assist_lease = lease.for_assistance().expect("assistance admission");
        let session = assist_lease.peer_lease().expect("assistance peer lease");
        assert!(session.requested());
        drop(session);

        let mut off = handle.assistance.settings();
        off.enabled = false;
        handle.set_assistance(off).unwrap();
        assert!(!handle.requested());
        assert!(handle.subscribe().borrow().is_none());
    }
}
