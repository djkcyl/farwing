//! Portable host settings. Platform storage and opening devices belong to the host.
use crate::i18n::t;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    #[default]
    System,
    Exclude,
    Only,
}

/// The two lists are independent: switching to Only must never start
/// sharing the very applications the owner excluded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioApps {
    pub mode: AudioMode,
    pub excluded: BTreeSet<String>,
    pub included: BTreeSet<String>,
}

impl AudioApps {
    pub fn selected(&self) -> Option<&BTreeSet<String>> {
        match self.mode {
            AudioMode::System => None,
            AudioMode::Exclude => Some(&self.excluded),
            AudioMode::Only => Some(&self.included),
        }
    }

    pub fn select(&mut self, name: &str, checked: bool) {
        let list = match self.mode {
            AudioMode::System => return,
            AudioMode::Exclude => &mut self.excluded,
            AudioMode::Only => &mut self.included,
        };
        if checked {
            list.insert(name.to_owned());
        } else {
            list.remove(name);
        }
    }
}

fn read_audio_apps<'de, D: serde::Deserializer<'de>>(input: D) -> Result<AudioApps, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Current(AudioApps),
        Legacy(Option<String>),
    }
    Ok(match Stored::deserialize(input)? {
        Stored::Current(apps) => apps,
        Stored::Legacy(Some(name)) => AudioApps {
            mode: AudioMode::Exclude,
            excluded: BTreeSet::from([name]),
            ..Default::default()
        },
        Stored::Legacy(None) => AudioApps::default(),
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultDevices {
    #[default]
    Keep,
    Microphone,
    Speakers,
    Both,
}
impl DefaultDevices {
    pub const ALL: [Self; 4] = [Self::Keep, Self::Microphone, Self::Speakers, Self::Both];
    pub fn label(self) -> &'static str {
        match self {
            Self::Keep => t().features.audio_defaults_keep,
            Self::Microphone => t().features.audio_defaults_microphone,
            Self::Speakers => t().features.audio_defaults_speakers,
            Self::Both => t().features.audio_defaults_both,
        }
    }
    pub fn microphone(self) -> bool {
        matches!(self, Self::Microphone | Self::Both)
    }
    pub fn speakers(self) -> bool {
        matches!(self, Self::Speakers | Self::Both)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}
impl AudioDevice {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.id.is_empty()
                && self.id.len() <= 4096
                && !self.id.contains('\0')
                && self.name.len() <= 4096
                && !self.name.contains('\0'),
            "{}",
            t().features.audio_device_id_invalid
        );
        Ok(())
    }
}

/// What the owner set for this host, the access code aside: one value from
/// the store through the handle, the background host and the device centre.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostSettings {
    pub allow_control: bool,
    pub encoding: crate::media::publish::EncodingSettings,
    pub audio_device: Option<AudioDevice>,
    #[serde(alias = "excluded_audio_app", deserialize_with = "read_audio_apps")]
    pub audio_apps: AudioApps,
    pub audio_defaults: DefaultDevices,
    pub audio_quality: crate::media::audio::encoder::Quality,
    pub clipboard: super::access::ClipboardSettings,
    pub file_transfer: bool,
    pub annotation_images: bool,
    pub port_mapping: bool,
    pub remote_power: bool,
    pub wol: bool,
    /// Concurrent participants this host admits (published as policy).
    pub max_participants: u32,
    /// How this host's picture passes the server's forwarder.
    pub forwarding: farwing_protocol::api::ForwardMode,
    pub camera: CameraSettings,
    /// The desktop's sound leaves out this device's Farwing calls (§9.4).
    pub exclude_calls: bool,
}

