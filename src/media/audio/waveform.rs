//! Optional display tap. The audio callback never waits for a viewer or keeps PCM.
use crossbeam_queue::ArrayQueue;
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Instant,
};

pub(crate) const SECONDS: f32 = 8.0;
const CAPACITY: usize = 1024;

#[derive(Clone, Copy)]
pub(crate) struct Block {
    pub min: [f32; 2],
    pub max: [f32; 2],
    pub sequence: u64,
    pub at: Instant,
    epoch: u64,
}

pub(super) struct Waveform {
    readers: AtomicUsize,
    epoch: AtomicU64,
    blocks: ArrayQueue<Block>,
}

impl Waveform {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            readers: AtomicUsize::new(0),
            epoch: AtomicU64::new(0),
            blocks: ArrayQueue::new(CAPACITY),
        })
    }

    pub fn clear(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Exactly one 10 ms, 48 kHz stereo block, after NetEq and before output gain.
    pub fn record(&self, pcm: &[f32; super::BLOCK * 2], sequence: u64, epoch: u64) {
        if self.readers.load(Ordering::Relaxed) == 0 {
            return;
        }
        let (min, max) = stereo_min_max(pcm);
        self.blocks.force_push(Block {
            min,
            max,
            sequence,
            at: Instant::now(),
            epoch,
        });
    }

    pub fn subscribe(self: &Arc<Self>) -> Reader {
        self.readers.fetch_add(1, Ordering::Relaxed);
        Reader {
            shared: Arc::clone(self),
            started: Instant::now(),
            epoch: self.epoch(),
            history: VecDeque::new(),
        }
    }
}

// The audio-only window owns the single visualization consumer for its session.
pub(crate) struct Reader {
    shared: Arc<Waveform>,
    started: Instant,
    epoch: u64,
    history: VecDeque<Block>,
}

impl Reader {
    pub fn snapshot(&mut self) -> &VecDeque<Block> {
        let epoch = self.shared.epoch();
        if epoch != self.epoch {
            self.history.clear();
            self.epoch = epoch;
        }
        for _ in 0..CAPACITY {
            let Some(block) = self.shared.blocks.pop() else {
                break;
            };
            if block.epoch != epoch || block.at < self.started {
                continue;
            }
            if self.history.back().is_some_and(|last| {
                block.sequence <= last.sequence
                    || block.at.duration_since(last.at).as_secs_f32() > 0.5
            }) {
                self.history.clear();
            }
            self.history.push_back(block);
        }
        let now = Instant::now();
        while self.history.len() > (SECONDS * 100.0) as usize
            || self
                .history
                .front()
                .is_some_and(|b| now.duration_since(b.at).as_secs_f32() > SECONDS)
        {
            self.history.pop_front();
        }
        &self.history
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.shared.readers.fetch_sub(1, Ordering::Relaxed);
    }
}

#[inline]
fn stereo_min_max(pcm: &[f32]) -> ([f32; 2], [f32; 2]) {
    #[cfg(target_arch = "x86_64")]
    if pcm.len() >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        return unsafe { stereo_min_max_avx2(pcm) };
    }
    stereo_min_max_scalar(pcm)
}

fn stereo_min_max_scalar(pcm: &[f32]) -> ([f32; 2], [f32; 2]) {
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for pair in pcm.chunks_exact(2) {
        for channel in 0..2 {
            let value = if pair[channel].is_finite() {
                pair[channel].clamp(-1.0, 1.0)
            } else {
                0.0
            };
            min[channel] = min[channel].min(value);
            max[channel] = max[channel].max(value);
        }
    }
    (min, max)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn stereo_min_max_avx2(pcm: &[f32]) -> ([f32; 2], [f32; 2]) {
    use std::arch::x86_64::*;
    let n = pcm.len() & !7;
    unsafe {
        let neg_one = _mm256_set1_ps(-1.0);
        let pos_one = _mm256_set1_ps(1.0);
        let zero = _mm256_setzero_ps();
        let abs_mask = _mm256_castsi256_ps(_mm256_set1_epi32(0x7fff_ffff));
        let inf = _mm256_set1_ps(f32::INFINITY);
        let mut vmin = _mm256_set1_ps(f32::INFINITY);
        let mut vmax = _mm256_set1_ps(f32::NEG_INFINITY);
        let ptr = pcm.as_ptr();
        let mut i = 0usize;
        while i < n {
            let v = _mm256_loadu_ps(ptr.add(i));
            // finite iff |v| < inf (also false for NaN)
            let finite = _mm256_cmp_ps::<_CMP_LT_OQ>(_mm256_and_ps(v, abs_mask), inf);
            let clamped = _mm256_min_ps(_mm256_max_ps(v, neg_one), pos_one);
            let clean = _mm256_blendv_ps(zero, clamped, finite);
            vmin = _mm256_min_ps(vmin, clean);
            vmax = _mm256_max_ps(vmax, clean);
            i += 8;
        }
        let mut mn = [0.0f32; 8];
        let mut mx = [0.0f32; 8];
        _mm256_storeu_ps(mn.as_mut_ptr(), vmin);
        _mm256_storeu_ps(mx.as_mut_ptr(), vmax);
        let mut min = [
            mn[0].min(mn[2]).min(mn[4]).min(mn[6]),
            mn[1].min(mn[3]).min(mn[5]).min(mn[7]),
        ];
        let mut max = [
            mx[0].max(mx[2]).max(mx[4]).max(mx[6]),
            mx[1].max(mx[3]).max(mx[5]).max(mx[7]),
        ];
        for pair in pcm[n..].chunks_exact(2) {
            for ch in 0..2 {
                let v = if pair[ch].is_finite() {
                    pair[ch].clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                min[ch] = min[ch].min(v);
                max[ch] = max[ch].max(v);
            }
        }
        (min, max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simd_waveform_matches_scalar_including_non_finite() {
        let mut pcm = [0.0f32; 960];
        for (i, slot) in pcm.iter_mut().enumerate() {
            *slot = ((i as f32) * 0.19).sin() * 1.3;
        }
        pcm[10] = f32::NAN;
        pcm[11] = f32::INFINITY;
        pcm[12] = f32::NEG_INFINITY;
        let s = stereo_min_max_scalar(&pcm);
        let a = stereo_min_max(&pcm);
        assert_eq!(s, a);
    }
}
