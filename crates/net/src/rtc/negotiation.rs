//! SDP, codec and extension registration.
use crate::fct::FCT_VERSION;
use anyhow::{Context, Result, ensure};
use farwing_protocol::realtime::Candidate;
use std::time::Duration;
use webrtc::api::media_engine::MediaEngine;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

pub(super) const MAX_DATA_CHANNEL_MESSAGE_SIZE: u32 = 524_288;

pub use farwing_rtc_wire::{
    CAPTURE_INDEX_URI as VIDEO_CAPTURE_INDEX_URI, NEW_FRAME_URI as VIDEO_IS_NEW_FRAME_URI,
    SENDING_DELAY_URI as VIDEO_FRAME_SENDING_DELAY_URI, VIDEO_TIMING_URI,
};

pub const RTP_STREAM_ID_URI: &str = "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id";

pub const REPAIRED_RTP_STREAM_ID_URI: &str =
    "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id";

pub fn to_candidate_init(candidate: Candidate) -> RTCIceCandidateInit {
    RTCIceCandidateInit {
        candidate: candidate.candidate,
        sdp_mid: candidate.sdp_mid,
        sdp_mline_index: candidate.sdp_mline_index,
        username_fragment: candidate.username_fragment,
    }
}

pub fn from_candidate_init(candidate: &RTCIceCandidateInit) -> Candidate {
    Candidate {
        candidate: candidate.candidate.clone(),
        sdp_mid: Some(
            candidate
                .sdp_mid
                .as_deref()
                .filter(|value| !value.is_empty())
                .unwrap_or("0")
                .to_owned(),
        ),
        sdp_mline_index: candidate.sdp_mline_index,
        username_fragment: candidate.username_fragment.clone(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusParameters {
    pub fmtp: String,
    pub ptime: Option<u32>,
}

/// The first active audio section negotiates what the local sender may transmit.
pub fn remote_opus(description: &RTCSessionDescription) -> Result<Option<OpusParameters>> {
    let sdp = description.unmarshal()?;
    let session_sendonly = sdp
        .attributes
        .iter()
        .any(|a| matches!(a.key.as_str(), "sendonly" | "inactive"));
    for media in sdp.media_descriptions {
        if media.media_name.media != "audio" || media.media_name.port.value == 0 {
            continue;
        }
        let direction = media.attributes.iter().find(|a| {
            matches!(
                a.key.as_str(),
                "sendonly" | "recvonly" | "sendrecv" | "inactive"
            )
        });
        if direction.map_or(session_sendonly, |a| {
            matches!(a.key.as_str(), "sendonly" | "inactive")
        }) {
            return Ok(None);
        }
        let pt = media
            .attributes
            .iter()
            .filter(|a| a.key == "rtpmap")
            .filter_map(|a| a.value.as_deref()?.split_once(' '))
            .find(|(pt, codec)| {
                codec.eq_ignore_ascii_case("opus/48000/2")
                    && media.media_name.formats.iter().any(|f| f == pt)
            })
            .map(|(pt, _)| pt);
        if let Some(pt) = pt {
            let fmtp = media
                .attributes
                .iter()
                .filter(|a| a.key == "fmtp")
                .filter_map(|a| a.value.as_deref()?.split_once(' '))
                .find(|(id, _)| *id == pt)
                .map_or("", |(_, v)| v);
            let ptime = media
                .attributes
                .iter()
                .find(|a| a.key == "ptime")
                .and_then(|a| a.value.as_ref()?.parse().ok());
            return Ok(Some(OpusParameters {
                fmtp: fmtp.to_owned(),
                ptime,
            }));
        }
        return Ok(None);
    }
    Ok(None)
}

pub fn candidate_is_relay(candidate: &str) -> bool {
    candidate
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|fields| {
            fields[0].eq_ignore_ascii_case("typ") && fields[1].eq_ignore_ascii_case("relay")
        })
}

pub fn remove_relay_candidates_from_sdp(sdp: &str) -> String {
    let separator = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let mut filtered = sdp
        .lines()
        .filter(|line| !line.starts_with("a=candidate:") || !candidate_is_relay(line))
        .collect::<Vec<_>>()
        .join(separator);
    if sdp.ends_with(separator) {
        filtered.push_str(separator);
    }
    filtered
}

// Local send-controller bootstrap, not an incoming video bitrate limit.
// The DataRate parser treats a bare `start:8100` trial value as kbps.
// Incoming-video feedback retains this transport bootstrap. The microphone's
// fixed 100 kbps encoding allocation is not a measured path-capacity estimate.
// There is no outgoing video/probe pacer supplying an evolving GCC estimate.
pub const LOCAL_SEND_START_BPS: u64 = 8_100_000;

pub fn transport_feedback_interval(send_bitrate_bps: u64) -> Duration {
    // A 68-byte feedback budget at 5% of the send-side estimate, bounded to
    // 25..250 ms. The host's congestion controller reacts within one
    // feedback interval, so a live stream gets feedback every 25 ms.
    let feedback_bps = send_bitrate_bps / 20;
    let micros = (68_u64 * 8 * 1_000_000)
        .checked_div(feedback_bps)
        .unwrap_or(250_000)
        .clamp(25_000, 250_000);
    Duration::from_micros(micros)
}

pub(super) fn apply_application_attributes_for_role(
    sdp: &mut String,
    streams: &str,
    mixed_kcp: Option<u8>,
) -> Result<()> {
    const EXTMAP_ALLOW_MIXED: &str = "a=extmap-allow-mixed";
    let msid_semantic = format!("a=msid-semantic: WMS {streams}");
    let max_message_size = format!("a=max-message-size:{MAX_DATA_CHANNEL_MESSAGE_SIZE}");

    let uses_crlf = sdp.contains("\r\n");
    let mut lines = sdp.lines().map(str::to_owned).collect::<Vec<_>>();
    lines.retain(|line| !line.starts_with("a=msid-semantic:"));
    let first_media = lines
        .iter()
        .position(|line| line.starts_with("m="))
        .context("controller SDP has no media sections")?;
    let session_insert = lines[..first_media]
        .iter()
        .position(|line| line.starts_with("a=group:BUNDLE"))
        .map_or(first_media, |index| index + 1);
    for value in [EXTMAP_ALLOW_MIXED, &msid_semantic].into_iter().rev() {
        if !lines[..first_media].iter().any(|line| line == value) {
            lines.insert(session_insert, value.to_owned());
        }
    }
    let application = lines
        .iter()
        .position(|line| line.starts_with("m=application "))
        .context("controller SDP has no application media section")?;
    let end = lines[application + 1..]
        .iter()
        .position(|line| line.starts_with("m="))
        .map_or(lines.len(), |offset| application + 1 + offset);

    for index in (application + 1..end)
        .filter(|index| {
            lines[*index] == "a=sendrecv" || lines[*index].starts_with("a=x-farwing-fct:")
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        lines.remove(index);
    }
    let end = lines[application + 1..]
        .iter()
        .position(|line| line.starts_with("m="))
        .map_or(lines.len(), |offset| application + 1 + offset);
    let insert_at = lines[application + 1..end]
        .iter()
        .position(|line| line.starts_with("a=sctp-port:"))
        .map_or(end, |offset| application + 2 + offset);
    let mixed_kcp = mixed_kcp.map(|version| format!("a=x-farwing-fct:{version}"));
    for value in std::iter::once(max_message_size.as_str())
        .chain(mixed_kcp.as_deref())
        .rev()
    {
        if !lines[application + 1..end].iter().any(|line| line == value) {
            lines.insert(insert_at, value.to_owned());
        }
    }

    let separator = if uses_crlf { "\r\n" } else { "\n" };
    *sdp = lines.join(separator);
    sdp.push_str(separator);
    Ok(())
}

pub fn negotiated_mixed_kcp_version(sdp: &str) -> Result<Option<u8>> {
    let Some(value) = sdp
        .lines()
        .find_map(|line| line.strip_prefix("a=x-farwing-fct:"))
    else {
        return Ok(None);
    };
    let version = value.trim().parse::<u8>().context("invalid FCT version")?;
    if version == 0 {
        return Ok(None);
    }
    ensure!(version >= FCT_VERSION, "unsupported FCT version {version}");
    Ok(Some(FCT_VERSION))
}

pub fn register_codecs(media_engine: &mut MediaEngine) -> Result<()> {
    farwing_rtc_wire::register_codecs(media_engine).context("register codecs")
}

pub fn register_header_extensions(media_engine: &mut MediaEngine) -> Result<()> {
    farwing_rtc_wire::register_header_extensions(media_engine, &[])
        .context("register RTP header extensions")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_selection_respects_direction_and_payload_type() -> Result<()> {
        let description = |direction: &str| {
            RTCSessionDescription::answer(format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=sendonly\r\n\
                 m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na={direction}\r\n\
                 a=rtpmap:111 opus/48000/2\r\na=fmtp:112 stereo=0\r\na=fmtp:111 stereo=1\r\na=ptime:40\r\n"
            ))
        };
        assert_eq!(remote_opus(&description("sendonly")?)?, None);
        assert_eq!(remote_opus(&description("inactive")?)?, None);
        assert_eq!(
            remote_opus(&description("recvonly")?)?,
            Some(OpusParameters {
                fmtp: "stereo=1".into(),
                ptime: Some(40),
            })
        );
        Ok(())
    }

    #[test]
    fn empty_candidate_mid_uses_the_first_media_section() {
        let mut local = RTCIceCandidateInit {
            sdp_mid: Some(String::new()),
            username_fragment: Some("generation".into()),
            ..Default::default()
        };
        let wire = from_candidate_init(&local);
        local.sdp_mid = Some("0".into());
        assert_eq!(to_candidate_init(wire), local);
    }

    #[test]
    fn answer_without_fct_keeps_audio_and_replaces_application_attributes() -> Result<()> {
        let mut sdp = concat!(
            "v=0\r\na=group:BUNDLE 0 1\r\na=msid-semantic: WMS previous\r\n",
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n",
            "a=sendrecv\r\na=sctp-port:5000\r\na=x-farwing-fct:1\r\n",
            "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendrecv\r\n",
        )
        .to_owned();
        apply_application_attributes_for_role(&mut sdp, "audio_0", None)?;
        assert_eq!(negotiated_mixed_kcp_version(&sdp)?, None);
        assert!(sdp.contains("a=extmap-allow-mixed\r\na=msid-semantic: WMS audio_0\r\n"));
        assert!(!sdp.contains("WMS previous"));
        assert!(sdp.contains("a=sctp-port:5000\r\na=max-message-size:524288\r\nm=audio"));
        assert_eq!(sdp.matches("a=sendrecv").count(), 1);
        assert!(sdp.ends_with("a=sendrecv\r\n"));
        Ok(())
    }

    #[test]
    fn relay_filter_preserves_other_candidates_and_line_endings() {
        let host = "a=candidate:1 1 udp 1 192.168.1.2 5000 typ host";
        let relay = "a=candidate:2 1 udp 2 192.0.2.1 5001 typ relay";
        for (newline, end) in [("\r\n", "\r\n"), ("\n", "")] {
            let sdp = format!("{host}{newline}{relay}{newline}a=end-of-candidates{end}");
            assert_eq!(
                remove_relay_candidates_from_sdp(&sdp),
                format!("{host}{newline}a=end-of-candidates{end}")
            );
        }
    }
}
