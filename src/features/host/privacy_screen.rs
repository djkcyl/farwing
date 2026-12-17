//! Host-side privacy screen state machine, persistence, cloud screensaver sync, and emergency exit.
use crate::{
    account::api::screensaver::{ScreensaverDetail, download_screensaver_image},
    features::host::{Lease, displays, lock},
    platform::privacy_screen::{
        self as native, DecodedImage, PrivacyNativeSession, ScreensaverBitmaps,
        decode_screensaver_image,
    },
    protocol::entitlements::Snapshot as EntitlementSnapshot,
    session::host_client::HostClient,
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

pub(crate) const PS_NOT_SET: i32 = 1;
pub(crate) const PS_NORMAL: i32 = 2;
pub(crate) const PS_ENHANCED: i32 = 3;

pub(crate) const ERR_OK: i32 = 0;
pub(crate) const ERR_OS_UNSUPPORTED: i32 = 1;
pub(crate) const ERR_NO_UI_ACCESS: i32 = 2;
pub(crate) const ERR_ASSISTANCE_BLOCKED: i32 = 402;
pub(crate) const ERR_NO_SESSION: i32 = 403;
pub(crate) const ERR_ENTITLEMENT_DENIED: i32 = 405;
pub(crate) const ERR_DISPLAY_SWITCH_FAILED: i32 = 505;
pub(crate) const ERR_RDP_BLOCKED: i32 = 507;
pub(crate) const ERR_BUSY: i32 = 513;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Persisted {
    desired_type: i32,
}

impl Default for Persisted {
    fn default() -> Self {
        Self {
            desired_type: PS_NOT_SET,
        }
    }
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

    fn scoped_path_in(dir: &Path, scope: &str) -> Option<PathBuf> {
        if !Self::is_valid_scope(scope) {
            return None;
        }
        Some(dir.join(format!("host-privacy-screen-{scope}.json")))
    }

    fn scoped_path(scope: &str) -> Option<PathBuf> {
        let dir = Self::base_dir()?;
        Self::scoped_path_in(&dir, scope)
    }

    fn read_from(path: &Path) -> Option<Self> {
        let loaded: Self = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())?;
        matches!(loaded.desired_type, PS_NOT_SET | PS_NORMAL | PS_ENHANCED).then_some(loaded)
    }

    fn load_sync(scope: &str) -> Self {
        Self::scoped_path(scope)
            .as_deref()
            .and_then(Self::read_from)
            .unwrap_or_default()
    }

    fn save_sync_in(self, dir: &Path, scope: &str) {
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
            ".host-privacy-{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        if std::fs::write(&tmp, bytes).is_ok() {
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    fn save_sync(self, scope: &str) {
        let Some(dir) = Self::base_dir() else {
            return;
        };
        self.save_sync_in(&dir, scope);
    }

    async fn load(scope: String) -> Self {
        tokio::task::spawn_blocking(move || Self::load_sync(&scope))
            .await
            .unwrap_or_default()
    }

    async fn save(self, scope: String) {
        let _ = tokio::task::spawn_blocking(move || self.save_sync(&scope)).await;
    }
}

#[cfg(not(windows))]
pub(crate) fn transfer_preferences(_to_service: bool) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(windows)]
pub(crate) fn transfer_preferences(to_service: bool) -> anyhow::Result<()> {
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
        let Some(rest) = text.strip_prefix("host-privacy-screen-") else {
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
            value.save_sync_in(&to, scope);
        }
    }
    Ok(())
}

struct TransitionState {
    native: Option<PrivacyNativeSession>,
    bitmaps: ScreensaverBitmaps,
    cached_primary: Option<(String, Arc<DecodedImage>)>,
    cached_vertical: Option<(String, Arc<DecodedImage>)>,
    screensaver_fetched: bool,
    closed: bool,
    auto_restored: bool,
}

