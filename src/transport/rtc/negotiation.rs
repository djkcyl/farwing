use anyhow::{Context, Result, ensure};
use std::time::Duration;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS, MediaEngine};
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTCRtpHeaderExtensionCapability, RTPCodecType,
};
// UU SDP, codec and extension registration; no session ownership.
pub(super) const MAX_DATA_CHANNEL_MESSAGE_SIZE: u32 = 524_288;

pub(super) const PLAYOUT_DELAY_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";

pub(super) const VIDEO_CONTENT_TYPE_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/video-content-type";

pub(super) const VIDEO_CAPTURE_INDEX_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/video-capture-index";

pub(crate) const VIDEO_IS_NEW_FRAME_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/video-frame-is-new-frame";

pub(super) const VIDEO_TIMING_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/video-timing";

pub(crate) const VIDEO_CAPTURE_STALL_MS_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/video-capture-stall-ms";

pub(super) const RTP_STREAM_ID_URI: &str = "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id";

pub(super) const REPAIRED_RTP_STREAM_ID_URI: &str =
    "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id";

pub(super) fn candidate_is_relay(candidate: &str) -> bool {
    candidate
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|fields| {
            fields[0].eq_ignore_ascii_case("typ") && fields[1].eq_ignore_ascii_case("relay")
        })
}

pub(super) fn remove_relay_candidates_from_sdp(sdp: &str) -> String {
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
// UU's DataRate parser treats the factory trial's bare start:8100 as kbps.
// Incoming-video feedback retains this transport bootstrap. The microphone's
// fixed 100 kbps encoding allocation is not a measured path-capacity estimate.
// There is no outgoing video/probe pacer supplying an evolving GCC estimate.
pub(super) const UU_LOCAL_SEND_START_BPS: u64 = 8_100_000;

pub(super) fn uu_transport_feedback_interval(send_bitrate_bps: u64) -> Duration {
    // 1DFE68: a 68-byte feedback budget at 5% of the send-side estimate,
    // bounded by the configured 50..250 ms interval (100 ms before an update).
    let feedback_bps = send_bitrate_bps / 20;
    let micros = (68_u64 * 8 * 1_000_000)
        .checked_div(feedback_bps)
        .unwrap_or(250_000)
        .clamp(50_000, 250_000);
    Duration::from_micros(micros)
}

pub(crate) fn parse_remote_max_message_size(sdp: &str) -> Option<u32> {
    sdp.lines()
        .find_map(|line| line.strip_prefix("a=max-message-size:"))
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|&size| size > 0)
}

