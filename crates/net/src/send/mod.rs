//! RTP sending, congestion control and per-stream repair on a shared link.
mod allocation;
pub mod audio;
mod burst;
mod congestion;
mod dependency_descriptor;
mod fec;
mod feedback;
mod format;
pub mod hevc;
mod keyframe;
mod link;
mod media;
mod protection;
mod track;
mod transport;

pub use feedback::{ForwarderFeedback, spawn_connection_feedback};
pub use format::{Codec, Format};
pub use media::*;
pub use track::{Formats, VideoTrack};
pub use transport::Transport;

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use tokio::sync::Notify;

/// Optional high-resolution timer for the short steps of a probe cluster.
/// A successful arm signals the notification supplied to the factory.
pub trait ProbeTimer: Send {
    fn arm(&mut self, deadline: Instant) -> anyhow::Result<()>;
    fn disarm(&mut self);
}

#[derive(Clone, Copy)]
pub struct Config {
    /// Startup budget shared by multiple streams, in bits per second.
    pub startup_ceiling: u32,
    /// Congestion controller and pacing floor, in bits per second.
    pub network_floor: u32,
    /// Without a timer, probe pacing uses the Tokio clock.
    pub probe_timer: Option<fn(Arc<Notify>) -> anyhow::Result<Box<dyn ProbeTimer>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// Preferred allocation, reduced when the link cannot satisfy all streams.
    pub reservation: u32,
    pub maximum: u32,
    pub initial: u32,
    pub probe: u32,
}

impl Bounds {
    pub fn network_maximum(self) -> u32 {
        self.maximum.max(self.probe)
    }

    /// Sending at most `bps` (the server's egress budget).
    pub fn capped(self, bps: u32) -> Self {
        let maximum = self.maximum.min(bps);
        Self {
            reservation: self.reservation.min(maximum),
            maximum,
            initial: self.initial.min(maximum),
            probe: self.probe.min(maximum),
        }
    }
}

#[derive(Clone, Copy)]
pub struct NetworkSample {
    pub probe: u32,
    pub lower: u32,
    pub loss: f64,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