impl Default for TransitionState {
    fn default() -> Self {
        Self {
            native: None,
            bitmaps: ScreensaverBitmaps::default(),
            cached_primary: None,
            cached_vertical: None,
            screensaver_fetched: false,
            closed: false,
            auto_restored: false,
        }
    }
}

struct Inner {
    current_type: AtomicI32,
    closed: AtomicBool,
    viewing_active: AtomicBool,
    is_assistance: bool,
    scope: String,
    cancel: CancellationToken,
    peer_private_screen_level: AtomicI32,
    cursor_capture: AtomicBool,
    screensaver_generation: AtomicU64,
    entitlements: Mutex<Option<EntitlementSnapshot>>,
    displays: Arc<displays::Session>,
    screens: Arc<tokio::sync::Mutex<super::peer::screens::Screens>>,
    report_target: super::peer::ReportTarget,
    report_sequence: Arc<AtomicI64>,
    host_client: Mutex<Option<HostClient>>,
    lease: Lease,
    runtime: tokio::runtime::Handle,
    /// Strict lock ordering: always acquire `transition` BEFORE `screens`.
    /// Never acquire `transition` while holding `screens`.
    transition: tokio::sync::Mutex<TransitionState>,
}

#[derive(Clone)]
pub(crate) struct PrivacyScreen(Arc<Inner>);

