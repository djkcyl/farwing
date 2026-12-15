//! Pictures in a voice channel (`docs/protocol/chat-design.md` §8): each
//! watched camera or screen's packets put back in order (lost ones come
//! again from the forwarder, or a keyframe is asked for), made into frames,
//! opened in end-to-end channels, decoded on the window's graphics adapter
//! and drawn into a shared texture the window shows
//! through the same backend as the local preview.

use crate::media::frame_crypto::{Codec, Decryptor};
pub(crate) use crate::platform::voice_video::Picture;
use crate::platform::voice_video::decode_loop;
use farwing_net::rtc::voice::{VideoFrames, recover_rtx};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp::packet::Packet;
use webrtc::track::track_remote::TrackRemote;

/// Keyframes are asked for at most this often.
const KEYFRAME_ASK: Duration = Duration::from_millis(500);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What a watched track brought (`dev voice`).
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct PictureStats {
    pub participant: u32,
    pub kind: String,
    pub frames: u64,
    pub width: u32,
    pub height: u32,
}

struct Feed {
    picture: Arc<Mutex<Option<Picture>>>,
    frames: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

/// The tracks this device watches, by participant and kind.
#[derive(Clone, Default)]
pub(crate) struct Pictures(Arc<Mutex<HashMap<(u32, String), Feed>>>);

impl Pictures {
    /// Starts showing `track` (`participant`'s `kind`); `decryptor` opens
    /// its frames in an end-to-end channel.
    pub(crate) fn receive(
        &self,
        participant: u32,
        kind: &str,
        track: Arc<TrackRemote>,
        decryptor: Option<Arc<Mutex<Decryptor>>>,
        pc: Weak<RTCPeerConnection>,
    ) {
        let picture: Arc<Mutex<Option<Picture>>> = Arc::default();
        let frames = Arc::new(AtomicU64::new(0));
        let wants_keyframe = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, bool)>(4);
        {
            let (picture, frames, wants_keyframe) = (Arc::clone(&picture), Arc::clone(&frames), Arc::clone(&wants_keyframe));
            let large = kind != farwing_protocol::chat::track::CAM_LO;
            let spawned = std::thread::Builder::new().name("voice-picture".into()).spawn(move || {
                if let Err(e) = decode_loop(&rx, &picture, &frames, &wants_keyframe, large) {
                    tracing::warn!(error = %format!("{e:#}"), "voice picture decoding stopped");
                }
            });
            if spawned.is_err() {
                return;
            }
        }
        tracing::info!(participant, kind, "voice picture track");
        let task = tokio::spawn(receive_loop(track, tx, decryptor, pc, wants_keyframe));
        let old = lock(&self.0).insert(
            (participant, kind.to_owned()),
            Feed {
                picture,
                frames,
                task,
            },
        );
        if let Some(old) = old {
            old.task.abort();
        }
    }

    pub(crate) fn picture(&self, participant: u32, kind: &str) -> Option<Picture> {
        let feeds = lock(&self.0);
        let feed = feeds.get(&(participant, kind.to_owned()))?;
        *lock(&feed.picture)
    }

    /// `participant` is gone.
    pub(crate) fn forget(&self, participant: u32) {
        lock(&self.0).retain(|(p, _), feed| {
            if *p == participant {
                feed.task.abort();
            }
            *p != participant
        });
    }

    pub(crate) fn stats(&self) -> Vec<PictureStats> {
        let mut out: Vec<PictureStats> = lock(&self.0)
            .iter()
            .map(|((participant, kind), feed)| {
                let picture = lock(&feed.picture).unwrap_or_default();
                PictureStats {
                    participant: *participant,
                    kind: kind.clone(),
                    frames: feed.frames.load(Ordering::Relaxed),
                    width: picture.width,
                    height: picture.height,
                }
            })
            .collect();
        out.sort_by(|a, b| (a.participant, &a.kind).cmp(&(b.participant, &b.kind)));
        out
    }

    pub(crate) fn close(&self) {
        for (_, feed) in lock(&self.0).drain() {
            feed.task.abort();
        }
    }
}

fn keyframe(frame: &[u8]) -> bool {
    crate::media::video_format::annex_b_units(frame)
        .iter()
        .any(|unit| unit.first().is_some_and(|b| b & 0x1F == 5))
}

async fn receive_loop(
    track: Arc<TrackRemote>,
    frames: SyncSender<(Vec<u8>, bool)>,
    decryptor: Option<Arc<Mutex<Decryptor>>>,
    pc: Weak<RTCPeerConnection>,
    wants_keyframe: Arc<AtomicBool>,
) {
    let ssrc = track.ssrc();
    let payload_type = track.payload_type();
    // Repairs: the original packet inside each retransmission.
    let (repaired_tx, mut repaired) = tokio::sync::mpsc::channel::<Packet>(256);
    let rtx = {
        let track = Arc::clone(&track);
        tokio::spawn(async move {
            while let Ok((packet, _)) = track.read_rtx().await {
                let Some(packet) = recover_rtx(packet, payload_type, ssrc) else {
                    continue;
                };
                if repaired_tx.send(packet).await.is_err() {
                    break;
                }
            }
        })
    };
    let mut video = VideoFrames::default();
    let mut need_keyframe = true;
    let mut asked: Option<Instant> = None;
    let mut done = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    'receive: loop {
        let packet = tokio::select! {
            read = track.read_rtp() => match read {
                Ok((packet, _)) => Some(packet),
                Err(_) => break,
            },
            Some(packet) = repaired.recv() => Some(packet),
            _ = tick.tick() => None,
        };
        let now = Instant::now();
        if video.poll(packet, now, &mut done) {
            need_keyframe = true;
        }
        for frame in done.drain(..) {
            let frame = match &decryptor {
                Some(d) => match lock(d).decrypt(Codec::H264, &frame) {
                    Ok(opened) => opened,
                    Err(_) => {
                        need_keyframe = true;
                        continue;
                    }
                },
                None => frame,
            };
            let key = keyframe(&frame);
            if need_keyframe && !key {
                continue;
            }
            match frames.try_send((frame, key)) {
                Ok(()) => need_keyframe &= !key,
                // The decoder is behind: start again from a keyframe.
                Err(TrySendError::Full(_)) => need_keyframe = true,
                Err(TrySendError::Disconnected(_)) => break 'receive,
            }
        }
        if wants_keyframe.swap(false, Ordering::AcqRel) {
            need_keyframe = true;
        }
        if need_keyframe && asked.is_none_or(|at| now.duration_since(at) >= KEYFRAME_ASK) {
            asked = Some(now);
            if let Some(pc) = pc.upgrade() {
                let _ = pc
                    .write_rtcp(&[Box::new(PictureLossIndication {
                        sender_ssrc: 0,
                        media_ssrc: ssrc,
                    })])
                    .await;
            }
        }
    }
    rtx.abort();
}