/// Remote camera and microphone (`docs/protocol/camera-design.md` §2, §5).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraSettings {
    /// Others may see this device's cameras.
    pub allowed: bool,
    /// Others may hear its microphone.
    pub listen: bool,
    /// The microphone they hear (endpoint ID); `None` follows the default
    /// recording device.
    pub microphone: Option<String>,
    /// The owner's parameters by camera ID; a camera not listed uses the
    /// defaults.
    pub defaults: std::collections::BTreeMap<String, crate::media::camera::Params>,
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            allow_control: false,
            encoding: Default::default(),
            audio_device: None,
            audio_apps: AudioApps::default(),
            audio_defaults: Default::default(),
            audio_quality: Default::default(),
            clipboard: Default::default(),
            file_transfer: true,
            annotation_images: false,
            port_mapping: false,
            remote_power: false,
            wol: false,
            max_participants: farwing_protocol::limits::DEFAULT_MAX_PARTICIPANTS,
            forwarding: Default::default(),
            camera: Default::default(),
            exclude_calls: true,
        }
    }
}

impl HostSettings {
    /// Before anything was saved: an account's own devices accept control,
    /// which the owner can turn off; guest hosting stays opt-in.
    pub fn initial(guest: bool) -> Self {
        Self {
            allow_control: !guest,
            ..Default::default()
        }
    }
    /// Checked before saving. The encoder choice is checked separately on
    /// load: an unavailable one stays editable.
    pub fn validate(&self) -> Result<()> {
        self.encoding.validate()?;
        self.audio_quality.validate()?;
        if let Some(device) = &self.audio_device {
            device.validate()?;
        }
        Ok(())
    }
    /// As loaded: values out of range brought back in.
    pub fn restored(mut self) -> Result<Self> {
        self.audio_quality = self.audio_quality.restore()?;
        if let Some(device) = &self.audio_device {
            device.validate()?;
        }
        self.max_participants = self
            .max_participants
            .clamp(1, farwing_protocol::limits::MAX_PARTICIPANTS);
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restoring_an_older_profile_keeps_the_owners_forwarding_choice() -> Result<()> {
        let saved = r#"{"forwarding":"compatible","max_participants":0,"allow_control":true}"#;
        let settings = serde_json::from_str::<HostSettings>(saved)?.restored()?;
        assert_eq!(
            settings.forwarding,
            farwing_protocol::api::ForwardMode::Compatible
        );
        assert_eq!(settings.max_participants, 1);
        assert!(settings.allow_control);
        assert!(!settings.annotation_images);
        assert!(!HostSettings::initial(false).annotation_images);
        assert!(!HostSettings::initial(true).annotation_images);
        assert_eq!(settings.audio_apps, AudioApps::default());
        assert!(!settings.camera.allowed && !settings.camera.listen);
        assert!(HostSettings::initial(false).allow_control);
        assert!(!HostSettings::initial(true).allow_control);
        Ok(())
    }

    #[test]
    fn legacy_audio_exclusion_and_both_lists_survive_saving() -> Result<()> {
        let empty: HostSettings = serde_json::from_str(r#"{"excluded_audio_app":null}"#)?;
        assert_eq!(empty.audio_apps.mode, AudioMode::System);
        let mut settings: HostSettings =
            serde_json::from_str(r#"{"excluded_audio_app":"voice.exe"}"#)?;
        let apps = &mut settings.audio_apps;
        assert_eq!(apps.mode, AudioMode::Exclude);
        assert!(apps.selected().unwrap().contains("voice.exe"));
        apps.select("chat.exe", true);
        apps.mode = AudioMode::Only;
        assert!(apps.selected().unwrap().is_empty());
        apps.select("game.exe", true);
        apps.select("music.exe", true);
        apps.select("game.exe", false);
        apps.mode = AudioMode::System;
        assert!(apps.selected().is_none());
        let saved = serde_json::to_value(&settings)?;
        assert!(saved.get("excluded_audio_app").is_none());
        let mut restored = serde_json::from_value::<HostSettings>(saved)?
            .restored()?
            .audio_apps;
        assert_eq!(restored, settings.audio_apps);
        restored.mode = AudioMode::Only;
        assert_eq!(
            restored.selected(),
            Some(&BTreeSet::from(["music.exe".to_string()]))
        );
        restored.mode = AudioMode::Exclude;
        assert_eq!(restored.selected().unwrap().len(), 2);
        Ok(())
    }
}
