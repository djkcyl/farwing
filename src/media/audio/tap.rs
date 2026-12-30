//! Lock-free 48 kHz stereo PCM tap for external outputs (e.g. NDI).
//! Audio render callbacks never block or allocate; slow consumers drop stale blocks.

use crossbeam_queue::ArrayQueue;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const MAX_CONSUMERS: usize = 8;
const QUEUE_BLOCKS: usize = 32; // 320 ms max burst buffer per consumer

#[derive(Clone, Copy)]
pub(crate) struct PcmBlock {
    pub samples: [f32; super::BLOCK * 2],
    epoch: u64,
}

struct Consumer {
    id: u64,
    queue: Arc<ArrayQueue<PcmBlock>>,
}

pub(super) struct AudioTap {
    count: AtomicUsize,
    next_id: AtomicU64,
    epoch: AtomicU64,
    consumers: Mutex<Vec<Consumer>>,
}

impl AudioTap {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            count: AtomicUsize::new(0),
            next_id: AtomicU64::new(1),
            epoch: AtomicU64::new(0),
            consumers: Mutex::new(Vec::new()),
        })
    }

    pub fn clear(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Called from the audio render callback on every 10 ms 48 kHz stereo block.
    /// Zero-cost when no subscriber is active; uses `try_lock` so the audio callback
    /// never contends on consumer subscribe/unsubscribe.
    pub fn publish(&self, pcm: &[f32; super::BLOCK * 2]) {
        if self.count.load(Ordering::Relaxed) == 0 {
            return;
        }
        let Ok(guard) = self.consumers.try_lock() else {
            return;
        };
        if guard.is_empty() {
            return;
        }
        let block = PcmBlock {
            samples: *pcm,
            epoch: self.epoch.load(Ordering::Acquire),
        };
        for consumer in guard.iter() {
            consumer.queue.force_push(block);
        }
    }

    pub fn subscribe(self: &Arc<Self>) -> AudioTapReader {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let queue = Arc::new(ArrayQueue::new(QUEUE_BLOCKS));
        let mut guard = self
            .consumers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() < MAX_CONSUMERS {
            guard.push(Consumer {
                id,
                queue: Arc::clone(&queue),
            });
            self.count.store(guard.len(), Ordering::Release);
        }
        AudioTapReader {
            tap: Arc::clone(self),
            id,
            queue,
        }
    }
}

pub(crate) struct AudioTapReader {
    tap: Arc<AudioTap>,
    id: u64,
    queue: Arc<ArrayQueue<PcmBlock>>,
}

impl AudioTapReader {
    pub fn pop(&self) -> Option<PcmBlock> {
        let current = self.tap.epoch.load(Ordering::Acquire);
        while let Some(block) = self.queue.pop() {
            if block.epoch == current {
                return Some(block);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tap_publishes_and_filters_stale_epoch() {
        let tap = AudioTap::new();
        let reader = tap.subscribe();
        let mut block = [0.0f32; crate::media::audio::BLOCK * 2];
        block[0] = 0.25;
        block[1] = -0.5;
        tap.publish(&block);
        let got = reader.pop().expect("received block");
        assert_eq!(got.samples[0], 0.25);
        assert_eq!(got.samples[1], -0.5);

        tap.publish(&block);
        tap.clear();
        assert!(reader.pop().is_none(), "stale epoch blocks must be dropped");
    }
}

impl Drop for AudioTapReader {
    fn drop(&mut self) {
        let mut guard = self
            .tap
            .consumers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|c| c.id != self.id);
        self.tap.count.store(guard.len(), Ordering::Release);
    }
}
