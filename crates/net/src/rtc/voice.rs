//! Voice-channel downlink and the H.264 packet path used for channel and call video.
use anyhow::Result;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::rtp::codecs::h264::H264Packet;
use webrtc::rtp::packet::Packet;
use webrtc::rtp::packetizer::Depacketizer;

pub async fn open_downlink(ice_servers: Vec<RTCIceServer>) -> Result<Arc<RTCPeerConnection>> {
    let mut media = MediaEngine::default();
    farwing_rtc_wire::register_codecs(&mut media)?;
    farwing_rtc_wire::register_header_extensions(&mut media, &[])?;
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let mut settings = SettingEngine::default();
    settings.set_receive_mtu(1500);
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_setting_engine(settings)
        .build();
    let configuration = RTCConfiguration {
        ice_servers,
        ..Default::default()
    };
    Ok(Arc::new(api.new_peer_connection(configuration).await?))
}

/// Voice video drops empty RTX payloads rather than treating them as picture data.
pub fn recover_rtx(packet: Packet, payload_type: u8, ssrc: u32) -> Option<Packet> {
    super::ingress::recover_rtx_packet(packet, payload_type, ssrc)
        .filter(|packet| !packet.payload.is_empty())
}

const REPAIR_WAIT: Duration = Duration::from_millis(200);

#[derive(Default)]
pub struct VideoFrames {
    order: Order,
    assembler: Assembler,
}

impl VideoFrames {
    /// Pass None on a timer tick so an unfilled gap can expire without new packets.
    /// Returns true if the decoder must wait for another keyframe.
    pub fn poll(&mut self, packet: Option<Packet>, now: Instant, done: &mut Vec<Vec<u8>>) -> bool {
        if let Some(packet) = packet {
            self.order.push(packet);
        }
        let (ready, lost) = self.order.take(now);
        if lost {
            self.assembler.reset();
        }
        for packet in &ready {
            self.assembler.push(packet, done);
        }
        lost
    }
}

/// Packets back in order by sequence number (extended past wrapping).
#[derive(Default)]
struct Order {
    next: Option<u64>,
    highest: u64,
    held: BTreeMap<u64, Packet>,
    /// Since when the next packet is missing while later ones wait.
    gap: Option<Instant>,
}

impl Order {
    fn extend(&mut self, seq: u16) -> u64 {
        if self.highest == 0 {
            self.highest = (1 << 32) + u64::from(seq);
            return self.highest;
        }
        let near = (self.highest & !0xFFFF) | u64::from(seq);
        let ext = if near + 0x8000 < self.highest {
            near + 0x1_0000
        } else if near > self.highest + 0x8000 {
            near - 0x1_0000
        } else {
            near
        };
        self.highest = self.highest.max(ext);
        ext
    }

    fn push(&mut self, packet: Packet) {
        let ext = self.extend(packet.header.sequence_number);
        let next = *self.next.get_or_insert(ext);
        if ext >= next {
            self.held.entry(ext).or_insert(packet);
        }
    }

    /// The packets now in order; true when a gap was given up.
    fn take(&mut self, now: Instant) -> (Vec<Packet>, bool) {
        let (mut out, mut lost) = (Vec::new(), false);
        while let Some(next) = self.next {
            if let Some(packet) = self.held.remove(&next) {
                out.push(packet);
                self.next = Some(next + 1);
                self.gap = None;
                continue;
            }
            let Some(&first) = self.held.keys().next() else {
                break;
            };
            let since = *self.gap.get_or_insert(now);
            if now.duration_since(since) < REPAIR_WAIT && self.held.len() < 1024 {
                break;
            }
            self.next = Some(first);
            self.gap = None;
            lost = true;
        }
        (out, lost)
    }
}

/// H.264 frames out of ordered packets (Annex B).
#[derive(Default)]
struct Assembler {
    depacketizer: H264Packet,
    timestamp: Option<u32>,
    data: Vec<u8>,
    broken: bool,
}

impl Assembler {
    /// The frames `packet` completes.
    fn push(&mut self, packet: &Packet, done: &mut Vec<Vec<u8>>) {
        // The previous frame's last packet (with the marker) never came.
        if self.timestamp.is_some_and(|t| t != packet.header.timestamp) {
            done.extend(self.finish());
        }
        self.timestamp = Some(packet.header.timestamp);
        match self.depacketizer.depacketize(&packet.payload) {
            Ok(bytes) => self.data.extend_from_slice(&bytes),
            Err(_) => self.broken = true,
        }
        if packet.header.marker {
            done.extend(self.finish());
        }
    }

    fn finish(&mut self) -> Option<Vec<u8>> {
        let data = std::mem::take(&mut self.data);
        let whole = !self.broken && !data.is_empty();
        self.reset();
        whole.then_some(data)
    }

    fn reset(&mut self) {
        self.data.clear();
        self.timestamp = None;
        self.broken = false;
        self.depacketizer = H264Packet::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(seq: u16) -> Packet {
        let mut p = Packet::default();
        p.header.sequence_number = seq;
        p
    }

    #[test]
    fn order_waits_for_a_repair_then_gives_up() {
        let mut order = Order::default();
        let now = Instant::now();
        order.push(packet(65534));
        order.push(packet(65535));
        order.push(packet(1));
        let (out, lost) = order.take(now);
        assert_eq!(out.len(), 2);
        assert!(!lost);
        order.push(packet(0));
        let (out, lost) = order.take(now);
        assert_eq!(
            out.iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        assert!(!lost);
        order.push(packet(3));
        assert!(order.take(now).0.is_empty());
        let (out, lost) = order.take(now + REPAIR_WAIT);
        assert_eq!(out.len(), 1);
        assert!(lost);
    }

    #[test]
    fn repaired_packets_complete_frames_and_expired_gaps_clear_partial_data() {
        let mut video = VideoFrames::default();
        let mut done = Vec::new();
        let now = Instant::now();
        let slice = |seq, marker| {
            let mut p = packet(seq);
            p.payload = bytes::Bytes::from_static(&[0x65, 1, 2]);
            p.header.marker = marker;
            p
        };
        assert!(!video.poll(Some(slice(1, true)), now, &mut done));
        assert_eq!(done.pop().unwrap(), [0, 0, 0, 1, 0x65, 1, 2]);
        assert!(!video.poll(Some(slice(3, true)), now, &mut done));
        assert!(done.is_empty());
        let mut repair = packet(10);
        repair.payload = bytes::Bytes::from_static(&[0, 2, 0x67, 2, 3]);
        let recovered = recover_rtx(repair, 98, 123).unwrap();
        assert!(!video.poll(Some(recovered), now, &mut done));
        assert_eq!(
            done.pop().unwrap(),
            [0, 0, 0, 1, 0x67, 2, 3, 0, 0, 0, 1, 0x65, 1, 2]
        );
        assert!(!video.poll(Some(slice(4, false)), now, &mut done));
        assert!(!video.poll(Some(slice(6, true)), now, &mut done));
        assert!(video.poll(None, now + REPAIR_WAIT, &mut done));
        assert_eq!(done.pop().unwrap(), [0, 0, 0, 1, 0x65, 1, 2]);
    }
}
