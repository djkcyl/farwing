//! RTP sequence, timing and RTCP feedback for a single Opus track.
use super::lock;
use bytes::Bytes;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use webrtc::rtcp::{
    packet::Packet as RtcpPacket,
    sender_report::SenderReport,
    source_description::{
        SdesType, SourceDescription, SourceDescriptionChunk, SourceDescriptionItem,
    },
};
use webrtc::{
    rtp::packet::Packet,
    rtp_transceiver::rtp_sender::RTCRtpSender,
    track::track_local::{TrackLocal, track_local_static_rtp::TrackLocalStaticRTP},
};
pub const RATE: u32 = 48_000;

fn description(ssrc: u32, track: &dyn TrackLocal) -> SourceDescription {
    SourceDescription {
        chunks: vec![SourceDescriptionChunk {
            source: ssrc,
            items: vec![SourceDescriptionItem {
                sdes_type: SdesType::SdesCname,
                text: Bytes::copy_from_slice(track.stream_id().as_bytes()),
            }],
        }],
    }
}

#[derive(Clone, Copy)]
struct SentClock {
    timestamp: u32,
    at: Instant,
    generation: u64,
    first: Instant,
}
#[derive(Default)]
pub struct AudioSender {
    loss: AtomicU32,
    pub sent: AtomicU64,
    pub reports: AtomicU64,
    octets: AtomicU64,
    sent_clock: Mutex<Option<SentClock>>,
}
impl AudioSender {
    pub fn reset_loss(&self) {
        self.loss.store(0, Ordering::Relaxed);
    }
    pub async fn feedback(&self, sender: Arc<RTCRtpSender>) {
        while let Ok((packets, _)) = sender.read_rtcp().await {
            let params = sender.get_parameters().await;
            for packet in packets {
                let reports = if let Some(p) = packet
                    .as_any()
                    .downcast_ref::<webrtc::rtcp::receiver_report::ReceiverReport>(
                ) {
                    &p.reports
                } else if let Some(p) = packet
                    .as_any()
                    .downcast_ref::<webrtc::rtcp::sender_report::SenderReport>()
                {
                    &p.reports
                } else {
                    continue;
                };
                for report in reports {
                    if params.encodings.iter().any(|e| e.ssrc == report.ssrc) {
                        self.loss.store(
                            (u32::from(report.fraction_lost) * 100 + 128) / 256,
                            Ordering::Relaxed,
                        );
                        self.reports.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    pub async fn send_reports(
        &self,
        wake_report: &Notify,
        stopped: &AtomicBool,
        current: impl Fn(u64) -> bool,
        connection: std::sync::Weak<webrtc::peer_connection::RTCPeerConnection>,
        sender: Arc<RTCRtpSender>,
    ) {
        let anchor = (Instant::now(), std::time::SystemTime::now());
        let mut epoch = None;
        let mut due = None;
        loop {
            let wake = wake_report.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            if stopped.load(Ordering::Acquire) {
                break;
            }
            let clock = (*lock(&self.sent_clock)).filter(|c| current(c.generation));
            match clock {
                Some(c) if epoch != Some(c.generation) => {
                    epoch = Some(c.generation);
                    due = Some(c.first + Duration::from_millis(2500));
                }
                None => {
                    epoch = None;
                    due = None;
                }
                _ => {}
            }
            let Some(deadline) = due else {
                wake.await;
                continue;
            };
            tokio::select! {
                _=&mut wake=>continue,
                _=tokio::time::sleep_until(deadline.into())=>{}
            }
            let Some(c) = (*lock(&self.sent_clock)).filter(|c| current(c.generation)) else {
                continue;
            };
            let Some(peer) = connection.upgrade() else {
                break;
            };
            let params = sender.get_parameters().await;
            let Some(encoding) = params.encodings.first() else {
                continue;
            };
            let now = Instant::now();
            let report = SenderReport {
                ssrc: encoding.ssrc,
                ntp_time: webrtc::rtp::extension::abs_send_time_extension::unix2ntp(
                    anchor.1 + anchor.0.elapsed(),
                ),
                rtp_time: c.timestamp.wrapping_add(
                    (now.duration_since(c.at).as_secs_f64() * f64::from(RATE)) as u32,
                ),
                packet_count: self.sent.load(Ordering::Relaxed) as u32,
                octet_count: self.octets.load(Ordering::Relaxed) as u32,
                ..Default::default()
            };
            let Some(track) = sender.track().await else {
                break;
            };
            let sdes = description(encoding.ssrc, track.as_ref());
            let packets: Vec<Box<dyn RtcpPacket + Send + Sync>> =
                vec![Box::new(report), Box::new(sdes)];
            if current(c.generation) {
                match peer.write_rtcp(&packets).await {
                    Ok(_) => tracing::debug!(
                        packets = self.sent.load(Ordering::Relaxed),
                        "audio sender report sent"
                    ),
                    Err(error) => tracing::debug!(%error,"audio sender report failed"),
                }
            }
            due = Some(Instant::now() + Duration::from_secs_f64(2.5 + rand::random::<f64>() * 5.0));
        }
    }

    pub fn loss(&self) -> u8 {
        self.loss.load(Ordering::Relaxed).min(100) as u8
    }

    pub fn packets(&self, track: Arc<TrackLocalStaticRTP>) -> OpusPackets<'_> {
        OpusPackets {
            sender: self,
            track,
            wall_clock: (Instant::now(), std::time::SystemTime::now()),
            sequence: rand::random(),
            origin: rand::random(),
        }
    }
}

pub struct OpusPackets<'a> {
    sender: &'a AudioSender,
    track: Arc<TrackLocalStaticRTP>,
    wall_clock: (Instant, std::time::SystemTime),
    sequence: u16,
    origin: u32,
}

pub struct OpusFrame {
    pub payload: Bytes,
    pub encoded_size: usize,
    pub timestamp: u32,
    pub captured: Instant,
    pub level: u8,
    pub marker: bool,
    pub generation: u64,
}

impl OpusPackets<'_> {
    pub async fn send(&mut self, frame: OpusFrame) -> anyhow::Result<bool> {
        let OpusFrame {
            payload,
            encoded_size,
            timestamp,
            captured,
            level,
            marker,
            generation,
        } = frame;
        let sequence = self.sequence;
        // A failed write may already have submitted the SRTP packet.
        self.sequence = self.sequence.wrapping_add(1);
        let packet = Packet {
            header: webrtc::rtp::header::Header {
                version: 2,
                marker,
                sequence_number: sequence,
                timestamp: self.origin.wrapping_add(timestamp),
                ..Default::default()
            },
            payload,
        };
        use webrtc::rtp::extension::{
            HeaderExtension, abs_send_time_extension::AbsSendTimeExtension,
            audio_level_extension::AudioLevelExtension,
        };
        let extensions = [
            HeaderExtension::AudioLevel(AudioLevelExtension {
                level,
                voice: false,
            }),
            HeaderExtension::AbsSendTime(AbsSendTimeExtension::new(
                self.wall_clock.1 + self.wall_clock.0.elapsed(),
            )),
        ];

        if self
            .track
            .write_rtp_with_extensions(&packet, &extensions)
            .await?
            == 0
        {
            return Ok(false);
        }
        self.sender.sent.fetch_add(1, Ordering::Relaxed);
        self.sender
            .octets
            .fetch_add(encoded_size as u64, Ordering::Relaxed);
        let mut clock = lock(&self.sender.sent_clock);
        let now = Instant::now();
        let first = clock
            .filter(|c| c.generation == generation)
            .map_or(now, |c| c.first);
        *clock = Some(SentClock {
            timestamp: packet.header.timestamp,
            at: captured,
            generation,
            first,
        });

        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sdes_matches_the_sdp_stream_on_each_track() {
        for name in ["audio_0", "audio_1"] {
            let track = TrackLocalStaticRTP::new(Default::default(), "track".into(), name.into());
            let sdes = description(42, &track);
            assert_eq!(sdes.chunks[0].source, 42);
            assert_eq!(sdes.chunks[0].items[0].text.as_ref(), name.as_bytes());
        }
    }
}
