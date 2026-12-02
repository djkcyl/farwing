//! Controller `session.start` payload: what this controller decodes, its
//! display, and the stream it starts with. Purpose, type and identity come
//! from the session ticket and are stated to the host by the server.

use anyhow::Result;
use farwing_protocol::realtime::SessionStart;
use farwing_protocol::session::Decoder;
use crate::features::stream_control::{StreamControlPreferences, default_settings, saved_preferences};
use farwing_client_core::features::stream_control::controller::connect_options;
use crate::media::ConnectionMediaProfile;
pub(crate) use farwing_client_core::session::signal::negotiation::ControlPurpose;

pub(crate) fn build_session_start(
    controller_device_id: &str,
    decoders: &[Decoder],
    profile: ConnectionMediaProfile,
    preferences: Option<StreamControlPreferences>,
    purpose: ControlPurpose,
    visit: &str,
) -> Result<SessionStart> {
    let preferences = preferences.unwrap_or_else(|| saved_preferences(default_settings(profile)));
    let display_hdr = preferences.settings.hdr && crate::platform::display_hdr::any_hdr();
    let e2ee_only = crate::transport::nat::settings::current().e2ee_only;
    farwing_client_core::session::signal::negotiation::build_session_start(
        controller_device_id,
        connect_options(decoders, profile, preferences, display_hdr, e2ee_only),
        purpose,
        visit,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    use farwing_protocol::api::Purpose;

    #[test]
    fn session_start_keeps_purpose_visit_and_decoder_requirements() -> Result<()> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let decoder = Decoder {
            codec: farwing_protocol::session::Codec::H264,
            chroma444: false,
            bit10: false,
            width: 1920,
            height: 1080,
            hardware: false,
            av1_visible_size: false,
        };
        let id = "a2b3c4d5e6f7g2h3";
        for (purpose, wire, visit) in [
            (ControlPurpose::Viewing, Purpose::Desktop, "direct-visit"),
            (ControlPurpose::Audio, Purpose::Audio, ""),
            (ControlPurpose::Camera, Purpose::Camera, ""),
            (ControlPurpose::FileTransfer, Purpose::Files, ""),
            (ControlPurpose::PortMapping, Purpose::Ports, ""),
            (ControlPurpose::Diagnostics, Purpose::Diagnostics, ""),
        ] {
            let start = build_session_start(id, &[decoder], profile, None, purpose, visit)?;
            assert_eq!(start.purpose, Some(wire));
            assert_eq!(start.visit, visit);
            assert_eq!(start.options.decoders, [decoder]);
            assert!(build_session_start(id, &[], profile, None, purpose, visit).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::features::stream_control::{StreamControlPreferences, StreamQuality, default_settings};
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    #[cfg(target_os = "linux")]
    use farwing_protocol::session::Quality;

    #[cfg(target_os = "linux")]
    #[test]
    fn new_connection_asks_for_profile_quality_or_the_saved_device_override() {
        let profile = ConnectionMediaOptions {
            quality: StreamQuality::Clear,
            ..Default::default()
        }
        .resolve(LocalDisplayInfo::FALLBACK)
        .unwrap();
        let request = connect_options(&[], profile, None);
        assert_eq!(request.stream.unwrap().quality, Quality::Standard);

        let mut saved = default_settings(profile);
        saved.quality = StreamQuality::Original;
        let preferences = StreamControlPreferences::from_saved(saved, profile);
        let request = connect_options(&[], profile, Some(preferences));
        assert_eq!(request.stream.unwrap().quality, Quality::Ultra);
    }

    #[test]
    fn new_connection_sends_display_pixels_and_uses_the_detected_refresh_rate() {
        let profile = ConnectionMediaOptions::default()
            .resolve(LocalDisplayInfo {
                width: 2240,
                height: 1400,
                refresh_hz: 120,
            })
            .unwrap();
        let request = connect_options(&[], profile, None);

        let display = request.display.unwrap();
        assert_eq!((display.width, display.height), (2240, 1400));
        assert_eq!(request.stream.unwrap().fps, 120);
    }
}
