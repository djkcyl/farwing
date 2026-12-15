//! Source selection is independent of the renderer and of the order in
//! which the media transport reports tracks.
use crate::features::stream_control::display::RemoteScreen;
use crate::media::VideoCodec;
use anyhow::{Result, bail};

pub use farwing_net::rtc::receive::{ForwardedTrack, MediaKind};

pub fn video_format(video: &ForwardedTrack) -> Result<(VideoCodec, i32)> {
    let codec = match video.codec.to_ascii_lowercase() {
        value if value.contains("h265") || value.contains("hevc") => VideoCodec::H265,
        value if value.contains("h264") => VideoCodec::H264,
        value if value.contains("av1") => VideoCodec::Av1,
        _ => bail!(
            "remote device selected unsupported video codec {}",
            video.codec
        ),
    };
    let video_track_index = video.video_index().unwrap_or(0);
    Ok((codec, video_track_index))
}

/// A camera has its own display ID. Until the host has mapped it, a
/// previously active desktop track must not win the selection.
pub fn preferred_track(
    screens: &[RemoteScreen],
    active: Option<i32>,
    camera: Option<i32>,
) -> Option<i32> {
    screens
        .iter()
        .filter(|s| s.video_track_index >= 0)
        .filter(|s| camera.is_none_or(|id| s.id == id && s.display.is_camera()))
        .min_by_key(|s| (Some(s.id) != active, !s.primary))
        .map(|s| s.video_track_index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_video_track_supplies_its_codec_and_statistics_index() {
        let mut track = ForwardedTrack {
            kind: MediaKind::Video,
            id: "video_3".to_owned(),
            codec: "video/HEVC".to_owned(),
            payload_type: 96,
            ssrc: 1,
        };
        assert_eq!(video_format(&track).unwrap(), (VideoCodec::H265, 3));
        track.codec = "video/av1".to_owned();
        assert_eq!(video_format(&track).unwrap(), (VideoCodec::Av1, 3));
        track.codec = "video/unknown".to_owned();
        assert!(video_format(&track).is_err());
    }

    #[test]
    fn only_the_requested_camera_can_supply_a_camera_track() {
        use crate::features::stream_control::wire::{Display, DisplayKind};
        let display = |id, kind, track, primary| {
            RemoteScreen::from_wire(Display {
                id,
                kind: kind as i32,
                width: 1280,
                height: 720,
                track,
                primary,
                ..Default::default()
            })
            .unwrap()
        };
        let mut screens = [
            display(1, DisplayKind::Physical, 0, true),
            display(2, DisplayKind::Virtual, 1, false),
            display(3, DisplayKind::Camera, 2, false),
            display(4, DisplayKind::Camera, -1, false),
        ];
        assert_eq!(preferred_track(&screens, None, None), Some(0));
        assert_eq!(preferred_track(&screens, Some(2), None), Some(1));
        assert_eq!(preferred_track(&screens, Some(1), Some(1)), None);
        assert_eq!(preferred_track(&screens, Some(1), Some(4)), None);
        screens[3].video_track_index = 3;
        assert_eq!(preferred_track(&screens, Some(1), Some(4)), Some(3));
    }
}
