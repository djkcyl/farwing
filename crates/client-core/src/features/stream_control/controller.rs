//! Stream settings and session offers shared across controller frontends.
pub mod handshake;
pub mod requests;
pub mod viewer;
pub mod handle;

use super::MAX_CUSTOM_BITRATE_MBPS;
use super::display::RemoteScreen;
use crate::features::remote_input::MouseMode;
use crate::i18n::t;
use crate::media::{ConnectionMediaProfile, FrameRateChoice, LocalDisplayInfo};
use farwing_protocol::session::{self, ConnectOptions, Decoder, LocalDisplay, StreamSettings};

/// The settings of a device with nothing saved.
pub fn default_settings(profile: ConnectionMediaProfile) -> StreamControlSettings {
    StreamControlSettings {
        true_color: false,
        hdr: false,
        quality: profile.quality,
        frame_rate: frame_rate_choice(profile.stream_fps),
        custom_bitrate_mbps: DEFAULT_CUSTOM_BITRATE_MBPS,
    }
}
fn frame_rate_choice(fps: u32) -> FrameRateChoice {
    match fps {
        30 => FrameRateChoice::Fps30,
        60 => FrameRateChoice::Fps60,
        90 => FrameRateChoice::Fps90,
        _ => FrameRateChoice::Fps144,
    }
}

const DEFAULT_CUSTOM_BITRATE_MBPS: u32 = 30;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamQuality {
    Auto,
    Original,
    High,
    Clear,
    Custom,
    Fast,
    /// Every picture exactly the desktop's pixels, over a direct LAN path
    /// only (elsewhere the host sends 原画).
    Lossless,
}

impl StreamQuality {
    pub(crate) fn is_auto(&self) -> bool {
        *self == Self::Auto
    }