pub(crate) fn apply_uu_application_attributes_for_role(
    sdp: &mut String,
    streams: &str,
    mixed_kcp: Option<u8>,
    remote_max_message_size: Option<u32>,
) -> Result<()> {
    const EXTMAP_ALLOW_MIXED: &str = "a=extmap-allow-mixed";
    let msid_semantic = format!("a=msid-semantic: WMS {streams}");
    let effective_max_size = remote_max_message_size
        .map_or(MAX_DATA_CHANNEL_MESSAGE_SIZE, |remote| {
            remote.min(MAX_DATA_CHANNEL_MESSAGE_SIZE)
        });
    let max_message_size = format!("a=max-message-size:{effective_max_size}");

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
            lines[*index] == "a=sendrecv"
                || lines[*index].starts_with("a=max-message-size:")
                || lines[*index].starts_with("a=x-uuremote-mix-kcp:")
                || lines[*index].starts_with("a=x-transport-mix-kcp:")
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
    let legacy_kcp = mixed_kcp.map(|version| format!("a=x-uuremote-mix-kcp:{version}"));
    let transport_kcp = mixed_kcp.map(|version| format!("a=x-transport-mix-kcp:{version}"));
    for value in std::iter::once(max_message_size.as_str())
        .chain(legacy_kcp.as_deref())
        .chain(transport_kcp.as_deref())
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

pub(crate) fn negotiated_mixed_kcp_version(sdp: &str) -> Result<Option<u8>> {
    let app_lines: Vec<&str> = sdp
        .lines()
        .skip_while(|line| !line.starts_with("m=application "))
        .skip(1)
        .take_while(|line| !line.starts_with("m="))
        .collect();
    let parse_attr = |prefix: &str| -> Result<Option<u8>> {
        let Some(value) = app_lines
            .iter()
            .find_map(|line| line.strip_prefix(prefix))
            .or_else(|| sdp.lines().find_map(|line| line.strip_prefix(prefix)))
        else {
            return Ok(None);
        };
        let version = value
            .trim()
            .parse::<u8>()
            .with_context(|| format!("invalid mixed-KCP version in {prefix}"))?;
        Ok(Some(version))
    };
    let legacy = parse_attr("a=x-uuremote-mix-kcp:")?.map(|v| v.min(2));
    let transport = parse_attr("a=x-transport-mix-kcp:")?.map(|v| v.min(2));
    if let (Some(a), Some(b)) = (legacy, transport) {
        ensure!(
            a == b,
            "conflicting mixed-KCP versions in SDP ({a} vs {b})"
        );
    }
    let Some(version) = transport.or(legacy) else {
        return Ok(None);
    };
    if version == 0 {
        return Ok(None);
    }
    Ok(Some(version))
}

pub(super) fn register_uu_codecs(media_engine: &mut MediaEngine) -> Result<()> {
    for (mime_type, payload_type, clock_rate, channels, fmtp, transport_cc) in [(
        MIME_TYPE_OPUS,
        111,
        48_000,
        2,
        "minptime=10;stereo=1;useinbandfec=1",
        true,
    )] {
        media_engine
            .register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: mime_type.to_owned(),
                        clock_rate,
                        channels,
                        sdp_fmtp_line: fmtp.to_owned(),
                        rtcp_feedback: transport_cc
                            .then(|| RTCPFeedback {
                                typ: "transport-cc".to_owned(),
                                parameter: String::new(),
                            })
                            .into_iter()
                            .collect(),
                    },
                    payload_type,
                    ..Default::default()
                },
                RTPCodecType::Audio,
            )
            .with_context(|| format!("register UU audio codec {mime_type}/{payload_type}"))?;
    }

    let primary_feedback = vec![
        RTCPFeedback {
            typ: "goog-remb".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "transport-cc".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "ccm".to_owned(),
            parameter: "fir".to_owned(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: "pli".to_owned(),
        },
        RTCPFeedback {
            typ: "rrtr".to_owned(),
            parameter: String::new(),
        },
    ];
    let repair_feedback = vec![
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: "pli".to_owned(),
        },
        RTCPFeedback {
            typ: "transport-cc".to_owned(),
            parameter: String::new(),
        },
    ];
    for (mime_type, payload_type, fmtp, rtcp_feedback) in [
        (
            "video/AV1",
            104,
            "profile=0;level-idx=17;tier=0",
            primary_feedback.clone(),
        ),
        ("video/rtx", 105, "apt=104", repair_feedback.clone()),
        (
            "video/AV1",
            106,
            "profile=1;level-idx=17;tier=0",
            primary_feedback.clone(),
        ),
        ("video/rtx", 107, "apt=106", repair_feedback.clone()),
        (MIME_TYPE_HEVC, 96, "", primary_feedback.clone()),
        ("video/rtx", 97, "apt=96", repair_feedback.clone()),
        (
            MIME_TYPE_H264,
            98,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
            primary_feedback,
        ),
        ("video/rtx", 99, "apt=98", repair_feedback),
        ("video/red", 100, "", Vec::new()),
        (
            "video/rtx",
            101,
            "apt=100",
            vec![RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            }],
        ),
        ("video/ulpfec", 102, "", Vec::new()),
        (
            "video/flexfec-03",
            35,
            "repair-window=10000000",
            vec![
                RTCPFeedback {
                    typ: "goog-remb".to_owned(),
                    parameter: String::new(),
                },
                RTCPFeedback {
                    typ: "transport-cc".to_owned(),
                    parameter: String::new(),
                },
            ],
        ),
        (
            "video/rs-fec-cm256",
            36,
            "max-k=109;repair-window=10000000;rtx-as-source=1",
            vec![
                RTCPFeedback {
                    typ: "goog-remb".to_owned(),
                    parameter: String::new(),
                },
                RTCPFeedback {
                    typ: "transport-cc".to_owned(),
                    parameter: String::new(),
                },
            ],
        ),
    ] {
        media_engine
            .register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: mime_type.to_owned(),
                        clock_rate: 90_000,
                        channels: 0,
                        sdp_fmtp_line: fmtp.to_owned(),
                        rtcp_feedback,
                    },
                    payload_type,
                    ..Default::default()
                },
                RTPCodecType::Video,
            )
            .with_context(|| format!("register UU video codec {mime_type}/{payload_type}"))?;
    }
    Ok(())
}

