//! Loopback peer for the public controller integration test.
use anyhow::{Context, Result, ensure};
use farwing_client_core::media::desktop_tracks;
use farwing_codec::encoder::{Config, Encoder};
use farwing_codec::{Codec, Format};
use farwing_net::rtc::{ConnectionCore, negotiation};
use rtp::codecs::h264::H264Payloader;
use rtp::header::Header;
use rtp::packet::Packet;
use rtp::packetizer::Payloader;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::TrackLocalWriter;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

pub async fn prepare() -> Result<(ConnectionCore, Arc<TrackLocalStaticRTP>)> {
    let mut media = MediaEngine::default();
    negotiation::register_codecs(&mut media)?;
    negotiation::register_header_extensions(&mut media)?;
    let (settings, nat) = ConnectionCore::loopback_settings();
    let core =
        ConnectionCore::new(media, Registry::new(), settings, Default::default(), nat).await?;
    for id in [desktop_tracks::AUDIO, desktop_tracks::MICROPHONE] {
        let audio = TrackLocalStaticRTP::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.into(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;stereo=1;useinbandfec=1".into(),
                ..Default::default()
            },
            id.into(),
            id.into(),
        );
        core.connection.add_track(Arc::new(audio)).await?;
    }
    let video = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.into(),
            clock_rate: 90_000,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                .into(),
            ..Default::default()
        },
        desktop_tracks::VIDEO[0].into(),
        desktop_tracks::VIDEO[0].into(),
    ));
    core.connection.add_track(video.clone()).await?;
    Ok((core, video))
}

pub async fn answer(core: &ConnectionCore, offer: String) -> Result<String> {
    let version = negotiation::negotiated_mixed_kcp_version(&offer)?.context("missing FCT")?;
    core.connection
        .set_remote_description(RTCSessionDescription::offer(offer.clone())?)
        .await?;
    core.remote_description_installed(&offer).await;
    core.answer(&desktop_tracks::answer_streams(), Some(version))
        .await
}

pub async fn send_video(track: Arc<TrackLocalStaticRTP>) -> Result<()> {
    let payloads = {
        let mut encoder = Encoder::new(Config {
            width: 64,
            height: 64,
            format: Format {
                codec: Codec::H264,
                chroma: 1,
                depth: 8,
            },
            fps: 30,
            bitrate: 1_000_000,
        })?;
        let cancel = Arc::new(AtomicBool::new(false));
        encoder.prepare(&[128; 64 * 64 * 4], 64 * 4, &cancel)?;
        let frame = encoder.encode(0, true, &cancel)?.context("no test frame")?;
        ensure!(frame.keyframe);
        H264Payloader::default().payload(1_200, &frame.data.into())?
    };
    ensure!(!payloads.is_empty());
    let mut tick = tokio::time::interval(Duration::from_secs_f64(1.0 / 30.0));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sequence_number = 1u16;
    let mut timestamp = 3_000u32;
    loop {
        tick.tick().await;
        for (index, payload) in payloads.iter().enumerate() {
            let packet = Packet {
                header: Header {
                    version: 2,
                    marker: index + 1 == payloads.len(),
                    sequence_number,
                    timestamp,
                    ..Default::default()
                },
                payload: payload.clone(),
            };
            track.write_rtp(&packet).await?;
            sequence_number = sequence_number.wrapping_add(1);
        }
        timestamp = timestamp.wrapping_add(3_000);
    }
}
