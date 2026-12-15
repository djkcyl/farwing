//! Shared receive state for UU's FlexFEC and ULPFEC readers. The shipped
//! ForwardErrorCorrection object owns the same packet/ref-counted recovery
//! lists for both formats (streamer!51E82E..51F41C).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use anyhow::{Result, ensure};

use crate::transport::rsfec::zero_mutable_extensions;

const MAX_MEDIA_PACKETS: usize = 192;
const MAX_REPAIR_PACKETS: usize = 48;
const MAX_SEQUENCE_DISTANCE: u16 = 0x4000;
const MAX_RTP_PACKET_SIZE: usize = 1500;

#[derive(Debug)]
pub(crate) struct ParityPacket {
    pub(crate) protected_ssrc: u32,
    pub(crate) protected_sequences: Vec<u16>,
    pub(crate) header_size: usize,
    pub(crate) protection_length: usize,
    pub(crate) payload: Vec<u8>,
}

#[derive(Debug)]
struct MediaPacket {
    sequence: u16,
    data: Arc<[u8]>,
}

#[derive(Debug)]
struct RepairPacket {
    ssrc: u32,
    sequence: u16,
    parity: ParityPacket,
    // A repair retains known source packets even after the main media list
    // evicts them. Looking them up in a global cache at recovery time is not
    // equivalent to the original per-protected-packet reference ownership.
    sources: Vec<Option<Arc<[u8]>>>,
}

#[derive(Debug)]
pub(crate) struct XorFecReceiver {
    protected_ssrc: u32,
    media: VecDeque<MediaPacket>,
    repairs: VecDeque<RepairPacket>,
    mutable_extensions: HashMap<u8, usize>,
}

impl XorFecReceiver {
    pub(crate) fn new(
        protected_ssrc: u32,
        mutable_extensions: impl IntoIterator<Item = (u8, usize)>,
    ) -> Self {
        Self {
            protected_ssrc,
            media: VecDeque::new(),
            repairs: VecDeque::new(),
            mutable_extensions: mutable_extensions.into_iter().collect(),
        }
    }

    fn prepare(&mut self, ssrc: u32, sequence: u16) {
        if ssrc == self.protected_ssrc
            && self.media.len() == MAX_MEDIA_PACKETS
            && self
                .media
                .back()
                .is_some_and(|last| distance(last.sequence, sequence) > MAX_MEDIA_PACKETS as u16)
        {
            self.media.clear();
            self.repairs.clear();
        }
        while self.repairs.front().is_some_and(|oldest| {
            oldest.ssrc == ssrc && distance(oldest.sequence, sequence) >= MAX_SEQUENCE_DISTANCE
        }) {
            self.repairs.pop_front();
        }
    }

    pub(crate) fn remember_media(&mut self, sequence: u16, raw_rtp: &[u8]) -> Result<Vec<Vec<u8>>> {
        ensure!(
            raw_rtp.len() >= 12,
            "XOR FEC media packet is shorter than its RTP header"
        );
        self.prepare(self.protected_ssrc, sequence);
        if !self.media.iter().any(|packet| packet.sequence == sequence) {
            // ULPFEC's official ProcessReceivedFec keeps the original packet
            // when RTP reparse fails, so do not invent a mandatory failure
            // policy for this normalization helper.
            let normalized = zero_mutable_extensions(raw_rtp, &self.mutable_extensions)
                .unwrap_or_else(|| raw_rtp.to_vec());
            self.insert_media(sequence, Arc::from(normalized));
        }
        Ok(self.recover_available())
    }

