//! Receive-only RTC connection to the forwarding server.
use super::ConnectionCore;
use crate::rtcp_timing::RtcpTiming;
use anyhow::{Context, Result};
use std::sync::Arc;
use std::time::Duration;
use webrtc::api::APIBuilder;
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::twcc::receiver::Receiver as TransportFeedbackReceiver;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;

/// The longest the offer waits for further candidates.
const GATHER_WAIT: Duration = Duration::from_millis(300);
/// After the first host candidate, the others (more interfaces) come within
/// this.
const HOST_SIBLINGS: Duration = Duration::from_millis(20);

/// `connection` reaches the forwarder from one of this computer's
/// addresses, not through a relay.
pub async fn reached_without_relay(connection: &RTCPeerConnection) -> bool {
    connection
        .sctp()
        .transport()
        .ice_transport()
        .get_selected_candidate_pair()
        .await
        .is_some_and(|pair| pair.local.typ != RTCIceCandidateType::Relay)
}

pub async fn open(
    ice_servers: Vec<RTCIceServer>,
    aggressive_punching: bool,
    video_tracks: usize,
    audio: bool,
) -> Result<(Arc<RTCPeerConnection>, RtcpTiming)> {
    let (media, registry, rtcp_timing) = super::receive::receiver_media(
        TransportFeedbackReceiver::builder().with_interval(Duration::from_millis(50)),
    )?;
    let api_rtc = APIBuilder::new()
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_setting_engine(ConnectionCore::settings(aggressive_punching))
        .build();
    let connection = Arc::new(
        api_rtc
            .new_peer_connection(RTCConfiguration {
                ice_servers,
                ..Default::default()
            })
            .await
            .context("create forwarder connection")?,
    );
    for _ in 0..video_tracks {
        connection
            .add_transceiver_from_kind(
                RTPCodecType::Video,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: Vec::new(),
                }),
            )
            .await?;
    }
    if audio {
        connection
            .add_transceiver_from_kind(
                RTPCodecType::Audio,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: Vec::new(),
                }),
            )
            .await?;
    }

    Ok((connection, rtcp_timing))
}

pub async fn offer(connection: &RTCPeerConnection, reached: bool) -> Result<String> {
    let host = Arc::new(tokio::sync::Notify::new());
    if reached {
        let host = Arc::clone(&host);
        connection.on_ice_candidate(Box::new(move |candidate| {
            if candidate.is_some_and(|c| c.typ == RTCIceCandidateType::Host) {
                host.notify_one();
            }
            Box::pin(async {})
        }));
    }
    let offer = connection.create_offer(None).await?;
    let mut gathered = connection.gathering_complete_promise().await;
    connection.set_local_description(offer).await?;
    // The forwarder answers checks from any address: host candidates
    // suffice, relayed ones need not be waited for (an unreachable
    // server would hold the offer back; without UDP to the forwarder the
    // join fails and the host sends directly). When the room's old
    // connection reached it without a relay, so will a host candidate.
    if reached {
        let _ = tokio::time::timeout(GATHER_WAIT, async {
            host.notified().await;
            tokio::time::sleep(HOST_SIBLINGS).await;
        })
        .await;
    } else {
        let _ = tokio::time::timeout(GATHER_WAIT, gathered.recv()).await;
    }
    let offer = connection
        .local_description()
        .await
        .context("missing forwarder offer")?
        .sdp;

    Ok(offer)
}