impl PrivacyScreen {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        is_assistance: bool,
        viewing_active: bool,
        peer_private_screen_level: i32,
        cursor_capture: bool,
        entitlements: Option<EntitlementSnapshot>,
        displays: Arc<displays::Session>,
        screens: Arc<tokio::sync::Mutex<super::peer::screens::Screens>>,
        report_target: super::peer::ReportTarget,
        report_sequence: Arc<AtomicI64>,
        lease: Lease,
        cancel: CancellationToken,
    ) -> Self {
        let scope = lease.display_scope().to_owned();
        let inner = Arc::new(Inner {
            current_type: AtomicI32::new(PS_NOT_SET),
            closed: AtomicBool::new(false),
            viewing_active: AtomicBool::new(viewing_active),
            is_assistance,
            scope,
            cancel,
            peer_private_screen_level: AtomicI32::new(peer_private_screen_level),
            cursor_capture: AtomicBool::new(cursor_capture),
            screensaver_generation: AtomicU64::new(0),
            entitlements: Mutex::new(entitlements),
            displays,
            screens,
            report_target,
            report_sequence,
            host_client: Mutex::new(None),
            lease,
            runtime: tokio::runtime::Handle::current(),
            transition: tokio::sync::Mutex::new(TransitionState::default()),
        });
        Self(inner)
    }

    pub(crate) fn bind_client(&self, client: HostClient) {
        *lock(&self.0.host_client) = Some(client);
    }

    pub(crate) fn current_type(&self) -> i32 {
        self.0.current_type.load(Ordering::Acquire)
    }

    pub(crate) fn set_peer_level(&self, level: i32) {
        self.0
            .peer_private_screen_level
            .store(level, Ordering::Release);
    }

    pub(crate) fn set_viewing_active(&self, active: bool) {
        self.0.viewing_active.store(active, Ordering::Release);
    }

    pub(crate) fn mark_closed(&self) {
        self.0.closed.store(true, Ordering::Release);
    }

    pub(crate) fn update_entitlements(&self, snapshot: Option<EntitlementSnapshot>) {
        let prev_allow_custom = self.custom_screensaver_allowed();
        *lock(&self.0.entitlements) = snapshot;
        let next_allow_custom = self.custom_screensaver_allowed();
        if prev_allow_custom != next_allow_custom {
            self.0.screensaver_generation.fetch_add(1, Ordering::AcqRel);
            let me = self.clone();
            self.0.runtime.spawn(async move {
                let should_refresh = {
                    let mut guard = me.0.transition.lock().await;
                    if guard.closed || me.0.closed.load(Ordering::Acquire) {
                        false
                    } else {
                        guard.screensaver_fetched = false;
                        matches!(me.current_type(), PS_NORMAL | PS_ENHANCED)
                    }
                };
                if should_refresh && let Err(error) = me.refresh_screensaver().await {
                    tracing::debug!(%error, "entitlement-triggered screensaver refresh failed");
                }
            });
        }
    }

    pub(crate) fn on_cursor_capture_changed(&self, cursor_capture: bool) {
        let previous = self.0.cursor_capture.swap(cursor_capture, Ordering::AcqRel);
        if previous == cursor_capture {
            return;
        }
        let me = self.clone();
        self.0.runtime.spawn(async move {
            let guard = me.0.transition.lock().await;
            if !guard.closed
                && !me.0.closed.load(Ordering::Acquire)
                && me.current_type() == PS_NORMAL
                && let Some(session) = guard.native.as_ref()
            {
                let hide = !me.0.cursor_capture.load(Ordering::Acquire);
                session.set_cursor_hidden(hide);
            }
        });
    }

    /// Weak-backed emergency exit callback for `access::Handle` so registration
    /// cannot create an `Arc` cycle that keeps `PrivacyScreen` alive past `Peer::drop`.
    pub(crate) fn emergency_callback_checked(
        &self,
    ) -> Arc<dyn Fn() -> bool + Send + Sync + 'static> {
        let weak = Arc::downgrade(&self.0);
        Arc::new(move || {
            let Some(inner) = weak.upgrade() else {
                return false;
            };
            let me = PrivacyScreen(inner);
            if me.current_type() == PS_NOT_SET && !me.0.displays.is_enhanced_privacy_active() {
                return false;
            }
            me.disable_and_lock();
            true
        })
    }

    /// Handles `RpcRequest` tag 7 (`PrivateScreenSettingRequest`).
    /// Returns `(error_code, req_privacy_type, cur_privacy_type)`.
    pub(crate) async fn handle_setting_request(
        &self,
        req_type: i32,
        source: &str,
    ) -> (i32, i32, i32) {
        let cur = self.current_type();
        if self.0.is_assistance && req_type != PS_NOT_SET {
            tracing::info!(
                req_type,
                source,
                "privacy screen blocked in assistance session"
            );
            return (ERR_ASSISTANCE_BLOCKED, req_type, cur);
        }
        if !matches!(req_type, PS_NOT_SET | PS_NORMAL | PS_ENHANCED) {
            return (ERR_DISPLAY_SWITCH_FAILED, req_type, cur);
        }
        if req_type != PS_NOT_SET
            && (self.0.closed.load(Ordering::Acquire)
                || !self.0.viewing_active.load(Ordering::Acquire)
                || !self.0.lease.requested())
        {
            return (ERR_NO_SESSION, req_type, cur);
        }
        let Ok(mut state) = self.0.transition.try_lock() else {
            tracing::debug!(
                req_type,
                source,
                "privacy screen transition already in progress"
            );
            return (ERR_BUSY, req_type, cur);
        };
        if state.closed || self.0.closed.load(Ordering::Acquire) {
            return (ERR_NO_SESSION, req_type, self.current_type());
        }
        if req_type != PS_NOT_SET
            && (!self.0.viewing_active.load(Ordering::Acquire) || !self.0.lease.requested())
        {
            return (ERR_NO_SESSION, req_type, self.current_type());
        }
        state.auto_restored = true;
        let (code, actual) = self
            .apply_locked(&mut state, req_type, true, false, true)
            .await;
        tracing::info!(
            req_type,
            cur_type = actual,
            error_code = code,
            source,
            "host privacy screen RPC processed"
        );
        (code, req_type, actual)
    }

    /// Handles `RpcRequest` tag 25 (`UpdateScreenSaverRequest`).
    pub(crate) async fn handle_update_screensaver(&self) -> i32 {
        if self.0.is_assistance {
            return ERR_ASSISTANCE_BLOCKED;
        }
        if self.0.closed.load(Ordering::Acquire) || !self.0.lease.requested() {
            return ERR_NO_SESSION;
        }
        match self.refresh_screensaver().await {
            Ok(()) => {
                tracing::info!("host privacy screensaver refreshed");
                ERR_OK
            }
            Err(error) => {
                tracing::warn!(%error, "host privacy screensaver refresh failed");
                -1
            }
        }
    }

    /// Auto-restores persisted privacy mode when non-assistance viewing becomes ready.
    pub(crate) async fn on_viewing_ready(&self) {
        if self.0.is_assistance || self.0.closed.load(Ordering::Acquire) {
            return;
        }
        let mut state = self.0.transition.lock().await;
        if state.closed
            || self.0.closed.load(Ordering::Acquire)
            || !self.0.viewing_active.load(Ordering::Acquire)
            || state.auto_restored
            || !self.0.lease.requested()
        {
            return;
        }
        state.auto_restored = true;
        let persisted = Persisted::load(self.0.scope.clone()).await.desired_type;
        if state.closed
            || self.0.closed.load(Ordering::Acquire)
            || !self.0.viewing_active.load(Ordering::Acquire)
            || !self.0.lease.requested()
            || persisted == PS_NOT_SET
        {
            return;
        }
        let peer_level = self.0.peer_private_screen_level.load(Ordering::Acquire);
        let enhanced_allowed = self.enhanced_entitlement_allowed();
        let Some(effective) = resolve_auto_restore_mode(persisted, peer_level, enhanced_allowed)
        else {
            tracing::info!(
                persisted,
                peer_level,
                "skipping persisted privacy screen auto-restore because controller does not support privacy screen"
            );
            return;
        };
        if persisted == PS_ENHANCED && effective == PS_NORMAL {
            tracing::info!(
                peer_level,
                enhanced_allowed,
                "degrading persisted enhanced privacy to normal while preserving setting on disk"
            );
        }
        let (code, actual) = self
            .apply_locked(&mut state, effective, false, true, true)
            .await;
        drop(state);
        if self.0.closed.load(Ordering::Acquire) {
            return;
        }
        tracing::info!(
            persisted,
            effective,
            actual,
            code,
            "host privacy screen auto-restore completed"
        );
        self.push_state_change(code, persisted, actual).await;
    }

    /// Disables privacy screen immediately (without modifying persisted setting),
    /// notifies the remote controller, and locks the local Windows workstation
    /// ONLY when privacy screen was actually active AND physical monitors exited cleanly.
    pub(crate) fn disable_and_lock(&self) {
        let me = self.clone();
        self.0.runtime.spawn(async move {
            let mut state = me.0.transition.lock().await;
            let was_active =
                me.current_type() != PS_NOT_SET || me.0.displays.is_enhanced_privacy_active();
            if !was_active {
                return;
            }
            let (code, actual) = me
                .apply_locked(&mut state, PS_NOT_SET, false, false, true)
                .await;
            drop(state);
            me.push_state_change(code, PS_NOT_SET, actual).await;
            if actual == PS_NOT_SET {
                tracing::info!("host privacy screen exited locally; locking workstation");
                tokio::task::spawn_blocking(native::lock_workstation);
            } else {
                tracing::error!(
                    code,
                    actual,
                    "refusing to lock workstation because enhanced privacy physical monitors could not be restored"
                );
            }
        });
    }

    /// Called on `QUIT_CAPTURE (21)` when viewing stops on a shared peer.
    pub(crate) async fn on_capture_quit(&self) {
        self.0.viewing_active.store(false, Ordering::Release);
        let mut state = self.0.transition.lock().await;
        state.auto_restored = false;
        if self.current_type() != PS_NOT_SET || self.0.displays.is_enhanced_privacy_active() {
            let _ = self
                .apply_locked(&mut state, PS_NOT_SET, false, false, false)
                .await;
        }
    }

    /// Clean async teardown when the host peer closes or drops.
    pub(crate) async fn close(&self) {
        self.0.closed.store(true, Ordering::Release);
        self.0.viewing_active.store(false, Ordering::Release);
        let mut state = self.0.transition.lock().await;
        if state.closed {
            return;
        }
        state.closed = true;
        if self.current_type() != PS_NOT_SET || self.0.displays.is_enhanced_privacy_active() {
            let _ = self
                .apply_locked(&mut state, PS_NOT_SET, false, false, false)
                .await;
        } else {
            state.native.take();
        }
    }

    fn enhanced_entitlement_allowed(&self) -> bool {
        let guard = lock(&self.0.entitlements);
        guard
            .as_ref()
            .is_none_or(|snap| snap.allows("privacy_enhanced", None))
    }

    fn custom_screensaver_allowed(&self) -> bool {
        let guard = lock(&self.0.entitlements);
        let Some(snap) = guard.as_ref() else {
            return true;
        };
        let Some(period) = snap.current("screensaver") else {
            return true;
        };
        period
            .limit
            .get("allow_custom")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    fn emergency_callback(&self) -> Arc<dyn Fn() + Send + Sync + 'static> {
        let weak = Arc::downgrade(&self.0);
        Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                PrivacyScreen(inner).disable_and_lock();
            }
        })
    }

    async fn apply_locked(
        &self,
        state: &mut TransitionState,
        target_type: i32,
        persist: bool,
        is_auto_restore: bool,
        resume_capture: bool,
    ) -> (i32, i32) {
        let cur = self.current_type();
        if (state.closed || self.0.closed.load(Ordering::Acquire)) && target_type != PS_NOT_SET {
            return (ERR_NO_SESSION, PS_NOT_SET);
        }
        if target_type == cur
            && !(target_type == PS_NOT_SET && self.0.displays.is_enhanced_privacy_active())
        {
            if persist {
                Persisted {
                    desired_type: target_type,
                }
                .save(self.0.scope.clone())
                .await;
            }
            return (ERR_OK, cur);
        }

        match target_type {
            PS_NOT_SET => {
                state.native.take();
                if cur == PS_ENHANCED || self.0.displays.is_enhanced_privacy_active() {
                    let exit_res = self
                        .0
                        .screens
                        .lock()
                        .await
                        .exit_enhanced_privacy(resume_capture)
                        .await;
                    if let Err(error) = exit_res {
                        tracing::error!(%error, "failed to restore physical displays on privacy exit");
                        if self.0.displays.is_enhanced_privacy_active() {
                            if !state.closed && !self.0.closed.load(Ordering::Acquire) {
                                if let Ok(session) = PrivacyNativeSession::start_hotkey_only(
                                    self.emergency_callback(),
                                ) {
                                    state.native = Some(session);
                                }
                            }
                            self.0.current_type.store(PS_ENHANCED, Ordering::Release);
                            self.0.lease.privacy_mode(PS_ENHANCED);
                            return (ERR_DISPLAY_SWITCH_FAILED, PS_ENHANCED);
                        }
                    }
                }
                self.0.current_type.store(PS_NOT_SET, Ordering::Release);
                self.0.lease.privacy_mode(PS_NOT_SET);
                if persist {
                    Persisted {
                        desired_type: PS_NOT_SET,
                    }
                    .save(self.0.scope.clone())
                    .await;
                }
                (ERR_OK, PS_NOT_SET)
            }
            PS_NORMAL => {
                if !native::check_os_support() {
                    return (ERR_OS_UNSUPPORTED, cur);
                }
                if !native::has_ui_access() {
                    tracing::warn!("normal privacy screen denied: process lacks TokenUIAccess");
                    return (ERR_NO_UI_ACCESS, cur);
                }
                if !crate::features::host::clipboard::agent::desktop_available() {
                    tracing::warn!(
                        "normal privacy screen denied: WinSta0\\Default desktop is not active"
                    );
                    return (ERR_NO_SESSION, cur);
                }
                if cur == PS_ENHANCED || self.0.displays.is_enhanced_privacy_active() {
                    state.native.take();
                    let exit_res = self
                        .0
                        .screens
                        .lock()
                        .await
                        .exit_enhanced_privacy(true)
                        .await;
                    if let Err(error) = exit_res {
                        tracing::warn!(%error, "exiting enhanced privacy before entering normal privacy failed");
                        if self.0.displays.is_enhanced_privacy_active() {
                            if let Ok(session) =
                                PrivacyNativeSession::start_hotkey_only(self.emergency_callback())
                            {
                                state.native = Some(session);
                            }
                            self.0.current_type.store(PS_ENHANCED, Ordering::Release);
                            self.0.lease.privacy_mode(PS_ENHANCED);
                            return (ERR_DISPLAY_SWITCH_FAILED, PS_ENHANCED);
                        }
                        self.0.current_type.store(PS_NOT_SET, Ordering::Release);
                        self.0.lease.privacy_mode(PS_NOT_SET);
                        return (ERR_DISPLAY_SWITCH_FAILED, PS_NOT_SET);
                    }
                    self.0.current_type.store(PS_NOT_SET, Ordering::Release);
                    self.0.lease.privacy_mode(PS_NOT_SET);
                    if state.closed || self.0.closed.load(Ordering::Acquire) {
                        return (ERR_NO_SESSION, PS_NOT_SET);
                    }
                }
                let hide_cursor = !self.0.cursor_capture.load(Ordering::Acquire);
                match PrivacyNativeSession::start_overlay(
                    state.bitmaps.clone(),
                    hide_cursor,
                    self.emergency_callback(),
                ) {
                    Ok(session) => {
                        state.native = Some(session);
                        self.0.current_type.store(PS_NORMAL, Ordering::Release);
                        self.0.lease.privacy_mode(PS_NORMAL);
                        if persist {
                            Persisted {
                                desired_type: PS_NORMAL,
                            }
                            .save(self.0.scope.clone())
                            .await;
                        }
                        if !state.screensaver_fetched {
                            let me = self.clone();
                            self.0.runtime.spawn(async move {
                                if let Err(error) = me.refresh_screensaver().await {
                                    tracing::debug!(%error, "background screensaver fetch failed; keeping black screen");
                                }
                            });
                        }
                        (ERR_OK, PS_NORMAL)
                    }
                    Err(error) => {
                        tracing::error!(%error, "failed to create privacy screen overlay");
                        self.0.current_type.store(PS_NOT_SET, Ordering::Release);
                        self.0.lease.privacy_mode(PS_NOT_SET);
                        (ERR_OS_UNSUPPORTED, PS_NOT_SET)
                    }
                }
            }
            PS_ENHANCED => {
                if !self.enhanced_entitlement_allowed() {
                    tracing::warn!("enhanced privacy screen denied by account entitlement");
                    if is_auto_restore {
                        return Box::pin(self.apply_locked(state, PS_NORMAL, false, false, true))
                            .await;
                    }
                    return (ERR_ENTITLEMENT_DENIED, cur);
                }
                if native::is_rdp_session() {
                    tracing::warn!("enhanced privacy screen blocked in RDP session");
                    if is_auto_restore {
                        return Box::pin(self.apply_locked(state, PS_NORMAL, false, false, true))
                            .await;
                    }
                    return (ERR_RDP_BLOCKED, cur);
                }
                let was_normal = cur == PS_NORMAL;
                // Keep Normal overlay alive while switching to Enhanced Privacy so the local
                // desktop never flashes in plaintext during virtual-monitor creation & CCD apply.
                let enter_res = self
                    .0
                    .screens
                    .lock()
                    .await
                    .enter_enhanced_privacy(state.bitmaps.clone())
                    .await;
                if let Err(error) = enter_res {
                    tracing::warn!(%error, "enhanced privacy screen display switch failed");
                    if state.closed || self.0.closed.load(Ordering::Acquire) {
                        state.native.take();
                        if self.0.displays.is_enhanced_privacy_active() {
                            let _ = self
                                .0
                                .screens
                                .lock()
                                .await
                                .exit_enhanced_privacy(false)
                                .await;
                        }
                        self.0.current_type.store(PS_NOT_SET, Ordering::Release);
                        self.0.lease.privacy_mode(PS_NOT_SET);
                        return (ERR_NO_SESSION, PS_NOT_SET);
                    }
                    if self.0.displays.is_enhanced_privacy_active() {
                        // Rollback inside enter_enhanced_privacy failed and physical monitors are OFF.
                        state.native.take();
                        if let Ok(session) =
                            PrivacyNativeSession::start_hotkey_only(self.emergency_callback())
                        {
                            state.native = Some(session);
                        }
                        self.0.current_type.store(PS_ENHANCED, Ordering::Release);
                        self.0.lease.privacy_mode(PS_ENHANCED);
                        return (ERR_DISPLAY_SWITCH_FAILED, PS_ENHANCED);
                    }
                    if was_normal {
                        // Existing Normal overlay is still intact; no plaintext exposure.
                        return (ERR_DISPLAY_SWITCH_FAILED, PS_NORMAL);
                    }
                    if is_auto_restore {
                        return Box::pin(self.apply_locked(state, PS_NORMAL, false, false, true))
                            .await;
                    }
                    return (ERR_DISPLAY_SWITCH_FAILED, cur);
                }
                if state.closed || self.0.closed.load(Ordering::Acquire) {
                    state.native.take();
                    let _ = self
                        .0
                        .screens
                        .lock()
                        .await
                        .exit_enhanced_privacy(false)
                        .await;
                    self.0.current_type.store(PS_NOT_SET, Ordering::Release);
                    self.0.lease.privacy_mode(PS_NOT_SET);
                    return (ERR_NO_SESSION, PS_NOT_SET);
                }
                // Physical monitors are now OFF; swap out any Normal overlay for hotkey-only.
                state.native.take();
                match PrivacyNativeSession::start_hotkey_only(self.emergency_callback()) {
                    Ok(session) => {
                        state.native = Some(session);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "enhanced privacy emergency hotkey listener unavailable");
                    }
                }
                self.0.current_type.store(PS_ENHANCED, Ordering::Release);
                self.0.lease.privacy_mode(PS_ENHANCED);
                if persist {
                    Persisted {
                        desired_type: PS_ENHANCED,
                    }
                    .save(self.0.scope.clone())
                    .await;
                }
                if !state.screensaver_fetched {
                    let me = self.clone();
                    self.0.runtime.spawn(async move {
                        if let Err(error) = me.refresh_screensaver().await {
                            tracing::debug!(%error, "background screensaver fetch failed for enhanced privacy");
                        }
                    });
                }
                (ERR_OK, PS_ENHANCED)
            }
            _ => (ERR_DISPLAY_SWITCH_FAILED, cur),
        }
    }

    async fn refresh_screensaver(&self) -> anyhow::Result<()> {
        if self.0.closed.load(Ordering::Acquire) || self.0.cancel.is_cancelled() {
            anyhow::bail!("会话已关闭");
        }
        let generation = self
            .0
            .screensaver_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let allow_custom = self.custom_screensaver_allowed();
        let client = lock(&self.0.host_client)
            .clone()
            .ok_or_else(|| anyhow::anyhow!("主控账号客户端不可用"))?;
        let detail: ScreensaverDetail = tokio::select! {
            biased;
            _ = self.0.cancel.cancelled() => anyhow::bail!("会话已关闭"),
            res = client.screensaver_detail() => res?,
        };
        let (primary_url, vertical_url) = detail.resolved_urls(allow_custom);

        let (cached_primary, cached_vertical) = {
            let guard = self.0.transition.lock().await;
            if guard.closed || self.0.closed.load(Ordering::Acquire) {
                return Ok(());
            }
            (guard.cached_primary.clone(), guard.cached_vertical.clone())
        };

        let primary_img = tokio::select! {
            biased;
            _ = self.0.cancel.cancelled() => anyhow::bail!("会话已关闭"),
            res = resolve_image(primary_url, cached_primary) => res?,
        };
        let vertical_img = tokio::select! {
            biased;
            _ = self.0.cancel.cancelled() => anyhow::bail!("会话已关闭"),
            res = resolve_image(vertical_url, cached_vertical) => res?,
        };

        let mut guard = self.0.transition.lock().await;
        if guard.closed
            || self.0.closed.load(Ordering::Acquire)
            || self.0.screensaver_generation.load(Ordering::Acquire) != generation
            || self.custom_screensaver_allowed() != allow_custom
        {
            return Ok(());
        }
        guard.screensaver_fetched = true;
        guard.cached_primary = primary_img.clone();
        guard.cached_vertical = vertical_img.clone();
        guard.bitmaps = ScreensaverBitmaps {
            primary: primary_img.map(|(_, img)| img),
            vertical: vertical_img.map(|(_, img)| img),
        };
        if self.current_type() == PS_NORMAL
            && let Some(session) = guard.native.as_ref()
        {
            session.update_bitmaps(guard.bitmaps.clone());
        } else if self.current_type() == PS_ENHANCED {
            self.0
                .displays
                .update_privacy_bitmaps(guard.bitmaps.clone());
        }
        Ok(())
    }

    async fn push_state_change(&self, error_code: i32, req_type: i32, cur_type: i32) {
        let channel = self
            .0
            .report_target
            .borrow()
            .text
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        let Some(channel) = channel else {
            return;
        };
        let raw = crate::features::stream_control::publisher::private_screen_state(
            error_code, req_type, cur_type,
        );
        let seq = self.0.report_sequence.fetch_add(1, Ordering::Relaxed);
        if let Ok(stamped) = crate::features::stream_control::publisher::stamp_report(&raw, seq) {
            let _ = channel.send_text_bytes(&bytes::Bytes::from(stamped)).await;
        }
    }
}