    pub(crate) fn receive_repair(
        &mut self,
        ssrc: u32,
        sequence: u16,
        parse: impl FnOnce() -> Result<ParityPacket>,
    ) -> Result<Vec<Vec<u8>>> {
        self.prepare(ssrc, sequence);
        if self
            .repairs
            .iter()
            .any(|packet| packet.sequence == sequence)
        {
            return Ok(Vec::new());
        }
        let parity = parse()?;
        ensure!(
            parity.protected_ssrc == self.protected_ssrc,
            "XOR FEC protected SSRC mismatch"
        );
        let sources = parity
            .protected_sequences
            .iter()
            .map(|sequence| {
                self.media
                    .iter()
                    .find(|packet| packet.sequence == *sequence)
                    .map(|packet| Arc::clone(&packet.data))
            })
            .collect();
        let position = self
            .repairs
            .iter()
            .position(|packet| ahead_of(packet.sequence, sequence))
            .unwrap_or(self.repairs.len());
        self.repairs.insert(
            position,
            RepairPacket {
                ssrc,
                sequence,
                parity,
                sources,
            },
        );
        if self.repairs.len() > MAX_REPAIR_PACKETS {
            self.repairs.pop_front();
        }
        Ok(self.recover_available())
    }

    fn insert_media(&mut self, sequence: u16, data: Arc<[u8]>) {
        for repair in &mut self.repairs {
            for (protected, source) in repair
                .parity
                .protected_sequences
                .iter()
                .zip(&mut repair.sources)
            {
                if *protected == sequence {
                    *source = Some(Arc::clone(&data));
                }
            }
        }
        let position = self
            .media
            .iter()
            .position(|packet| ahead_of(packet.sequence, sequence))
            .unwrap_or(self.media.len());
        self.media.insert(position, MediaPacket { sequence, data });
        if self.media.len() > MAX_MEDIA_PACKETS {
            self.media.pop_front();
        }
    }

    fn recover_available(&mut self) -> Vec<Vec<u8>> {
        let mut recovered: Vec<(u16, Vec<u8>)> = Vec::new();
        let mut index = 0;
        while let Some(repair) = self.repairs.get(index) {
            let mut missing = repair
                .sources
                .iter()
                .enumerate()
                .filter(|(_, source)| source.is_none());
            let first = missing.next().map(|(index, _)| index);
            let multiple_missing = missing.next().is_some();
            let Some(missing_index) = first else {
                self.repairs.remove(index);
                continue;
            };
            if !multiple_missing {
                let repair = self.repairs.remove(index).expect("current repair exists");
                let recovered_seq = repair.parity.protected_sequences[missing_index];
                match recover_packet(&repair, missing_index) {
                    Ok(data) => {
                        let shared = Arc::from(data.as_slice());
                        self.insert_media(recovered_seq, shared);
                        recovered.push((recovered_seq, data));
                        // A success can unlock an earlier repair. Failure only
                        // removes that repair; earlier successes remain in
                        // `recovered` and are still returned below.
                        index = 0;
                    }
                    Err(error) => {
                        tracing::debug!(%error, sequence = repair.sequence, "discard corrupted XOR FEC recovery")
                    }
                }
            } else if self
                .media
                .back()
                .zip(repair.parity.protected_sequences.last())
                .is_some_and(|(media, last_protected)| {
                    distance(media.sequence, *last_protected) >= MAX_SEQUENCE_DISTANCE
                })
            {
                self.repairs.remove(index);
            } else {
                index += 1;
            }
        }
        let anchor = self
            .media
            .front()
            .map_or(0, |packet| packet.sequence)
            .wrapping_sub(0x4000);
        recovered.sort_by_key(|(seq, _)| seq.wrapping_sub(anchor));
        recovered.into_iter().map(|(_, data)| data).collect()
    }
}

fn distance(left: u16, right: u16) -> u16 {
    left.wrapping_sub(right).min(right.wrapping_sub(left))
}

fn ahead_of(left: u16, right: u16) -> bool {
    let delta = left.wrapping_sub(right);
    if delta == 0x8000 {
        left > right
    } else {
        delta != 0 && delta < 0x8000
    }
}

