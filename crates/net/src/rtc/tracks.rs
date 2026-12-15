//! Encoded frames and per-track ownership of decode feedback.
use super::receive::ReceiveStats;
use crate::video_receiver::VideoDecodeResult;
use bytes::Bytes;
use farwing_codec::Codec as VideoCodec;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

/// Which connection's frames of a track reach the decoder: the host's
/// (source 0) or forwarder connection n's (source n). Two may carry the
/// track for a while; the one wanted takes over at its first keyframe, so
/// the picture never waits for a switch.
pub struct PicturePath {
    shown: AtomicU64,
    wanted: AtomicU64,
    changed: watch::Sender<u64>,
    /// The track's statistics: whether a switch is pending (the viewer
    /// covers a picture held by one).
    performance: Arc<dyn ReceiveStats>,
}

impl PicturePath {
    pub fn new(performance: Arc<dyn ReceiveStats>) -> Self {
        Self {
            shown: AtomicU64::new(0),
            wanted: AtomicU64::new(0),
            changed: watch::channel(0).0,
            performance,
        }
    }

    /// Source `source`'s frames should be shown.
    pub fn want(&self, source: u64) {
        self.wanted.store(source, Ordering::Release);
        self.performance
            .set_switch_pending(self.shown.load(Ordering::Acquire) != source);
    }

    /// The source whose frames are shown now.
    pub fn shown(&self) -> u64 {
        self.shown.load(Ordering::Acquire)
    }

    /// Follows which source's frames are shown.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Whether a frame from `source` may go on: its picture is shown, or it
    /// is a keyframe of the wanted source (which [`Self::admit`] lets take
    /// over).
    pub fn admissible(&self, source: u64, keyframe: bool) -> bool {
        self.shown.load(Ordering::Acquire) == source
            || (keyframe && self.wanted.load(Ordering::Acquire) == source)
    }

    /// Whether a frame from `source` goes on to the decoder; a keyframe of
    /// the wanted one takes over.
    pub fn admit(&self, source: u64, keyframe: bool) -> bool {
        let shown = self.shown.load(Ordering::Acquire);
        if shown == source {
            return true;
        }
        if !keyframe || self.wanted.load(Ordering::Acquire) != source {
            return false;
        }
        if self
            .shown
            .compare_exchange(shown, source, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            tracing::info!(source, "the picture comes through another connection now");
            self.performance.set_switch_pending(false);
            self.changed.send_replace(source);
        }
        true
    }

