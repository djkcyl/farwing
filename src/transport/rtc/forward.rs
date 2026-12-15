//! Routes keyframe requests to the active forwarder while the session switches sources.
use super::{IceServer, SessionWorkers, std_mutex_lock, tracks::VideoTrackRegistry};
use crate::media::frame_crypto::Decryptor;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use tokio_util::sync::CancellationToken;
use webrtc::peer_connection::RTCPeerConnection;

/// What a forwarded connection needs from the host connection.
#[derive(Clone)]
pub(crate) struct HostSide {
    pub workers: Weak<SessionWorkers>,
    pub stop: CancellationToken,
    pub ice_servers: Vec<IceServer>,
    pub tracks: VideoTrackRegistry,
    /// Round trip to the host measured on the host connection.
    pub rtt_micros: Arc<AtomicU64>,
}

pub(crate) struct Active {
    /// This viewer's connection number (from 1): its leg on the forwarder
    /// and the picture's source.
    pub number: u32,
    pub room: String,
    pub tracks: Vec<(u32, String)>,
    /// The forwarder's sound track; empty when the sound stays direct.
    pub audio: String,
    /// End-to-end mode: the frame keys.
    pub decrypt: Option<Arc<StdMutex<Decryptor>>>,
    pub connection: Arc<RTCPeerConnection>,
    pub stop: CancellationToken,
    /// Forwarder SSRC of each forwarded track, by this viewer's track index.
    pub ssrcs: Arc<StdMutex<BTreeMap<i32, u32>>>,
}

/// The forwarded part of a viewer connection.
#[derive(Default)]
pub(crate) struct Forwarding {
    pub active: StdMutex<Option<Active>>,
    /// Connections opened so far.
    pub opened: std::sync::atomic::AtomicU32,
}

impl Forwarding {
    /// Where a keyframe request for the track at `index` goes while it is
    /// forwarded: the forwarder connection and the track's SSRC there.
    pub(super) fn keyframe_target(&self, index: i32) -> Option<(Arc<RTCPeerConnection>, u32)> {
        let active = std_mutex_lock(&self.active);
        let active = active.as_ref()?;
        let ssrc = *std_mutex_lock(&active.ssrcs).get(&index)?;
        Some((active.connection.clone(), ssrc))
    }

    pub fn take(&self) -> Option<Active> {
        std_mutex_lock(&self.active).take()
    }
}
