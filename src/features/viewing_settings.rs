//! Per-account, per-publisher viewing choices; never remote physical modes.
//! Persisted as one local JSON file per account (`devices/<account_hash>.json`)
//! rather than scattering non-secret preferences across Windows Credential Manager.
use anyhow::{Context, Result, bail};
use crate::platform::credentials::{self, Error};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

use crate::features::stream_control::{
    LoadedStreamControl, MAX_CUSTOM_BITRATE_MBPS, SavedStreamControl, StreamControlHandle,
    StreamControlSettings, ViewingPreferenceUpdate,
};

const MAX_ACCOUNT_FILE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum PerformancePanelMode {
    #[serde(alias = "Hidden", alias = "Alerts")]
    Compact,
    Detailed,
}

/// Explicit user choices. Runtime readiness, held input and clipboard contents
/// must never be serialized here or written back by session cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct DevicePreferences {
    pub display_aspect: crate::media::geometry::DisplayAspect,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<crate::media::CodecPreference>,
    pub clipboard_sync: bool,
    pub clipboard_files: bool,
    pub control_enabled: bool,
    pub mouse_mode: crate::features::remote_input::MouseMode,
    pub intercept_shortcuts: bool,
    pub mouse_throttle: bool,
    pub mouse_throttle_rate: crate::features::remote_input::MouseThrottleRate,
    pub performance_mode: PerformancePanelMode,
    #[serde(skip_serializing_if = "is_true")]
    pub performance_always_visible: bool,
}
fn is_true(value: &bool) -> bool {
    *value
}
impl Default for DevicePreferences {
    fn default() -> Self {
        Self {
            display_aspect: Default::default(),
            codec: None,
            clipboard_sync: false,
            clipboard_files: true,
            control_enabled: false,
            mouse_mode: crate::features::remote_input::MouseMode::Smart,
            intercept_shortcuts: true,
            mouse_throttle: false,
            mouse_throttle_rate: Default::default(),
            performance_mode: PerformancePanelMode::Compact,
            performance_always_visible: true,
        }
    }
}
impl DevicePreferences {
    fn validate(self) -> Result<Self> {
        anyhow::ensure!(
            !self.codec.is_some_and(|codec| codec.restricted()),
            "设备首选不能包含全局格式限制"
        );
        anyhow::ensure!(
            self.mouse_mode != crate::features::remote_input::MouseMode::View,
            "已保存的鼠标模式无效"
        );
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct ViewingRecord {
    settings: Option<StreamControlSettings>,
    #[serde(default = "crate::features::stream_control::default_auto_quality")]
    auto_frame_quality: i32,
}

impl ViewingRecord {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.settings.is_none_or(|settings| {
                (1..=MAX_CUSTOM_BITRATE_MBPS).contains(&settings.custom_bitrate_mbps)
            }) && (1..=6).contains(&self.auto_frame_quality),
            "已保存的画面设置数值无效，请重新应用画质设置"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct DeviceEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    viewing: Option<ViewingRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio: Option<crate::media::audio::AudioSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    microphone: Option<crate::media::audio::encoder::Quality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preferences: Option<DevicePreferences>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AccountDevicesFile {
    schema: u8,
    #[serde(default)]
    devices: BTreeMap<String, DeviceEntry>,
}

impl Default for AccountDevicesFile {
    fn default() -> Self {
        Self {
            schema: 1,
            devices: BTreeMap::new(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct LegacyViewingRecord {
    schema: u8,
    settings: Option<StreamControlSettings>,
    #[serde(default = "crate::features::stream_control::default_auto_quality")]
    auto_frame_quality: i32,
}

#[derive(Serialize, Deserialize)]
struct LegacyAudioRecord {
    schema: u8,
    settings: crate::media::audio::AudioSettings,
}

#[derive(Serialize, Deserialize)]
struct LegacyDeviceRecord {
    schema: u8,
    preferences: DevicePreferences,
}

fn process_device_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct DeviceSettingsGuard {
    _named: crate::storage::NamedLock,
    _local: std::sync::MutexGuard<'static, ()>,
}

fn lock_device_settings() -> Result<DeviceSettingsGuard> {
    let local = process_device_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let named = crate::storage::lock_named(
        windows::core::w!("Local\\OpenUUYC.DeviceSettings"),
        3_000,
        "其他窗口正在保存设备偏好，请稍后重试",
    )?;
    Ok(DeviceSettingsGuard {
        _named: named,
        _local: local,
    })
}

fn read_account_file(path: &Path) -> Result<AccountDevicesFile> {
    let Some(bytes) = crate::storage::read_bounded(path, MAX_ACCOUNT_FILE_BYTES)? else {
        return Ok(AccountDevicesFile::default());
    };
    let doc: AccountDevicesFile =
        serde_json::from_slice(&bytes).context("读取设备偏好文件失败")?;
    anyhow::ensure!(doc.schema == 1, "设备偏好文件版本不受支持");
    Ok(doc)
}

fn write_account_file(path: &Path, doc: &AccountDevicesFile) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(doc)?;
    crate::storage::atomic_write(path, &bytes).context("保存设备偏好文件失败")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacyCredentialKind {
    Viewing,
    Audio,
    Microphone,
    DevicePreferences,
}

fn parse_legacy_target(target: &str) -> Option<(&str, LegacyCredentialKind, &str)> {
    let (publisher_id, tail) = target.rsplit_once(".com.openuuyc.")?;
    let (prefix, account_hash) = tail.split_once('.')?;
    let kind = match prefix {
        "viewing" => LegacyCredentialKind::Viewing,
        "audio" => LegacyCredentialKind::Audio,
        "microphone" => LegacyCredentialKind::Microphone,
        "device-preferences" => LegacyCredentialKind::DevicePreferences,
        _ => return None,
    };
    if account_hash.len() != 64
        || !account_hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || crate::account::api::validate_device_id(publisher_id).is_err()
    {
        return None;
    }
    Some((publisher_id, kind, account_hash))
}

/// One-time migration of all legacy non-secret device preference entries out of
/// Windows Credential Manager into `%LOCALAPPDATA%\OpenUUYC\devices\<hash>.json`.
pub(crate) fn migrate_all_legacy_credentials() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if cfg!(test) || DONE.load(Ordering::Acquire) {
        return;
    }
    let Ok(_guard) = lock_device_settings() else {
        return;
    };
    if DONE.load(Ordering::Acquire) {
        return;
    }
    let Ok(targets) =
        credentials::enumerate_matching_targets(|name| parse_legacy_target(name).is_some())
    else {
        return;
    };
    if targets.is_empty() {
        DONE.store(true, Ordering::Release);
        return;
    }
    let Ok(devices_dir) = crate::storage::devices_dir() else {
        return;
    };

    let mut by_account: BTreeMap<String, Vec<(String, String, LegacyCredentialKind)>> =
        BTreeMap::new();
    for target in targets {
        if let Some((publisher_id, kind, account_hash)) = parse_legacy_target(&target) {
            by_account.entry(account_hash.to_owned()).or_default().push((
                target.clone(),
                publisher_id.to_owned(),
                kind,
            ));
        }
    }

    let mut migrated_count = 0usize;
    let mut all_ok = true;
    for (account_hash, items) in by_account {
        let path = devices_dir.join(format!("{account_hash}.json"));
        let Ok(mut doc) = read_account_file(&path) else {
            all_ok = false;
            continue;
        };
        let mut dirty = false;
        let mut delete_after_save = Vec::new();

        for (target, publisher_id, kind) in items {
            let bytes = match credentials::read_target(&target) {
                Ok(bytes) => bytes,
                Err(Error::NoEntry) => continue,
                Err(_) => {
                    all_ok = false;
                    continue;
                }
            };
            let entry = doc.devices.entry(publisher_id).or_default();
            let accepted = match kind {
                LegacyCredentialKind::Viewing => {
                    if entry.viewing.is_some() {
                        true
                    } else if let Ok(record) = serde_json::from_slice::<LegacyViewingRecord>(&bytes)
                        && record.schema == 1
                    {
                        let view = ViewingRecord {
                            settings: record.settings,
                            auto_frame_quality: record.auto_frame_quality,
                        };
                        if view.validate().is_ok() {
                            entry.viewing = Some(view);
                            dirty = true;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                LegacyCredentialKind::Audio => {
                    if entry.audio.is_some() {
                        true
                    } else if let Ok(record) = serde_json::from_slice::<LegacyAudioRecord>(&bytes)
                        && record.schema == 1
                        && record.settings.volume <= crate::media::audio::MAX_VOLUME
                    {
                        entry.audio = Some(record.settings);
                        dirty = true;
                        true
                    } else {
                        false
                    }
                }
                LegacyCredentialKind::Microphone => {
                    if entry.microphone.is_some() {
                        true
                    } else if let Ok(quality) =
                        serde_json::from_slice::<crate::media::audio::encoder::Quality>(&bytes)
                        && let Ok(restored) = quality.restore()
                    {
                        entry.microphone = Some(restored);
                        dirty = true;
                        true
                    } else {
                        false
                    }
                }
                LegacyCredentialKind::DevicePreferences => {
                    if entry.preferences.is_some() {
                        true
                    } else if let Ok(saved) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                        let temporary = matches!(
                            saved["preferences"]["performance_mode"].as_str(),
                            Some("Hidden" | "Alerts")
                        );
                        if let Ok(mut record) = serde_json::from_value::<LegacyDeviceRecord>(saved)
                            && record.schema == 1
                        {
                            if temporary {
                                record.preferences.performance_always_visible = false;
                            }
                            if let Ok(valid) = record.preferences.validate() {
                                entry.preferences = Some(valid);
                                dirty = true;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
            };
            if accepted {
                delete_after_save.push(target);
            }
        }

        // Remove empty placeholder entries created if every legacy item was invalid.
        doc.devices.retain(|_, e| {
            e.viewing.is_some()
                || e.audio.is_some()
                || e.microphone.is_some()
                || e.preferences.is_some()
        });

        if dirty {
            if let Err(error) = write_account_file(&path, &doc) {
                tracing::warn!(%error, "failed to save migrated device preferences");
                all_ok = false;
                continue;
            }
        }
        for target in delete_after_save {
            match credentials::delete_target(&target) {
                Ok(()) | Err(Error::NoEntry) => migrated_count += 1,
                Err(error) => {
                    tracing::debug!(?error, "failed to delete migrated legacy credential");
                    all_ok = false;
                }
            }
        }
    }

    if migrated_count > 0 {
        tracing::info!(
            migrated_count,
            "migrated legacy device viewing preferences from Windows Credential Manager"
        );
    }
    if all_ok {
        DONE.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
pub(crate) struct ViewingSettingsStore {
    publisher_id: String,
    path: PathBuf,
}

impl ViewingSettingsStore {
    pub(crate) fn new(user_id: &str, publisher_id: &str) -> Result<Self> {
        crate::account::api::validate_device_id(publisher_id)?;
        if user_id.is_empty() {
            bail!("无法确定画面设置所属账号");
        }
        let account_hash = format!("{:x}", Sha256::digest(user_id.as_bytes()));
        let path = crate::storage::devices_dir()?.join(format!("{account_hash}.json"));
        Ok(Self {
            publisher_id: publisher_id.to_owned(),
            path,
        })
    }

    fn load_entry_sync(&self) -> Result<Option<DeviceEntry>> {
        migrate_all_legacy_credentials();
        let _guard = lock_device_settings()?;
        let doc = read_account_file(&self.path)?;
        Ok(doc.devices.get(&self.publisher_id).cloned())
    }

    fn update_entry_sync(&self, edit: impl FnOnce(&mut DeviceEntry) -> Result<()>) -> Result<()> {
        migrate_all_legacy_credentials();
        let _guard = lock_device_settings()?;
        let mut doc = read_account_file(&self.path)?;
        let entry = doc.devices.entry(self.publisher_id.clone()).or_default();
        edit(entry)?;
        write_account_file(&self.path, &doc)
    }

    pub(crate) async fn load(&self) -> Result<Option<LoadedStreamControl>> {
        let store = self.clone();
        crate::spawn_blocking_erased(move || {
            let Some(record) = store.load_entry_sync()?.and_then(|e| e.viewing) else {
                return Ok(None);
            };
            record.validate()?;
            Ok(Some(LoadedStreamControl {
                settings: record.settings,
                auto_frame_quality: record.auto_frame_quality,
            }))
        })
        .await
        .context("画面设置读取任务中断")?
    }

    async fn save(&self, saved: SavedStreamControl) -> Result<()> {
        let store = self.clone();
        crate::spawn_blocking_erased(move || {
            let record = ViewingRecord {
                settings: Some(saved.settings),
                auto_frame_quality: saved.auto_frame_quality,
            };
            record.validate()?;
            store.update_entry_sync(|entry| {
                entry.viewing = Some(record);
                Ok(())
            })
        })
        .await
        .context("画面设置保存任务中断")?
    }

    pub(crate) async fn load_audio(&self) -> Result<Option<crate::media::audio::AudioSettings>> {
        let store = self.clone();
        crate::spawn_blocking_erased(move || {
            let Some(settings) = store.load_entry_sync()?.and_then(|e| e.audio) else {
                return Ok(None);
            };
            if settings.volume > crate::media::audio::MAX_VOLUME {
                bail!("已保存的音量设置无效");
            }
            Ok(Some(settings))
        })
        .await
        .context("音量设置读取任务中断")?
    }

    async fn save_audio(&self, settings: crate::media::audio::AudioSettings) -> Result<()> {
        let store = self.clone();
        crate::spawn_blocking_erased(move || {
            anyhow::ensure!(
                settings.volume <= crate::media::audio::MAX_VOLUME,
                "音量设置数值无效"
            );
            store.update_entry_sync(|entry| {
                entry.audio = Some(settings);
                Ok(())
            })
        })
        .await
        .context("音量设置保存任务中断")?
    }

    pub(crate) async fn load_microphone(&self) -> Result<crate::media::audio::encoder::Quality> {
        let store = self.clone();
        crate::spawn_blocking_erased(move || {
            let Some(quality) = store.load_entry_sync()?.and_then(|e| e.microphone) else {
                return Ok(Default::default());
            };
            quality.restore()
        })
        .await
        .context("麦克风设置读取任务中断")?
    }

    async fn save_microphone(&self, quality: crate::media::audio::encoder::Quality) -> Result<()> {
        quality.validate()?;
        let store = self.clone();
        crate::spawn_blocking_erased(move || {
            store.update_entry_sync(|entry| {
                entry.microphone = Some(quality);
                Ok(())
            })
        })
        .await
        .context("麦克风设置保存任务中断")?
    }

    pub(crate) async fn load_device(&self) -> Result<DevicePreferences> {
        let store = self.clone();
        crate::spawn_blocking_erased(move || -> Result<DevicePreferences> {
            let Some(prefs) = store.load_entry_sync()?.and_then(|e| e.preferences) else {
                return Ok(DevicePreferences::default());
            };
            prefs.validate()
        })
        .await
        .context("设备偏好读取任务中断")
        .and_then(|r| r)
    }

    pub(crate) async fn restore_device(&self, handle: &StreamControlHandle) {
        // A shared session or an in-memory room replacement already owns newer
        // intent; a stale disk read must not overwrite it.
        if handle.device_preferences_loaded() {
            return;
        }
        let result = self.load_device().await;
        match result {
            Ok(preferences) => handle.restore_device_preferences(preferences),
            Err(error) => handle.set_device_persistence_error(Some(error.to_string())),
        }
    }

    async fn save_device(&self, preferences: DevicePreferences) -> Result<()> {
        let store = self.clone();
        crate::spawn_blocking_erased(move || -> Result<()> {
            let preferences = preferences.validate()?;
            store.update_entry_sync(|entry| {
                entry.preferences = Some(preferences);
                Ok(())
            })
        })
        .await
        .context("设备偏好写入任务中断")?
    }

    pub(crate) fn bind_local_preferences(self, handle: StreamControlHandle) -> PreferenceWriter {
        // Subscribe after restoring startup settings, so --mute and defaults
        // do not silently overwrite saved user choices.
        let mut updates = handle.audio().preference_updates();
        let mut microphone = handle.microphone().quality_updates();
        let mut device = handle.device_preference_updates();
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let task = crate::spawn_boxed(async move {
            loop {
                let mut changed = tokio::select! {
                    _ = cancelled.cancelled() => 0u8,
                    changed = updates.changed() => if changed.is_ok(){1}else{0},
                    changed = microphone.changed() => if changed.is_ok(){2}else{0},
                    changed = device.changed() => if changed.is_ok(){4}else{0},
                };
                if changed != 0 {
                    tokio::select! { _=cancelled.cancelled()=>{}, _=tokio::time::sleep(std::time::Duration::from_millis(250))=>{} }
                }
                if updates.has_changed().unwrap_or(false) {
                    changed |= 1;
                }
                if microphone.has_changed().unwrap_or(false) {
                    changed |= 2;
                }
                if device.has_changed().unwrap_or(false) {
                    changed |= 4;
                }
                let mut error = None;
                if changed & 1 != 0 {
                    let settings = *updates.borrow_and_update();
                    if let Some(settings) = settings {
                        error = self.save_audio(settings).await.err().map(|e| e.to_string());
                        if error.is_none() {
                            tracing::debug!(?settings, "saved audio settings for this device");
                        }
                    }
                }
                if changed & 2 != 0 {
                    let quality = *microphone.borrow_and_update();
                    if let Some(quality) = quality {
                        error = self
                            .save_microphone(quality)
                            .await
                            .err()
                            .map(|e| e.to_string())
                            .or(error);
                    }
                }
                if changed & 3 != 0 {
                    handle.set_audio_persistence_error(error);
                }
                if changed & 4 != 0 {
                    let preferences = *device.borrow_and_update();
                    if let Some(preferences) = preferences {
                        let error = self
                            .save_device(preferences)
                            .await
                            .err()
                            .map(|e| e.to_string());
                        handle.set_device_persistence_error(error);
                    }
                }
                if (cancelled.is_cancelled() || changed == 0)
                    && !updates.has_changed().unwrap_or(false)
                    && !microphone.has_changed().unwrap_or(false)
                    && !device.has_changed().unwrap_or(false)
                {
                    break;
                }
            }
        });
        PreferenceWriter {
            stop,
            task: Some(task),
        }
    }

    pub(crate) fn bind(self, handle: StreamControlHandle) -> PreferenceWriter {
        let mut updates = handle.preference_updates();
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let task = crate::spawn_boxed(async move {
            loop {
                let changed = tokio::select! {
                    _ = cancelled.cancelled() => false,
                    changed = updates.changed() => changed.is_ok(),
                };
                if changed || updates.has_changed().unwrap_or(false) {
                    let settings = *updates.borrow_and_update();
                    if let Some(settings) = settings {
                        let result = match settings {
                            ViewingPreferenceUpdate::Settings(saved) => self.save(saved).await,
                            ViewingPreferenceUpdate::AutoQuality(quality) => {
                                self.save_auto_quality(quality).await
                            }
                        };
                        let error = result.err().map(|e| e.to_string());
                        if error.is_none() {
                            tracing::info!(?settings, "saved viewing settings for this device");
                        }
                        handle.set_persistence_error(error);
                    }
                }
                if (cancelled.is_cancelled() || !changed)
                    && !updates.has_changed().unwrap_or(false)
                {
                    break;
                }
            }
        });
        PreferenceWriter {
            stop,
            task: Some(task),
        }
    }

    async fn save_auto_quality(&self, quality: i32) -> Result<()> {
        let store = self.clone();
        crate::spawn_blocking_erased(move || {
            anyhow::ensure!((1..=6).contains(&quality), "自动画质状态无效");
            store.update_entry_sync(|entry| {
                let mut record = entry.viewing.unwrap_or(ViewingRecord {
                    settings: None,
                    auto_frame_quality: quality,
                });
                record.auto_frame_quality = quality;
                entry.viewing = Some(record);
                Ok(())
            })
        })
        .await
        .context("自动画质写入任务中断")?
    }
}

pub(crate) struct PreferenceWriter {
    stop: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}
impl PreferenceWriter {
    pub(crate) async fn finish(&mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}
impl Drop for PreferenceWriter {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