pub(super) fn register_uu_header_extensions(media_engine: &mut MediaEngine) -> Result<()> {
    const AUDIO_EXTENSIONS: [&str; 4] = [
        "urn:ietf:params:rtp-hdrext:ssrc-audio-level",
        "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time",
        "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01",
        "urn:ietf:params:rtp-hdrext:sdes:mid",
    ];
    // Preserve the existing extensions and negotiate UU's new-picture marker.
    // The shared audio/video ID space requires the already-offered mixed form.
    const VIDEO_EXTENSIONS: [&str; 14] = [
        "urn:3gpp:video-orientation",
        "http://www.webrtc.org/experiments/rtp-hdrext/video-content-type",
        crate::media::video_color::COLOR_SPACE_URI,
        "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay",
        "urn:ietf:params:rtp-hdrext:toffset",
        "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time",
        "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01",
        "http://www.webrtc.org/experiments/rtp-hdrext/video-timing",
        "urn:ietf:params:rtp-hdrext:sdes:mid",
        "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id",
        "http://www.webrtc.org/experiments/rtp-hdrext/video-capture-index",
        "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id",
        VIDEO_IS_NEW_FRAME_URI,
        VIDEO_CAPTURE_STALL_MS_URI,
    ];
    for (kind, uris) in [
        (RTPCodecType::Audio, AUDIO_EXTENSIONS.as_slice()),
        (RTPCodecType::Video, VIDEO_EXTENSIONS.as_slice()),
    ] {
        for uri in uris {
            media_engine
                .register_header_extension(
                    RTCRtpHeaderExtensionCapability {
                        uri: (*uri).to_owned(),
                    },
                    kind,
                    None,
                )
                .with_context(|| format!("register UU RTP header extension {uri}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_kcp_dual_emit_parse_and_conflict() {
        let mut sdp = "v=0\r\na=group:BUNDLE 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=sctp-port:5000\r\n".to_owned();
        apply_uu_application_attributes_for_role(&mut sdp, "stream0", Some(2), Some(262_144))
            .unwrap();
        assert!(sdp.contains("a=x-uuremote-mix-kcp:2\r\n"));
        assert!(sdp.contains("a=x-transport-mix-kcp:2\r\n"));
        assert!(sdp.contains("a=max-message-size:262144\r\n"));
        assert_eq!(negotiated_mixed_kcp_version(&sdp).unwrap(), Some(2));

        // Clamp above local ceiling (524288)
        let mut sdp2 = "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=sctp-port:5000\r\n".to_owned();
        apply_uu_application_attributes_for_role(&mut sdp2, "s", Some(1), Some(1_048_576)).unwrap();
        assert!(sdp2.contains("a=max-message-size:524288\r\n"));
        assert_eq!(negotiated_mixed_kcp_version(&sdp2).unwrap(), Some(1));

        // Higher remote version downgrades to local max (2)
        assert_eq!(
            negotiated_mixed_kcp_version("a=x-transport-mix-kcp:3\r\n").unwrap(),
            Some(2)
        );
        // Zero disables KCP
        assert_eq!(
            negotiated_mixed_kcp_version("a=x-uuremote-mix-kcp:0\r\n").unwrap(),
            None
        );
        // Clamped equivalent higher versions (e.g. 2 vs 3) both downgrade to 2 cleanly
        assert_eq!(
            negotiated_mixed_kcp_version(
                "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=x-uuremote-mix-kcp:2\r\na=x-transport-mix-kcp:3\r\n"
            )
            .unwrap(),
            Some(2)
        );
        // Conflicting dual attributes (after clamping) rejected
        assert!(
            negotiated_mixed_kcp_version("a=x-uuremote-mix-kcp:1\r\na=x-transport-mix-kcp:2\r\n")
                .is_err()
        );
    }
}
