//! Shared-stream identity, admission, voting and per-viewer timestamps.
use super::ActiveEncoding;
use super::format::{Backend, Format};
use super::parameters::Target;
use crate::media::{capture, encoding::Encoded};
use std::time::{Duration, Instant};

/// What makes two participants' video identical.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    /// The source (`capture::Source::key`: a screen's output device name).
    pub source: String,
    pub adapter: u64,
    pub backend: Backend,
    pub format: Format,
    /// HDR as requested (the source decides whether it is used).
    pub hdr: bool,
    /// Encoder size bound (the controller's scale limit).
    pub maximum: (u32, u32),
    /// Frame-rate tier before the weak-network strategy and decoder cap.
    pub fps: u32,
    pub cursor: bool,
    pub cinema: bool,
    /// The tier (automatic resolved) or the custom bitrate.
    pub target: Target,
    /// Non-zero: this member encodes alone for now (a lossy keyframe-only
    /// viewer), each isolated member with its own number.
    pub isolated: u64,
    /// The forwarder's low layer (`deployment-design.md` §5.5): a smaller,
    /// slower stream for viewers whose downlinks cannot carry the main one.
    pub low: bool,
}

impl Key {
    /// Lossless coding is fixed when the encoder is created.
    pub fn can_retune_to(&self, next: &Self) -> bool {
        self.source == next.source
            && self.adapter == next.adapter
            && self.backend == next.backend
            && self.format == next.format
            && self.isolated == next.isolated
            && self.low == next.low
            && (self.target == Target::Lossless) == (next.target == Target::Lossless)
    }
}

/// A member's allowance for the next frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vote {
    /// Bandwidth the member's transport can take now (bit/s).
    pub peak: u32,
    /// Congestion-window reduction ratio of the member's transport.
    pub ratio: f64,
    /// Frame rate after the member's weak-network strategy and decoder cap;
    /// 0: no limit of its own (the forwarder uplink).
    pub fps: u32,
}

/// What the group encodes for: the minimum over the votes, ignoring members
/// whose transport is paused (below `minimum`) unless all are.
pub fn aggregate(votes: impl IntoIterator<Item = Vote>, minimum: u32) -> Option<Vote> {
    let votes: Vec<Vote> = votes.into_iter().collect();
    let usable: Vec<Vote> = votes
        .iter()
        .copied()
        .filter(|v| v.peak >= minimum)
        .collect();
    let pool = if usable.is_empty() { votes } else { usable };
    let first = *pool.first()?;
    let all = pool.iter().fold(first, |all, vote| Vote {
        peak: all.peak.min(vote.peak),
        ratio: all.ratio.max(vote.ratio),
        fps: all.fps,
    });
    Some(Vote {
        fps: pool
            .iter()
            .map(|v| v.fps)
            .filter(|f| *f > 0)
            .min()
            .unwrap_or(0),
        ..all
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// A group with the same key.
    Exact(usize),
    /// The encoder limit is reached: the closest group on the same screen.
    Closest(usize),
    Create,
    /// The limit is reached and no group can stand in (other screens or
    /// codecs only): a new encoder anyway.
    OverLimit,
}

fn area(size: (u32, u32)) -> u64 {
    u64::from(size.0) * u64::from(size.1)
}

/// Where a participant with `wanted` (approximate output `size`) goes.
pub fn choose(
    groups: &[(Key, (u32, u32))],
    wanted: &Key,
    size: (u32, u32),
    limit: usize,
) -> Choice {
    if let Some(index) = groups.iter().position(|(key, _)| key == wanted) {
        return Choice::Exact(index);
    }
    if groups.len() < limit {
        return Choice::Create;
    }
    // Same screen and stream format; prefer the same encoder, then the
    // largest picture not larger than wanted, then the nearest size, then
    // the nearest frame rate (several quality tiers often share one size).
    groups
        .iter()
        .enumerate()
        .filter(|(_, (key, _))| {
            key.source == wanted.source && key.format == wanted.format && key.low == wanted.low
        })
        .min_by_key(|(_, (key, group_size))| {
            let same_encoder = key.adapter == wanted.adapter && key.backend == wanted.backend;
            let larger = area(*group_size) > area(size);
            let distance = area(*group_size).abs_diff(area(size));
            (
                !same_encoder,
                larger,
                distance,
                key.fps.abs_diff(wanted.fps),
            )
        })
        .map_or(Choice::OverLimit, |(index, _)| Choice::Closest(index))
}

/// `frame`, encoded on a clock that started at `from`, on a clock that
/// started at `to`; `None` for a frame captured before `to`.
pub fn rebase(frame: &Encoded, from: Instant, to: Instant) -> Option<Encoded> {
    let captured = from + Duration::from_nanos(frame.timestamp_100ns.max(0) as u64 * 100);
    let since = captured.checked_duration_since(to)?;
    Some(Encoded {
        data: frame.data.clone(),
        keyframe: frame.keyframe,
        timestamp_100ns: (since.as_nanos() / 100) as i64,
        is_new: frame.is_new,
        timing: frame.timing,
        format: frame.format,
        color: frame.color,
        meta: frame.meta,
        ltr: Default::default(),
    })
}

/// What the pipeline reports about its stream, for the members'
/// diagnostics and status pushes.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub implementation: i32,
    pub maximum_size: (u32, u32),
    pub capture: String,
    pub source: capture::Source,
    pub target: Target,
    pub fps: u32,
    pub format: Format,
    pub budget_size: (u32, u32),
    pub backend: Backend,
    /// The source shows a picture (not a locked or lost desktop).
    pub visible: bool,
    /// Without the member's own preference and selection reason.
    pub video: ActiveEncoding,
}

/// Why a pipeline ended while it still had members.
#[derive(Clone, Debug)]
pub enum End {
    /// Its encoder failed: the members try another candidate.
    Candidate,
    /// The screen is gone.
    SourceGone,
    /// Capture failed for good.
    Failed(String),
    /// Nobody but the forwarder uplink watched any more.
    Stopped,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_group_encodes_for_the_weakest_active_member() {
        let vote = |peak, ratio, fps| Vote { peak, ratio, fps };
        let a = aggregate(
            [vote(5_000_000, 0.1, 60), vote(2_000_000, 0.3, 30)],
            300_000,
        )
        .unwrap();
        assert_eq!((a.peak, a.ratio, a.fps), (2_000_000, 0.3, 30));
        // A paused transport does not hold the others back...
        let a = aggregate([vote(5_000_000, 0.0, 60), vote(0, 0.0, 60)], 300_000).unwrap();
        assert_eq!(a.peak, 5_000_000);
        // ...unless everyone is paused.
        assert_eq!(aggregate([vote(0, 0.0, 60)], 300_000).unwrap().peak, 0);
        assert!(aggregate([], 300_000).is_none());
        // The forwarder uplink limits the rate, not the frame rate.
        let uplink =
            aggregate([vote(5_000_000, 0.0, 60), vote(3_000_000, 0.0, 0)], 300_000).unwrap();
        assert_eq!((uplink.peak, uplink.fps), (3_000_000, 60));
        assert_eq!(
            aggregate([vote(3_000_000, 0.0, 0)], 300_000).unwrap().fps,
            0
        );
    }
}
