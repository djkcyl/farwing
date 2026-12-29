//! Per-account, per-publisher viewing choices; never remote physical modes.
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::i18n::t;

use super::{DevicePreferences, Saved, valid_stream};
use crate::features::stream_control::controller::StreamControlSettings;
use crate::features::stream_control::controller::handle::StreamControlHandle;

/// One file per account and publisher (`viewing/<account>/<publisher>.json`):
/// stream choices, volume, microphone quality and device preferences.
#[derive(Clone)]
pub struct ViewingSettingsStore {
    path: Arc<std::path::PathBuf>,
}

/// The parts are saved separately: each save reads, changes and writes the
/// one file.
static WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl ViewingSettingsStore {
    /// `data_dir` is where the application keeps this profile's data.
    pub fn new(data_dir: &std::path::Path, user_id: &str, publisher_id: &str) -> Result<Self> {
        crate::account::api::validate_device_id(publisher_id)?;
        if user_id.is_empty() {
            bail!("{}", t().features.viewing_settings_account_unknown);
        }
        let path = data_dir.join(format!(
            "viewing/{:x}/{publisher_id}.json",
            Sha256::digest(user_id.as_bytes())
        ));
        Ok(Self { path: Arc::new(path) })
    }

    /// What is saved; `failed` words a damaged or unreadable file.
    async fn read(&self, failed: &'static str) -> Result<Saved> {
        let path = Arc::clone(&self.path);
        tokio::task::spawn_blocking(move || {
            crate::storage::read::<Saved>(&path)
                .map(Option::unwrap_or_default)
                .map_err(|error| anyhow::anyhow!("{failed}: {error:#}"))
        })
        .await
        .context(t().features.viewing_settings_read_interrupted)?
    }

    async fn update(&self, change: impl FnOnce(&mut Saved) + Send + 'static) -> Result<()> {
        let path = Arc::clone(&self.path);
        tokio::task::spawn_blocking(move || {
            let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
            let mut saved = crate::storage::read::<Saved>(&path)
                .ok()
                .flatten()
                .unwrap_or_default();
            change(&mut saved);
            crate::storage::write(&path, &saved)
        })
        .await
        .context(t().features.viewing_settings_save_interrupted)?
    }

    pub async fn load(&self) -> Result<Option<StreamControlSettings>> {
        self.read(t().features.viewing_settings_read_failed)
            .await?
            .stream
            .map(valid_stream)
            .transpose()
    }

    async fn save(&self, settings: StreamControlSettings) -> Result<()> {
        let settings = valid_stream(settings)?;
        self.update(move |saved| saved.stream = Some(settings))
            .await
            .context(t().features.viewing_settings_save_failed)
    }

    pub async fn load_audio(&self) -> Result<Option<crate::media::audio::AudioSettings>> {
        let audio = self.read(t().features.viewing_volume_read_failed).await?.audio;
        if audio.is_some_and(|settings| settings.volume > crate::media::audio::MAX_VOLUME) {
            bail!("{}", t().features.viewing_volume_invalid);
        }
        Ok(audio)
    }

    async fn save_audio(&self, settings: crate::media::audio::AudioSettings) -> Result<()> {
        self.update(move |saved| saved.audio = Some(settings))
            .await
            .context(t().features.viewing_volume_save_failed)
    }

    pub async fn load_microphone(&self) -> Result<crate::media::audio::encoder::Quality> {
        self.read(t().features.viewing_microphone_read_failed)
            .await?
            .microphone
            .unwrap_or_default()
            .restore()
    }
    async fn save_microphone(&self, quality: crate::media::audio::encoder::Quality) -> Result<()> {
        quality.validate()?;
        self.update(move |saved| saved.microphone = Some(quality))
            .await
            .context(t().features.viewing_microphone_save_failed)
    }
    pub async fn load_device(&self) -> Result<DevicePreferences> {
        self.read(t().features.viewing_device_read_failed)
            .await?
            .device
            .unwrap_or_default()
            .validate()
    }

    pub async fn save_camera(&self, id: i32, params: Option<crate::media::camera::Params>) -> Result<()> {
        self.update(move |saved| {
            match params {
                Some(params) => saved.cameras.insert(id.to_string(), params),
                None => saved.cameras.remove(&id.to_string()),
            };
        })
        .await
    }

    pub async fn restore_device(&self, handle: &StreamControlHandle) {
        if let Ok(saved) = self.read(t().features.viewing_device_read_failed).await {
            let chosen = saved
                .cameras
                .into_iter()
                .filter_map(|(id, params)| Some((id.parse().ok()?, params)))
                .collect();
            let store = self.clone();
            handle.attach_camera_store(
                Arc::new(move |id, params| {
                    let store = store.clone();
                    tokio::spawn(async move {
                        if let Err(error) = store.save_camera(id, params).await {
                            tracing::warn!(error = %format!("{error:#}"), "camera parameters not saved");
                        }
                    });
                }),
                chosen,
            );
        }
        // A shared session or an in-memory room replacement already owns newer
        // intent; a stale read must not overwrite it.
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
        let preferences = preferences.validate()?;
        self.update(move |saved| saved.device = Some(preferences))
            .await
            .context(t().features.viewing_device_save_failed)
    }

    pub fn bind_local_preferences(self, handle: StreamControlHandle) -> PreferenceWriter {
        // Subscribe after restoring startup settings, so --mute and defaults
        // do not silently overwrite saved user choices.
        let mut updates = handle.playback().preference_updates();
        let mut microphone = handle.microphone().quality_updates();
        let mut device = handle.device_preference_updates();
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let task = tokio::spawn(async move {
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

    pub fn bind(self, handle: StreamControlHandle) -> PreferenceWriter {
        let mut updates = handle.preference_updates();
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let task = tokio::spawn(async move {
            loop {
                let changed = tokio::select! {
                    _ = cancelled.cancelled() => false,
                    changed = updates.changed() => changed.is_ok(),
                };
                if changed || updates.has_changed().unwrap_or(false) {
                    let settings = *updates.borrow_and_update();
                    if let Some(settings) = settings {
                        let result = self.save(settings).await;
                        let error = result.err().map(|e| e.to_string());
                        if error.is_none() {
                            tracing::info!(?settings, "saved viewing settings for this device");
                        }
                        handle.set_persistence_error(error);
                    }
                }
                if cancelled.is_cancelled() || !changed {
                    break;
                }
            }
        });
        PreferenceWriter {
            stop,
            task: Some(task),
        }
    }
}

pub struct PreferenceWriter {
    stop: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}
impl PreferenceWriter {
    pub async fn finish(&mut self) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::audio::AudioSettings;

    const DEVICE: &str = "a2b3c4d5e6f7g2h3";

    #[tokio::test]
    async fn choices_are_kept_per_account_and_device() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("farwing-viewing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ViewingSettingsStore::new(&dir, "", DEVICE).is_err());
        assert!(ViewingSettingsStore::new(&dir, "user", "not a device").is_err());

        let store = ViewingSettingsStore::new(&dir, "user", DEVICE)?;
        assert!(store.load().await?.is_none());
        assert!(store.load_audio().await?.is_none());
        assert_eq!(store.load_device().await?.remembered_super_screen, None);
        let legacy: DevicePreferences = serde_json::from_str(r#"{"cinema":true}"#)?;
        assert_eq!(legacy.remembered_super_screen, None);
        assert!(serde_json::to_value(legacy)?.get("remembered_super_screen").is_none());
        for value in [false, true] {
            let preferences = DevicePreferences { remembered_super_screen: Some(value), ..legacy };
            store.save_device(preferences).await?;
            assert_eq!(store.load_device().await?, preferences);
        }
        store.save_audio(AudioSettings { volume: 60, muted: true }).await?;
        let audio = store.load_audio().await?.expect("saved");
        assert_eq!((audio.volume, audio.muted), (60, true));

        // The account is not readable from the path, the device is.
        let account = format!("{:x}", Sha256::digest(b"user"));
        assert!(dir.join("viewing").join(account).join(format!("{DEVICE}.json")).is_file());
        // Another account has its own file.
        let other = ViewingSettingsStore::new(&dir, "other", DEVICE)?;
        assert!(other.load_audio().await?.is_none());
        assert_eq!(other.load_device().await?.remembered_super_screen, None);
        let second = ViewingSettingsStore::new(&dir, "user", "a2b3c4d5e6f7g2h4")?;
        assert_eq!(second.load_device().await?.remembered_super_screen, None);
        assert_eq!(store.load_device().await?.remembered_super_screen, Some(true));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