    /// The tier's bitrate ceiling (bps) for `screen` at `fps` (the host
    /// caps it at the screen's refresh rate); `None` for 自动 and 自定义.
    pub fn ceiling(self, screen: &RemoteScreen, fps: u32, true_color: bool) -> Option<u32> {
        use crate::media::geometry::Tier;
        let tier = match self {
            Self::Fast => Tier::P720,
            Self::Clear => Tier::P1080,
            Self::High => Tier::P1440,
            Self::Original => Tier::P2160,
            Self::Auto | Self::Custom | Self::Lossless => return None,
        };
        if screen.width == 0 || screen.height == 0 {
            return None;
        }
        let fps = if screen.refresh_hz > 0 {
            fps.min(screen.refresh_hz)
        } else {
            fps
        };
        Some(crate::media::bitrate::tier_rate(
            tier,
            (screen.width, screen.height),
            fps.max(1),
            true_color,
        ))
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => t().features.stream_quality_auto,
            Self::Original => t().features.stream_quality_original,
            Self::High => t().features.stream_quality_ultra,
            Self::Clear => t().features.stream_quality_high,
            Self::Custom => t().features.stream_quality_custom,
            Self::Fast => t().features.stream_quality_low_bitrate,
            Self::Lossless => t().features.stream_quality_lossless,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
// Values are validated on load.
pub struct StreamControlSettings {
    pub hdr: bool,
    pub true_color: bool,
    pub frame_rate: FrameRateChoice,
    pub quality: StreamQuality,
    pub custom_bitrate_mbps: u32,
}

pub fn custom_bitrate_choices(limit: u32) -> Vec<u32> {
    let limit = limit.clamp(1, MAX_CUSTOM_BITRATE_MBPS);
    let mut choices: Vec<_> = (1..=20)
        .chain((25..=100).step_by(5))
        .chain((110..=200).step_by(10))
        .chain([250, 300, 350, 400, 500])
        .filter(|value| *value <= limit)
        .collect();
    if choices.last() != Some(&limit) {
        choices.push(limit);
    }
    choices
}

pub fn normalize_custom_bitrate(value: u32) -> u32 {
    custom_bitrate_choices(MAX_CUSTOM_BITRATE_MBPS)
        .into_iter()
        .rev()
        .find(|n| *n <= value)
        .unwrap_or(1)
}

/// User-facing state survives a room replacement, unlike PB sequence numbers,
/// screen snapshots, or the newly negotiated codec/transport.
#[derive(Clone, Copy, Debug)]
pub struct StreamControlPreferences {
    pub settings: StreamControlSettings,
    pub audio: Option<crate::media::audio::AudioSettings>,
    pub device: Option<crate::features::viewing_settings::DevicePreferences>,
}

impl StreamControlPreferences {
    pub fn from_saved(mut settings: StreamControlSettings) -> Self {
        settings.custom_bitrate_mbps = normalize_custom_bitrate(settings.custom_bitrate_mbps);
        Self {
            settings,
            device: None,
            audio: None,
        }
    }
}

/// What this controller's choices ask of the host.
pub struct Wanted {
    pub settings: StreamControlSettings,
    pub display: LocalDisplayInfo,
    pub codec: Option<session::Codec>,
    pub cursor: bool,
    pub weak_network: crate::features::viewing_settings::WeakNetwork,
    pub cinema: bool,
}

impl Wanted {
    pub fn stream(&self) -> StreamSettings {
        let settings = self.settings;
        StreamSettings {
            quality: match settings.quality {
                StreamQuality::Auto => session::Quality::Auto,
                StreamQuality::Fast => session::Quality::Low,
                StreamQuality::Clear => session::Quality::Standard,
                StreamQuality::High => session::Quality::High,
                StreamQuality::Original => session::Quality::Ultra,
                StreamQuality::Custom => session::Quality::Custom,
                StreamQuality::Lossless => session::Quality::Lossless,
            },
            bitrate_kbps: if settings.quality == StreamQuality::Custom {
                settings.custom_bitrate_mbps * 1_000
            } else {
                0
            },
            // No faster than this display shows.
            fps: settings
                .frame_rate
                .value(self.display)
                .min(self.display.refresh_hz.max(1))
                .max(1),
            chroma444: settings.true_color,
            hdr: settings.hdr,
            codec: self.codec,
            cursor: self.cursor,
            weak_network: match self.weak_network {
                crate::features::viewing_settings::WeakNetwork::Bitrate => {
                    session::WeakNetwork::Bitrate
                }
                crate::features::viewing_settings::WeakNetwork::FrameRate => {
                    session::WeakNetwork::FrameRate
                }
            },
            cinema: self.cinema,
        }
    }
}

/// Negotiate the confirmed preferences before the first frame.
pub fn connect_options(
    decoders: &[Decoder],
    profile: ConnectionMediaProfile,
    preferences: StreamControlPreferences,
    display_hdr: bool,
    e2ee_only: bool,
) -> ConnectOptions {
    let device = preferences.device.unwrap_or_default();
    let mut stream = Wanted {
        settings: preferences.settings,
        display: profile.local_display,
        codec: profile.codec.preferred(),
        // The host draws the cursor unless this viewer controls with a local or smart pointer.
        cursor: !device.control_enabled || device.mouse_mode == MouseMode::Remote,
        weak_network: device.weak_network,
        cinema: device.cinema,
    }
    .stream();
    stream.hdr &= display_hdr && decoders.iter().any(|d| d.bit10);
    ConnectOptions {
        decoders: decoders.to_vec(),
        display: Some(LocalDisplay {
            width: profile.local_display.width,
            height: profile.local_display.height,
            scale: 0,
        }),
        stream: Some(stream),
        e2ee_only,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::viewing_settings::DevicePreferences;
    use crate::media::ConnectionMediaOptions;

    #[test]
    fn first_offer_respects_controller_display_and_saved_preferences() -> anyhow::Result<()> {
        let profile = ConnectionMediaOptions {
            quality: StreamQuality::High,
            ..Default::default()
        }
        .resolve(LocalDisplayInfo::FALLBACK)?;
        assert_eq!(default_settings(profile).quality, StreamQuality::High);
        let mut preferences = StreamControlPreferences::from_saved(StreamControlSettings {
            hdr: true,
            custom_bitrate_mbps: 48,
            quality: StreamQuality::Custom,
            ..default_settings(profile)
        });
        preferences.device = Some(DevicePreferences {
            control_enabled: true,
            mouse_mode: MouseMode::Local,
            cinema: true,
            ..Default::default()
        });
        let decoder = Decoder {
            codec: session::Codec::Hevc,
            chroma444: false,
            bit10: true,
            width: 1920,
            height: 1080,
            hardware: true,
            av1_visible_size: false,
        };
        let offer = connect_options(&[decoder], profile, preferences, true, true);
        let stream = offer.stream.unwrap();
        assert!(offer.e2ee_only && stream.hdr && stream.cinema && !stream.cursor);
        assert_eq!(stream.bitrate_kbps, 45_000);
        assert_eq!(offer.display.unwrap().width, profile.local_display.width);
        let sdr = connect_options(&[decoder], profile, preferences, false, false);
        assert!(!sdr.e2ee_only && !sdr.stream.unwrap().hdr);
        let decoder = Decoder {
            bit10: false,
            ..decoder
        };
        assert!(
            !connect_options(&[decoder], profile, preferences, true, true)
                .stream
                .unwrap()
                .hdr
        );
        Ok(())
    }
}