    /// Whether `source`'s frames are shown or should be: only then does it
    /// ask for keyframes.
    pub fn needed(&self, source: u64) -> bool {
        self.shown.load(Ordering::Acquire) == source
            || self.wanted.load(Ordering::Acquire) == source
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum VideoReceiverFeedback {
    DecoderFinished {
        frame_id: i64,
        result: VideoDecodeResult,
    },
    DecodeTiming {
        duration: Duration,
        finished_at: Instant,
    },
}

#[derive(Clone, Debug)]
pub struct EncodedVideoFrame {
    pub completion: DecodeCompletion,
    pub frame_id: i64,
    pub data: Bytes,
    pub rtp_timestamp: u32,
    pub received_at: Instant,
    pub assembled_at: Instant,
    pub keyframe: bool,
    pub video_capture_index: Option<u16>,
    pub is_new_picture: Option<bool>,
    pub frame_meta: Option<crate::frame_meta::FrameMeta>,
    pub sender_timing: FrameSenderTiming,
    pub codec: VideoCodec,
    pub parameter_format: Option<crate::video_format::VideoFormatSignature>,
    pub color_space: Option<crate::video_color::VideoColorSpace>,
}

/// A receive-stream admission follows its frame through queueing and decoder
/// ownership. Dropping the last copy without a Decode result retires it too.
#[derive(Clone, Debug)]
pub struct DecodeCompletion(Arc<DecodeCompletionState>);

#[derive(Debug)]
struct DecodeCompletionState {
    frame_id: i64,
    feedback: mpsc::UnboundedSender<VideoReceiverFeedback>,
    completed: AtomicBool,
}

impl DecodeCompletion {
    pub(super) fn new(
        frame_id: i64,
        feedback: mpsc::UnboundedSender<VideoReceiverFeedback>,
    ) -> Self {
        Self(Arc::new(DecodeCompletionState {
            frame_id,
            feedback,
            completed: AtomicBool::new(false),
        }))
    }

    pub fn timer(&self) -> DecodeTimer {
        DecodeTimer {
            submitted_at: Instant::now(),
            feedback: self.0.feedback.clone(),
        }
    }

    pub fn complete(&self, result: VideoDecodeResult) {
        self.0.complete(result);
    }
}

/// Hardware output may outlive admission, and a forwarded frame can use
/// the same decoder as a direct frame. Time it on its originating receiver.
pub struct DecodeTimer {
    pub submitted_at: Instant,
    feedback: mpsc::UnboundedSender<VideoReceiverFeedback>,
}

impl DecodeTimer {
    pub fn finish(self, finished_at: Instant) {
        let _ = self.feedback.send(VideoReceiverFeedback::DecodeTiming {
            duration: finished_at.saturating_duration_since(self.submitted_at),
            finished_at,
        });
    }
}

impl DecodeCompletionState {
    fn complete(&self, result: VideoDecodeResult) {
        if !self.completed.swap(true, Ordering::AcqRel) {
            let _ = self.feedback.send(VideoReceiverFeedback::DecoderFinished {
                frame_id: self.frame_id,
                result,
            });
        }
    }
}

impl Drop for DecodeCompletionState {
    fn drop(&mut self) {
        self.complete(VideoDecodeResult::Uninitialized);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FrameSenderTiming {
    pub capture_at: Option<Instant>,
    pub capture_delay: Option<Duration>,
    pub encode_delay: Option<Duration>,
    pub pacer_delay: Option<Duration>,
    pub sending_delay: Option<Duration>,
    pub transport_delay: Option<Duration>,
}

#[derive(Clone)]
pub enum VideoFrameSink {
    Async(mpsc::UnboundedSender<EncodedVideoFrame>),
    Unbounded {
        sender: mpsc::UnboundedSender<EncodedVideoFrame>,
        wake: std::thread::Thread,
    },
}

impl VideoFrameSink {
    pub(super) fn send(&self, frame: EncodedVideoFrame) -> bool {
        match self {
            Self::Async(sender) => sender.send(frame).is_ok(),
            Self::Unbounded { sender, wake } => {
                let sent = sender.send(frame).is_ok();
                if sent {
                    wake.unpark();
                }
                sent
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_survives_admission_and_goes_to_the_original_receiver() {
        let (host, mut host_rx) = mpsc::unbounded_channel();
        let (relay, mut relay_rx) = mpsc::unbounded_channel();
        let direct = DecodeCompletion::new(1, host);
        let forwarded = DecodeCompletion::new(1, relay);
        let timer = forwarded.timer();
        forwarded.complete(VideoDecodeResult::Decoded);
        drop(forwarded);
        assert!(matches!(
            relay_rx.try_recv(),
            Ok(VideoReceiverFeedback::DecoderFinished { .. })
        ));
        let duration = Duration::from_millis(9);
        let finish = timer.submitted_at + duration;
        timer.finish(finish);
        assert!(
            matches!(relay_rx.try_recv(), Ok(VideoReceiverFeedback::DecodeTiming {
            duration: measured, finished_at,
        }) if measured == duration && finished_at == finish)
        );
        assert!(host_rx.try_recv().is_err());
        drop(direct);
    }

    #[test]
    fn one_decode_result_even_with_multiple_sinks() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let frame = DecodeCompletion::new(14, tx.clone());
        let other = frame.clone();
        frame.complete(VideoDecodeResult::Decoded);
        other.complete(VideoDecodeResult::Error);
        drop((frame, other));
        assert!(matches!(
            rx.try_recv(),
            Ok(VideoReceiverFeedback::DecoderFinished {
                frame_id: 14,
                result: VideoDecodeResult::Decoded,
            })
        ));
        assert!(rx.try_recv().is_err());

        let frame = DecodeCompletion::new(15, tx);
        let last = frame.clone();
        drop(frame);
        assert!(rx.try_recv().is_err());
        drop(last);
        assert!(matches!(
            rx.try_recv(),
            Ok(VideoReceiverFeedback::DecoderFinished {
                frame_id: 15,
                result: VideoDecodeResult::Uninitialized,
            })
        ));
        assert!(rx.try_recv().is_err());
    }
}
