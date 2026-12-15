//! A publishing role supplies its track, stop condition, feedback routing and optional cipher.
use super::parameters::{NETWORK_FLOOR, STARTUP_CEILING};
use super::recovery::{Inbox, TrackFeedback};
use crate::media::encoding::Codec;
use crate::media::frame_crypto::{Codec as Wire, Encryptor};
use crate::platform::deadline::Timer;
use farwing_net::send::{self, Bounds, Config, SealFrame, Transport};
pub(crate) use farwing_net::send::{Owner, Sending, Timeline, spawn_reports, spawn_sending};
use std::sync::{Arc, Mutex, atomic::AtomicBool};
use tokio_util::sync::CancellationToken;
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;

pub(crate) fn transport(
    requested: Arc<dyn Fn() -> bool + Send + Sync>,
    cancel: CancellationToken,
    bounds: Bounds,
) -> Transport {
    Transport::for_owner(
        requested,
        cancel,
        bounds,
        Config {
            network_floor: NETWORK_FLOOR,
            startup_ceiling: STARTUP_CEILING,
            probe_timer: Some(|wake| Ok(Box::new(Timer::new(wake)?))),
        },
    )
}

pub(crate) type Cipher = Arc<Mutex<Encryptor>>;

pub(crate) fn seal_frame(cipher: Cipher) -> SealFrame {
    Box::new(move |codec, data| {
        let codec = match codec {
            Codec::H264 => Wire::H264,
            Codec::H265 => Wire::H265,
            Codec::Av1 => Wire::Av1,
        };
        cipher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .encrypt(codec, data)
    })
}

/// The sender's SSRC can change after renegotiation. Retire all its
/// registrations together when the RTCP reader exits or is cancelled.
struct Registration {
    inbox: Arc<Inbox>,
    track: Arc<TrackFeedback>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.inbox.unregister(&self.track);
    }
}

pub(crate) fn spawn_feedback(
    index: usize,
    sender: Arc<RTCRtpSender>,
    transport: Transport,
    cancel: CancellationToken,
    inbox: Arc<Inbox>,
    feedback: Arc<TrackFeedback>,
    request_keyframe: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    let registration = Registration {
        inbox,
        track: feedback.clone(),
    };
    send::spawn_feedback(
        index,
        sender,
        transport,
        cancel,
        move |ssrc| {
            registration
                .inbox
                .register(ssrc, index, &registration.track)
        },
        feedback,
        request_keyframe,
    )
}
