//! Align independent 48 kHz stereo capture streams on one monotonic clock.
//! Missing sources contribute silence rather than holding other apps back.
use crate::{
    BLOCK,
    mix::{BLOCK_SAMPLES, limit},
};

const SLOTS: usize = 6;
const FRAMES: u64 = BLOCK as u64;
const RATE: u64 = 48_000;
const SECOND: u64 = 10_000_000;

fn frame_at(time_100ns: u64) -> u64 {
    time_100ns / SECOND * RATE + (time_100ns % SECOND * RATE + SECOND / 2) / SECOND
}

#[derive(Default)]
pub struct InputClock {
    next: Option<u64>,
}

pub struct DesktopMix {
    first: u64,
    head: usize,
    blocks: Vec<[f32; BLOCK_SAMPLES]>,
}

impl DesktopMix {
    pub fn new(now_100ns: u64) -> Self {
        Self {
            first: frame_at(now_100ns),
            head: 0,
            blocks: vec![[0.0; BLOCK_SAMPLES]; SLOTS],
        }
    }

    /// The timestamp identifies the first stereo frame in this packet. Keep
    /// adjacent packets contiguous despite sub-millisecond timestamp jitter.
    pub fn add(&mut self, input: &mut InputClock, time_100ns: u64, samples: &[f32]) {
        let measured = frame_at(time_100ns);
        let start = input
            .next
            .filter(|next| next.abs_diff(measured) < RATE / 1000)
            .unwrap_or(measured);
        let frames = (samples.len() / 2) as u64;
        input.next = Some(start + frames);
        let skip = self.first.saturating_sub(start).min(frames) as usize;
        let mut offset = start.saturating_sub(self.first);
        let mut rest = &samples[skip * 2..];
        while !rest.is_empty() && offset < FRAMES * SLOTS as u64 {
            let slot = (self.head + (offset / FRAMES) as usize) % SLOTS;
            let dst = &mut self.blocks[slot][(offset % FRAMES) as usize * 2..];
            let count = rest.len().min(dst.len());
            for (out, value) in dst.iter_mut().zip(&rest[..count]) {
                *out += *value;
            }
            rest = &rest[count..];
            offset += (count / 2) as u64;
        }
    }

    /// Allow one extra 10 ms block for the other sources. Never replay a
    /// backlog after a device stall or a system resume.
    pub fn take(&mut self, now_100ns: u64) -> Option<(u64, [f32; BLOCK_SAMPLES])> {
        let now = frame_at(now_100ns);
        if now < self.first + 2 * FRAMES {
            return None;
        }
        if now > self.first + SLOTS as u64 * FRAMES {
            self.blocks.fill([0.0; BLOCK_SAMPLES]);
            self.first = now - 2 * FRAMES;
        }
        let time = self.first / RATE * SECOND + self.first % RATE * SECOND / RATE;
        let mut block = std::mem::replace(&mut self.blocks[self.head], [0.0; BLOCK_SAMPLES]);
        self.head = (self.head + 1) % SLOTS;
        self.first += FRAMES;
        for sample in &mut block {
            *sample = limit(*sample);
        }
        Some((time, block))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_align_partial_packets_and_an_idle_source_never_blocks_the_mix() {
        let mut mix = DesktopMix::new(0);
        let (mut a, mut b) = (InputClock::default(), InputClock::default());
        mix.add(&mut a, 0, &[0.25; BLOCK_SAMPLES]);
        mix.add(&mut b, 50_000, &[0.5; BLOCK_SAMPLES]);
        assert!(mix.take(199_000).is_none());
        let (at, first) = mix.take(200_000).unwrap();
        assert_eq!(at, 0);
        assert_eq!(&first[..BLOCK], &[0.25; BLOCK]);
        assert_eq!(&first[BLOCK..], &[0.75; BLOCK]);
        let (at, second) = mix.take(300_000).unwrap();
        assert_eq!(at, 100_000);
        assert_eq!(&second[..BLOCK], &[0.5; BLOCK]);
        assert_eq!(&second[BLOCK..], &[0.0; BLOCK]);
        assert_eq!(mix.take(400_000).unwrap().1, [0.0; BLOCK_SAMPLES]);
    }

    #[test]
    fn jitter_is_smoothed_but_missing_audio_is_not_replayed() {
        let mut mix = DesktopMix::new(0);
        let mut input = InputClock::default();
        mix.add(&mut input, 0, &[0.25; BLOCK]);
        mix.add(&mut input, 55_000, &[0.25; BLOCK]);
        assert_eq!(mix.take(200_000).unwrap().1, [0.25; BLOCK_SAMPLES]);

        // The back half of a late independent packet is still useful.
        mix.add(&mut InputClock::default(), 50_000, &[0.5; BLOCK_SAMPLES]);
        mix.add(&mut input, 200_000, &[0.75; BLOCK_SAMPLES]);
        let second = mix.take(300_000).unwrap().1;
        assert_eq!(&second[..BLOCK], &[0.5; BLOCK]);
        assert_eq!(&second[BLOCK..], &[0.0; BLOCK]);
        assert_eq!(mix.take(400_000).unwrap().1, [0.75; BLOCK_SAMPLES]);
    }

    #[test]
    fn overlapping_peaks_are_limited_and_old_samples_are_discarded() {
        let mut mix = DesktopMix::new(1_000_000);
        let mut voice = InputClock::default();
        mix.add(&mut voice, 1_000_000, &[0.7; BLOCK_SAMPLES]);
        mix.add(&mut InputClock::default(), 1_000_000, &[0.8; BLOCK_SAMPLES]);
        let peak = mix.take(1_200_000).unwrap().1[0];
        assert!(peak > 0.8 && peak < 1.0);
        mix.add(&mut voice, 1_100_001, &[0.5; BLOCK_SAMPLES]);
        assert_eq!(mix.take(20_000_000).unwrap().1, [0.0; BLOCK_SAMPLES]);
        assert!(mix.take(20_000_000).is_none());
    }
}
