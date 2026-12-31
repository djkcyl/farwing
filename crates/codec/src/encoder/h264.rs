use super::{Config, Packet};
use anyhow::{Result, ensure};
use openuuyc_h264::encoder::{Config as CoreConfig, Encoder as Core};

pub(super) struct Encoder {
    core: Core,
    size: (u32, u32),
}
impl Encoder {
    pub fn new(config: Config) -> Result<Self> {
        Ok(Self {
            core: Core::new(CoreConfig {
                width: config.width,
                height: config.height,
                fps: config.fps,
                bitrate: config.bitrate,
            })?,
            size: (config.width, config.height),
        })
    }
    pub fn configure(&mut self, fps: u32, bitrate: u32) -> Result<()> {
        self.core.configure(fps, bitrate)?;
        Ok(())
    }
    pub fn prepare(&mut self, bgra: &[u8], pitch: usize) -> Result<()> {
        let (width, height) = self.size;
        let w = width as usize;
        let h = height as usize;
        ensure!(
            w > 0
                && h > 0
                && w.is_multiple_of(2)
                && h.is_multiple_of(2)
                && pitch >= w * 4
                && bgra.len()
                    >= pitch
                        .checked_mul(h)
                        .ok_or_else(|| anyhow::anyhow!("BGRA size overflow"))?,
            "invalid BGRA input"
        );
        let (y, u, v, y_stride) = self.core.source_planes_mut();
        openuuyc_h264::dsp::color::bgra_to_i420_bt601_limited(
            bgra, pitch, y, u, v, y_stride, w, h,
        );
        Ok(())
    }
    pub fn encode(&mut self, timestamp: i64, key: bool) -> Result<Option<Packet>> {
        Ok(self
            .core
            .encode_prepared(timestamp, key)?
            .map(|unit| Packet {
                data: unit.data,
                keyframe: unit.keyframe,
                timestamp_100ns: unit.timestamp_100ns,
            }))
    }
}
