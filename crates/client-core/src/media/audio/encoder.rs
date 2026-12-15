//! Shared Opus sending configuration for microphone and desktop capture.
use anyhow::{Result, ensure};
const RATE: u32 = 48_000;
// Leave room for RTP extensions/SRTP within both peers' receive MTU.
pub const MAX_PACKET: usize = 1200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Quality {
    pub kbps: u32,
}
impl Default for Quality {
    fn default() -> Self {
        Self { kbps: 128 }
    }
}
impl Quality {
    pub const RATES: [u32; 4] = [64, 128, 192, 256];

    pub fn validate(self) -> Result<()> {
        ensure!(
            Self::RATES.contains(&self.kbps),
            "{}",
            crate::i18n::t().session.audio_quality_required
        );
        Ok(())
    }

    pub fn restore(self) -> Result<Self> {
        ensure!(
            (6..=320).contains(&self.kbps),
            "{}",
            crate::i18n::t().session.audio_quality_saved_invalid
        );
        Ok(Self {
            kbps: Self::RATES
                .into_iter()
                .min_by_key(|rate| rate.abs_diff(self.kbps))
                .unwrap_or(Self::default().kbps),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub stereo: bool,
    pub fec: bool,
    pub dtx: bool,
    pub cbr: bool,
    pub bitrate: u32,
    pub bitrate_limit: u32,
    pub packet_ms: u32,
    pub max_playback_rate: u32,
}

impl Config {
    pub fn negotiated(fmtp: &str, ptime: Option<u32>) -> Result<Self> {
        let params: std::collections::HashMap<_, _> = fmtp
            .split(';')
            .filter_map(|v| v.trim().split_once('='))
            .map(|(k, v)| (k.trim(), v.trim()))
            .collect();
        let number = |key| params.get(key).and_then(|s| s.parse::<u32>().ok());
        let flag = |key| params.get(key).is_some_and(|s| *s == "1");
        let requested = ptime.or_else(|| number("ptime")).unwrap_or(20);
        // Round up to the next supported packet duration, capped at 120.
        let packet_ms = [10, 20, 40, 60, 120]
            .into_iter()
            .find(|v| *v >= requested)
            .unwrap_or(120);
        let bitrate_limit = number("maxaveragebitrate")
            .unwrap_or(510_000)
            .clamp(6_000, 510_000)
            .min(MAX_PACKET as u32 * 8000 / packet_ms);
        Ok(Self {
            stereo: flag("stereo"),
            fec: flag("useinbandfec"),
            dtx: flag("usedtx"),
            cbr: flag("cbr"),
            bitrate: (Quality::default().kbps * 1000).min(bitrate_limit),
            bitrate_limit,
            packet_ms,
            max_playback_rate: number("maxplaybackrate")
                .filter(|rate| (8_000..=RATE).contains(rate))
                .unwrap_or(RATE),
        })
    }
    pub fn quality(mut self, quality: Quality) -> Self {
        self.bitrate = (quality.kbps * 1000).min(self.bitrate_limit);
        self
    }
    pub fn same_stream(mut self, mut other: Self) -> bool {
        self.bitrate = 0;
        other.bitrate = 0;
        self.bitrate_limit = 0;
        other.bitrate_limit = 0;
        self == other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiated_opus_rate_obeys_packet_size_and_remote_caps() {
        let config =
            Config::negotiated("stereo=1;useinbandfec=1;maxaveragebitrate=192000", Some(80))
                .unwrap();
        assert_eq!(config.packet_ms, 120);
        assert!(config.stereo && config.fec);
        assert_eq!(config.quality(Quality { kbps: 256 }).bitrate, 80_000);
        let capped = Config::negotiated("maxaveragebitrate=64000", None).unwrap();
        assert_eq!(capped.bitrate, 64_000);
    }
}