fn resolve_auto_restore_mode(
    persisted: i32,
    peer_level: i32,
    enhanced_allowed: bool,
) -> Option<i32> {
    if persisted == PS_NOT_SET || peer_level < 1 {
        return None;
    }
    if persisted == PS_ENHANCED && (peer_level < 2 || !enhanced_allowed) {
        Some(PS_NORMAL)
    } else {
        Some(persisted)
    }
}

async fn resolve_image(
    url: Option<String>,
    cached: Option<(String, Arc<DecodedImage>)>,
) -> anyhow::Result<Option<(String, Arc<DecodedImage>)>> {
    let Some(url) = url else {
        return Ok(None);
    };
    if let Some((cached_url, img)) = cached
        && cached_url == url
    {
        return Ok(Some((cached_url, img)));
    }
    let bytes = download_screensaver_image(&url).await?;
    let decoded = tokio::task::spawn_blocking(move || decode_screensaver_image(&bytes))
        .await
        .map_err(|_| anyhow::anyhow!("屏保图片解码任务中断"))??;
    Ok(Some((url, Arc::new(decoded))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_restore_skips_legacy_controller_without_privacy_support() {
        assert_eq!(resolve_auto_restore_mode(PS_NORMAL, 0, true), None);
        assert_eq!(resolve_auto_restore_mode(PS_ENHANCED, 0, true), None);
        assert_eq!(resolve_auto_restore_mode(PS_NOT_SET, 2, true), None);
    }

    #[test]
    fn auto_restore_respects_peer_level_and_entitlement() {
        assert_eq!(
            resolve_auto_restore_mode(PS_NORMAL, 1, false),
            Some(PS_NORMAL)
        );
        assert_eq!(
            resolve_auto_restore_mode(PS_ENHANCED, 1, true),
            Some(PS_NORMAL)
        );
        assert_eq!(
            resolve_auto_restore_mode(PS_ENHANCED, 2, false),
            Some(PS_NORMAL)
        );
        assert_eq!(
            resolve_auto_restore_mode(PS_ENHANCED, 2, true),
            Some(PS_ENHANCED)
        );
    }
}
