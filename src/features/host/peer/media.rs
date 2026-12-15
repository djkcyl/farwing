//! Capture ownership and cancellation for one authorized desktop stream.
use super::Published;
use super::capture_worker::capture_loop;
use crate::features::host::{Lease, VideoConfig, capture, lock};
use crate::i18n::t;
use crate::media::encoding::Encoded;
use crate::media::publish::{
    format::Negotiated,
    recovery::{Inbox, TrackFeedback},
    sending::{Owner, Sending, Timeline, spawn_feedback, spawn_reports, spawn_sending},
};
use anyhow::Result;
use farwing_net::send::{SendError, Transport, VideoTrack, hevc::PayloadError};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::{peer_connection::RTCPeerConnection, rtp_transceiver::rtp_sender::RTCRtpSender};

impl Owner for Lease {
    fn requested(&self) -> bool {
        Lease::requested(self)
    }

    fn fail(&self, error: SendError) {
        let text = &t().features;
        let message = match error {
            SendError::Packetize(error) => {
                let reason = match error.downcast_ref::<PayloadError>() {
                    Some(PayloadError::TooSmall) => text.host_hevc_payload_too_small,
                    Some(PayloadError::InvalidHeader) => text.host_hevc_nal_header_invalid,
                    Some(PayloadError::PacketType) => text.host_hevc_rtp_packet_type,
                    Some(PayloadError::NoNal) => text.host_hevc_no_nal,
                    None => &error.to_string(),
                };
                (text.peer_packetize_failed)(reason)
            }
            SendError::Write(error) => (text.peer_send_failed)(&error.to_string()),
        };
        Lease::fail(self, message);
    }

    fn frame(&self) {
        Lease::frame(self);
    }
}

pub(super) struct Worker {
    cancel: CancellationToken,
    source_missing: Arc<AtomicBool>,
    first_frame: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    capture: Option<std::thread::JoinHandle<()>>,
}
impl Worker {
    pub(super) fn spawn(
        index: usize,
        capture_index: u16,
        timeline: Arc<Timeline>,
        connection: Arc<RTCPeerConnection>,
        track: Arc<VideoTrack>,
        sender: Arc<RTCRtpSender>,
        source: capture::Source,
        handle: Lease,
        cancel: CancellationToken,
        connected: Arc<AtomicBool>,
        business_ready: Arc<super::screens::Ready>,
        config: Arc<Mutex<VideoConfig>>,
        negotiated: Arc<Negotiated>,
        transport: Transport,
        publication: tokio::sync::watch::Sender<Published>,
        pointer: Arc<Mutex<Option<crate::platform::windows::cursor_shape::Snapshot>>>,
        recovery: Arc<Inbox>,
        forwarded: Arc<crate::features::host::forwarding::Flags>,
    ) -> Result<Self> {
        let worker_started = Instant::now();
        let track_feedback = Arc::new(TrackFeedback::default());
        let sent_feedback = track_feedback.clone();
        let keyframe = Arc::new(AtomicBool::new(true));
        let capture_clock = timeline.started;
        let reports = spawn_reports(
            index,
            &timeline,
            sender.clone(),
            Arc::downgrade(&connection),
            cancel.clone(),
            handle.clone(),
            connected.clone(),
        );
        let feedback = spawn_feedback(
            index,
            sender.clone(),
            transport.clone(),
            cancel.clone(),
            recovery,
            track_feedback.clone(),
            keyframe.clone(),
        );
        // A frame must be consumed before capturing another. There is no historical frame backlog.
        let (frames_tx, frames) = mpsc::channel::<Encoded>(1);
        let owner_cancel = cancel.clone();
        let owner_handle = handle.clone();
        let owner_keyframe = keyframe.clone();
        let owner_transport = transport.clone();
        let failed_publication = publication.clone();
        let sending_formats = negotiated.clone();
        let sending_keyframe = keyframe.clone();
        let source_missing = Arc::new(AtomicBool::new(false));
        let missing = source_missing.clone();
        let capture = std::thread::Builder::new()
            .name("host-video".into())
            .spawn(move || {
                let result = capture_loop(
                    source,
                    owner_handle.clone(),
                    owner_cancel.clone(),
                    connected,
                    business_ready,
                    config,
                    owner_keyframe,
                    frames_tx,
                    capture_clock,
                    owner_transport,
                    negotiated,
                    publication,
                    pointer.clone(),
                    track_feedback,
                    forwarded,
                    index,
                );
                *lock(&pointer) = None;
                if let Err(error) = result {
                    if owner_cancel.is_cancelled() || !owner_handle.requested() {
                        return;
                    }
                    missing.store(error.is::<capture::SourceGone>(), Ordering::Release);
                    let message = (t().features.peer_capture_stopped)(&format!("{error:#}"));
                    failed_publication.send_modify(|state| {
                        state.capturing = false;
                        state.visible = false;
                        state.encoder = None;
                    });
                    owner_handle.video(None);
                    owner_handle.fail(message);
                    owner_cancel.cancel();
                }
            })
            .map_err(|e| {
                cancel.cancel();
                e
            })?;
        let send_cancel = cancel.clone();
        let send_handle = handle.clone();
        let first_frame = Arc::new(AtomicBool::new(false));
        let sent_first_frame = first_frame.clone();
        let sending = spawn_sending(
            Sending {
                index,
                capture_index,
                timeline,
                track,
                extension_sender: sender.clone(),
                sending_formats,
                sending_keyframe,
                transport,
                send_handle,
                sent_feedback,
                send_cancel,
                sent_first_frame,
                worker_started,
                encrypt: None,
            },
            frames,
        );

        Ok(Self {
            cancel,
            source_missing,
            first_frame,
            tasks: vec![reports, feedback, sending],
            capture: Some(capture),
        })
    }
    pub(super) async fn close(mut self) {
        self.cancel.cancel();
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        if let Some(owner) = self.capture.take() {
            let _ = tokio::task::spawn_blocking(move || owner.join()).await;
        }
    }
    pub(super) fn source_missing(&self) -> bool {
        self.source_missing.load(Ordering::Acquire)
    }
    pub(super) fn has_frame(&self) -> bool {
        self.first_frame.load(Ordering::Acquire) && !self.ended()
    }
    pub(super) fn ended(&self) -> bool {
        self.cancel.is_cancelled()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.cancel();
        for task in &self.tasks {
            task.abort();
        }
        if let Some(owner) = self.capture.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || {
                    let _ = owner.join();
                });
            } else {
                let _ = owner.join();
            }
        }
    }
}
