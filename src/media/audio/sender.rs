//! Encode each audio direction from its own captured PCM and negotiated settings.
use super::encoder::{Config as Encoding, create_encoder as make_encoder};
use bytes::Bytes;
use crossbeam_queue::ArrayQueue;
pub(crate) use farwing_net::send::audio::RATE;
use farwing_net::send::audio::{AudioSender, OpusFrame};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use webrtc::{
    rtp_transceiver::rtp_sender::RTCRtpSender,
    track::track_local::track_local_static_rtp::TrackLocalStaticRTP,
};
pub(crate) const BLOCK: usize = 480;
pub(crate) struct Frame {
    pub samples: [f32; BLOCK * 2],
    pub timestamp: u32,
    pub generation: u64,
    pub created: Instant,
}
pub(crate) trait Source: Send + Sync {
    fn current(&self, generation: u64) -> bool;
    fn stopped(&self) -> &AtomicBool;
    fn encoding(&self) -> Option<Encoding>;
    fn frames(&self) -> &ArrayQueue<Frame>;
    fn wake(&self) -> &Notify;
    fn report_wake(&self) -> &Notify;
    fn fault(&self, error: String);
    fn send_error(&self, error: String);
    /// The frame as sent: encrypted for end-to-end forwarding, else `None`.
    fn seal(&self, _frame: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }
}
#[derive(Default)]
pub(crate) struct Transmitter {
    pub rtp: AudioSender,
}

impl Transmitter {
    pub(crate) async fn send_reports(
        &self,
        source: &impl Source,
        connection: std::sync::Weak<webrtc::peer_connection::RTCPeerConnection>,
        sender: Arc<RTCRtpSender>,
    ) {
        self.rtp
            .send_reports(
                source.report_wake(),
                source.stopped(),
                |generation| source.current(generation),
                connection,
                sender,
            )
            .await;
    }
    pub(crate) async fn send(&self, source: &impl Source, track: Arc<TrackLocalStaticRTP>) {
        let mut packets = self.rtp.packets(Arc::clone(&track));
        let mut generation = u64::MAX;
        let mut encoder = None;
        let mut encoding: Option<Encoding> = None;
        let mut pcm = Vec::with_capacity(RATE as usize * 2 * 120 / 1000);
        let mut first_timestamp = 0;
        let mut first_capture = Instant::now();
        let mut next_timestamp = 0;
        let mut marker = true;
        let mut output = [0u8; super::encoder::MAX_PACKET];
        loop {
            let wake = source.wake().notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            if source.stopped().load(Ordering::Acquire) {
                break;
            }
            let Some(frame) = source.frames().pop() else {
                wake.await;
                continue;
            };
            if !source.current(frame.generation)
                || frame.created.elapsed() > Duration::from_millis(100)
            {
                continue;
            }
            let next_encoding = source.encoding();
            if generation != frame.generation
                || !encoding
                    .zip(next_encoding)
                    .is_some_and(|(old, new)| old.same_stream(new))
            {
                generation = frame.generation;
                encoding = next_encoding;
                let Some(config) = encoding else {
                    continue;
                };
                encoder = match make_encoder(config) {
                    Ok(e) => Some(e),
                    Err(e) => {
                        source.fault((crate::i18n::t().session.audio_encoder_init_failed)(
                            &format!("{e:?}"),
                        ));
                        None
                    }
                };
                pcm.clear();
                marker = true;
            } else if encoding != next_encoding {
                let Some(config) = next_encoding else {
                    continue;
                };
                if let Some(encoder) = encoder.as_mut() {
                    if let Err(error) =
                        encoder.set_bitrate(opusic_c::Bitrate::Value(config.bitrate))
                    {
                        source.fault((crate::i18n::t().session.audio_bitrate_failed)(&format!(
                            "{error:?}"
                        )));
                        continue;
                    }
                }
                encoding = Some(config);
            }
            let (Some(config), Some(encoder)) = (encoding, encoder.as_mut()) else {
                continue;
            };
            if !pcm.is_empty() && frame.timestamp != next_timestamp {
                pcm.clear();
                marker = true;
            }
            if pcm.is_empty() {
                first_timestamp = frame.timestamp;
                first_capture = frame.created;
            }
            next_timestamp = frame.timestamp.wrapping_add(BLOCK as u32);
            if config.stereo {
                pcm.extend_from_slice(&frame.samples);
            } else {
                pcm.extend(frame.samples.chunks_exact(2).map(|p| (p[0] + p[1]) * 0.5));
            }
            let channels = if config.stereo { 2 } else { 1 };
            if pcm.len() < RATE as usize * config.packet_ms as usize / 1000 * channels {
                continue;
            }
            let loss = self.rtp.loss();
            let encoded = encoder
                .set_packet_loss(loss)
                .and_then(|_| encoder.encode_float_to_slice(&pcm, &mut output));
            let rms = (pcm.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>()
                / pcm.len().max(1) as f64)
                .sqrt();
            let level = if rms > 0.0 {
                (-20.0 * rms.log10()).round().clamp(0.0, 127.0) as u8
            } else {
                127
            };
            pcm.clear();
            let length = match encoded {
                Ok(n) => n,
                Err(e) => {
                    source.fault((crate::i18n::t().session.audio_encode_failed)(&format!(
                        "{e:?}"
                    )));
                    continue;
                }
            };
            if !source.current(generation) || track.all_binding_paused().await {
                marker = true;
                continue;
            }
            let payload = match source.seal(&output[..length]) {
                Ok(Some(sealed)) => Bytes::from(sealed),
                Ok(None) => Bytes::copy_from_slice(&output[..length]),
                Err(error) => {
                    tracing::debug!(%error, "audio frame not encrypted");
                    continue;
                }
            };
            let frame = OpusFrame {
                payload,
                encoded_size: length,
                timestamp: first_timestamp,
                captured: first_capture,
                generation,
                level,
                marker,
            };
            match packets.send(frame).await {
                Ok(true) => {
                    source.report_wake().notify_one();
                    marker = false;
                }
                Ok(_) => marker = true,
                Err(e) => {
                    source.send_error((crate::i18n::t().session.audio_send_failed)(&e.to_string()));
                    marker = true;
                }
            }
        }
    }
}
