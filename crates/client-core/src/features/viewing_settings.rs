//! Per-publisher choices and the serialized profile shared by controllers.
pub mod store;

use super::stream_control::{MAX_CUSTOM_BITRATE_MBPS, controller::StreamControlSettings};
use crate::i18n::t;
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PerformancePanelMode {
    Compact,
    Detailed,
}
impl PerformancePanelMode {
    pub fn next(self) -> Self {
        match self {
            Self::Compact => Self::Detailed,
            Self::Detailed => Self::Compact,
        }
    }
}

/// Explicit user choices. Runtime readiness, held input and clipboard contents
/// must never be serialized here or written back by session cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DevicePreferences {
    pub display_aspect: crate::media::geometry::DisplayAspect,
    /// None: do not remember. Some: the last confirmed super screen choice,
    /// never the host's layout or the controller's previous screen size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remembered_super_screen: Option<bool>,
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
    /// What gives way on a weak network (the output size never changes).
    pub weak_network: WeakNetwork,
    /// Cinema mode: smooth, synchronized playback and quality-first encoding.
    pub cinema: bool,
    /// Show this participant's pointer to the host and the others while
    /// not controlling.
    #[serde(skip_serializing_if = "is_true")]
    pub share_pointer: bool,
}

/// Weak-network strategy as the viewer chooses it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WeakNetwork {
    #[default]
    Bitrate,
    FrameRate,
}
impl WeakNetwork {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bitrate => t().features.viewing_weak_network_bitrate,
            Self::FrameRate => t().features.viewing_weak_network_frame_rate,
        }
    }
}
fn is_true(value: &bool) -> bool {
    *value
}
impl Default for DevicePreferences {
    fn default() -> Self {
        Self {
            display_aspect: Default::default(),
            remembered_super_screen: None,
            codec: None,
            // Clipboard text and files sync both ways unless turned off.
            clipboard_sync: true,
            clipboard_files: true,
            control_enabled: false,
            mouse_mode: crate::features::remote_input::MouseMode::Smart,
            intercept_shortcuts: true,
            mouse_throttle: false,
            mouse_throttle_rate: Default::default(),
            performance_mode: PerformancePanelMode::Compact,
            performance_always_visible: true,
            weak_network: WeakNetwork::Bitrate,
            cinema: false,
            share_pointer: true,
        }
    }
}
impl DevicePreferences {
    pub fn validate(self) -> Result<Self> {
        anyhow::ensure!(
            !self.codec.is_some_and(|codec| codec.restricted()),
            "{}",
            t().features.viewing_device_codec_restricted
        );
        anyhow::ensure!(
            self.mouse_mode != crate::features::remote_input::MouseMode::View,
            "{}",
            t().features.viewing_saved_mouse_mode_invalid
        );
        Ok(self)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub stream: Option<StreamControlSettings>,
    pub audio: Option<crate::media::audio::AudioSettings>,
    pub microphone: Option<crate::media::audio::encoder::Quality>,
    pub device: Option<DevicePreferences>,
    /// The parameters chosen for the device's cameras, by display ID.
    pub cameras: std::collections::BTreeMap<String, crate::media::camera::Params>,
}

pub fn valid_stream(settings: StreamControlSettings) -> Result<StreamControlSettings> {
    anyhow::ensure!(
        (1..=MAX_CUSTOM_BITRATE_MBPS).contains(&settings.custom_bitrate_mbps),
        "{}",
        t().features.viewing_saved_settings_invalid
    );
    Ok(settings)
}