fn recover_packet(repair: &RepairPacket, missing_index: usize) -> Result<Vec<u8>> {
    let fec = &repair.parity;
    ensure!(
        fec.payload.len() >= fec.header_size + fec.protection_length,
        "truncated FEC protection payload"
    );
    ensure!(
        fec.protection_length
            <= MAX_RTP_PACKET_SIZE
                .saturating_sub(fec.header_size)
                .min(MAX_RTP_PACKET_SIZE - 12),
        "FEC protection length exceeds packet size"
    );
    let mut recovered = vec![0_u8; 12 + fec.protection_length];
    recovered[..12].copy_from_slice(&fec.payload[..12]);
    recovered[12..]
        .copy_from_slice(&fec.payload[fec.header_size..fec.header_size + fec.protection_length]);
    for packet in repair.sources.iter().flatten() {
        ensure!(packet.len() >= 12, "invalid protected RTP length");
        let length = ((packet.len() - 12) as u16).to_be_bytes();
        recovered[0] ^= packet[0];
        recovered[1] ^= packet[1];
        recovered[2] ^= length[0];
        recovered[3] ^= length[1];
        for i in 4..8 {
            recovered[i] ^= packet[i];
        }
        // The original XOR helper grows the output when a known media packet
        // extends past the parity's protection length (51E770).
        if recovered.len() < packet.len() {
            recovered.resize(packet.len(), 0);
        }
        for i in 12..packet.len() {
            recovered[i] ^= packet[i];
        }
    }
    let length = usize::from(u16::from_be_bytes([recovered[2], recovered[3]])) + 12;
    ensure!(
        length <= MAX_RTP_PACKET_SIZE,
        "recovered RTP length exceeds packet size"
    );
    recovered[0] = (recovered[0] & 0x3f) | 0x80;
    recovered[2..4].copy_from_slice(&fec.protected_sequences[missing_index].to_be_bytes());
    recovered[8..12].copy_from_slice(&fec.protected_ssrc.to_be_bytes());
    recovered.resize(length, 0);
    Ok(recovered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_rtp(ssrc: u32, seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut pkt = vec![0u8; 12 + payload.len()];
        pkt[0] = 0x80;
        pkt[1] = 96;
        pkt[2..4].copy_from_slice(&seq.to_be_bytes());
        pkt[4..8].copy_from_slice(&(u32::from(seq) * 3000).to_be_bytes());
        pkt[8..12].copy_from_slice(&ssrc.to_be_bytes());
        pkt[12..].copy_from_slice(payload);
        pkt
    }

    fn make_xor_parity(ssrc: u32, seqs: &[u16], packets: &[Vec<u8>]) -> ParityPacket {
        let max_payload = packets.iter().map(|p| p.len() - 12).max().unwrap_or(0);
        let mut parity = vec![0u8; 12 + max_payload];
        for pkt in packets {
            let len_bytes = ((pkt.len() - 12) as u16).to_be_bytes();
            parity[0] ^= pkt[0];
            parity[1] ^= pkt[1];
            parity[2] ^= len_bytes[0];
            parity[3] ^= len_bytes[1];
            for i in 4..8 {
                parity[i] ^= pkt[i];
            }
            for i in 12..pkt.len() {
                parity[i] ^= pkt[i];
            }
        }
        ParityPacket {
            protected_ssrc: ssrc,
            protected_sequences: seqs.to_vec(),
            header_size: 12,
            protection_length: max_payload,
            payload: parity,
        }
    }

    #[test]
    fn late_recovered_packet_older_than_full_media_window_is_not_evicted() {
        let ssrc = 0x1122_3344;
        let mut rx = XorFecReceiver::new(ssrc, []);
        let p0 = make_rtp(ssrc, 100, b"lost-packet-payload");
        let p1 = make_rtp(ssrc, 101, b"kept-packet-payload");
        let parity = make_xor_parity(ssrc, &[100, 101], &[p0.clone(), p1.clone()]);

        // Receive repair while BOTH 100 and 101 are missing; repair waits in self.repairs.
        let r = rx.receive_repair(ssrc, 500, || Ok(parity)).unwrap();
        assert!(r.is_empty());

        // Fill self.media to full capacity (192 packets) with newer sequences 102..294.
        for seq in 102..(102 + MAX_MEDIA_PACKETS as u16) {
            let pkt = make_rtp(ssrc, seq, b"newer");
            assert!(rx.remember_media(seq, &pkt).unwrap().is_empty());
        }
        assert_eq!(rx.media.len(), MAX_MEDIA_PACKETS);

        // Now packet 101 arrives late, unlocking recovery of packet 100 (older than media.front()).
        let recovered = rx.remember_media(101, &p1).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0], p0);
    }
}
