use crate::media::decode_api::{DecodeError, DecoderMode, VideoDecoderConfig};
use crate::media::{ConnectionMediaProfile, VideoCodec};
use crate::platform::decoder::WindowsVideoDecoder;
use crate::platform::decoder::playback::{probe_hardware_decoders, probe_software_av1};
pub(crate) use crate::platform::decoder::playback::{PROBE_SIZES, PlaybackTarget, RenderSurface};
pub(crate) use crate::platform::decoder::software_slot;
use anyhow::{Context, Result, anyhow};
use farwing_client_core::media::decoder::{DecoderCandidate, advertised};
use bytes::Bytes;
use farwing_protocol::session::Decoder;

pub(crate) mod diagnostics;

pub(crate) enum Picture {
    Surface(RenderSurface),
    Cpu(farwing_codec::decoder::Frame),
}

impl Picture {
    /// Match the presenter's readback: hash visible rows only, excluding padding and planar chroma.
    pub(crate) fn luma_hash(&self, width: u32, height: u32) -> Option<u64> {
        use std::hash::Hasher;
        let frame = match self {
            Self::Surface(surface) => return surface.luma_hash(width, height).ok(),
            Self::Cpu(frame) => frame,
        };
        let (stride, _) = frame.format.layout(frame.coded_width as usize, frame.coded_height as usize)?;
        let visible = width as usize * (stride / frame.coded_width as usize);
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        for line in frame.data.chunks_exact(stride).take(height as usize) {
            hash.write(&line[..visible]);
        }
        Some(hash.finish())
    }
}

pub(crate) struct DecodedFrame {
    pub pts: i64,
    pub width: u32,
    pub height: u32,
    pub picture: Picture,
    pub ready_at: std::time::Instant,
}

#[derive(Default)]
pub(crate) struct DecodedBatch {
    pub frames: Vec<DecodedFrame>,
    pub input_error: Option<anyhow::Error>,
    pub output_issues: Vec<DecoderOutputIssue>,
}

pub(crate) enum DecoderOutputIssue {
    Dropped(i64),
    Failed {
        token: Option<i64>,
        error: anyhow::Error,
    },
}

pub(crate) struct NativeVideoDecoder {
    decoder: Box<WindowsVideoDecoder>,
    target: PlaybackTarget,
    candidate: DecoderCandidate,
    label: String,
    software_slot: Option<std::rc::Rc<software_slot::SoftwareSlot>>,
}

pub(super) fn preferred_candidates(
    codec: VideoCodec,
    preference: crate::media::selection::DecoderPreference,
    target: &PlaybackTarget,
) -> Vec<DecoderCandidate> {
    let mut adapters = Vec::new();
    let mut preferred = None;
    if preference.mode.hardware() {
        adapters.extend(target.adapter());
        match PlaybackTarget::adapters() {
            Ok(others) => adapters.extend(others),
            Err(error) => tracing::warn!(%error, "decoder adapter enumeration failed"),
        }
        preferred = crate::media::selection::resolve_gpu(preference.gpu);
    }
    DecoderCandidate::preferred(codec, preference.mode, adapters, preferred)
}

impl NativeVideoDecoder {
    pub(crate) fn open(
        codec: VideoCodec,
        width: u32,
        height: u32,
        frame_rate: u32,
        preference: crate::media::selection::DecoderPreference,
        extra_data: Bytes,
        target: &PlaybackTarget,
    ) -> Result<Self> {
        let mut last_error = None;
        for candidate in preferred_candidates(codec, preference, target) {
            match Self::open_candidate(
                candidate,
                codec,
                width,
                height,
                frame_rate,
                extra_data.clone(),
                target.clone(),
                None,
            ) {
                Ok(mut decoder) => {
                    decoder.describe_selection(preference, last_error.is_some());
                    return Ok(decoder);
                }
                Err(error) => {
                    tracing::debug!(?candidate, %error, "native decoder candidate unavailable");
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| DecodeError::NoBackend.into()))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_candidate(
        candidate: DecoderCandidate,
        codec: VideoCodec,
        width: u32,
        height: u32,
        frame_rate: u32,
        extra_data: Bytes,
        mut target: PlaybackTarget,
        software_slot: Option<std::rc::Rc<software_slot::SoftwareSlot>>,
    ) -> Result<Self> {
        if width == 0 || height == 0 || frame_rate == 0 {
            return Err(DecodeError::InvalidInput.into());
        }
        let format = crate::media::video_format::parse_stream_format(codec, &extra_data);
        let depth = format.map_or(8, |f| f.bit_depth_luma);
        let chroma = format.map_or(1, |f| f.chroma_format_idc);
        let config = VideoDecoderConfig {
            codec,
            width,
            height,
            mode: match candidate {
                DecoderCandidate::Hardware { .. } => DecoderMode::Hardware,
                DecoderCandidate::Software => DecoderMode::Software,
            },
            extra_data,
        };
        let (decoder, label, software_slot) = match candidate {
            DecoderCandidate::Hardware { adapter } => {
                let decoder = target.open_hardware(&config, adapter, depth, chroma)?;
                tracing::info!(adapter, ?codec, width, height, "opened hardware decoder on adapter");
                let name = crate::platform::graphics::encoding_adapters()
                    .ok()
                    .and_then(|items| items.into_iter().find(|a| a.luid == adapter))
                    .map_or_else(|| "DXVA11".into(), |a| a.name);
                (decoder, (crate::i18n::t().session.decoder_hardware)(&name), None)
            }
            DecoderCandidate::Software => {
                if !(farwing_codec::Format { codec, chroma, depth }).can_decode() {
                    return Err(DecodeError::Unsupported.into());
                }
                let slot = software_slot.map_or_else(software_slot::SoftwareSlot::acquire, Ok)?;
                let decoder = target.open_software(&config)?;
                (decoder, crate::i18n::t().session.decoder_software.to_owned(), Some(slot))
            }
        };
        Ok(Self {
            decoder: Box::new(decoder),
            target,
            candidate,
            label,
            software_slot,
        })
    }

    pub(crate) const fn candidate(&self) -> DecoderCandidate {
        self.candidate
    }
    pub(crate) fn describe_selection(
        &mut self,
        preference: crate::media::selection::DecoderPreference,
        recovered: bool,
    ) {
        use crate::media::selection::{ProcessingMode, resolve_gpu};
        let note = if recovered {
            Some(crate::i18n::t().session.decoder_note_recovered)
        } else if preference.mode == ProcessingMode::Software {
            None
        } else if let Some(id) = preference.gpu {
            match resolve_gpu(Some(id)) {
                None => Some(crate::i18n::t().session.decoder_note_missing_gpu),
                Some(adapter) if self.candidate != (DecoderCandidate::Hardware { adapter }) => {
                    Some(crate::i18n::t().session.selection_gpu_format)
                }
                _ => Some(crate::i18n::t().session.decoder_note_preferred_gpu),
            }
        } else {
            None
        };
        if let Some(note) = note {
            self.label.push_str(&(crate::i18n::t().session.decoder_note)(note));
        }
        tracing::info!(preference=?preference, actual=?self.candidate, reason=note.unwrap_or("selected"), "decoder preference resolved");
    }

    pub(crate) fn is_software(&self) -> bool {
        self.software_slot.is_some()
    }

    pub(crate) fn software_slot(&self) -> Option<std::rc::Rc<software_slot::SoftwareSlot>> {
        self.software_slot.clone()
    }

    pub(crate) fn target(&self) -> &PlaybackTarget {
        &self.target
    }

    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    pub(crate) fn set_notification(
        &mut self,
        notification: crate::media::decode_api::DecoderNotification,
    ) {
        self.decoder.set_notification(notification);
    }

    pub(crate) fn reset_for_keyframe(&mut self) -> Result<()> {
        self.decoder
            .reset_for_keyframe()
            .with_context(|| format!("reset {} decoder for keyframe cutover", self.label))
    }

    pub(crate) fn push(&mut self, data: &[u8], decode_token: i64) -> DecodedBatch {
        let input_error = self
            .decoder
            .push_packet(data, decode_token)
            .context("submit encoded video frame to native decoder")
            .err();
        let mut batch = self.poll();
        batch.input_error = input_error;
        batch
    }

    pub(crate) fn poll(&mut self) -> DecodedBatch {
        self.target.poll(&mut self.decoder)
    }
}

/// What this machine's GPUs decode, and which software formats their
/// texture upload takes. Probing opens a device per adapter and asks the
/// driver about every format (about 100 ms), so it is kept for the same set
/// of adapters (a driver update restarts an adapter under a new LUID) and is
/// started before a connection needs it.
#[derive(Default)]
struct DecoderInventory {
    adapters: Vec<u64>,
    /// Every codec, in advertising order.
    hardware: Option<Vec<(VideoCodec, Decoder)>>,
    software_av1: Option<Vec<Decoder>>,
}

static DECODER_INVENTORY: std::sync::Mutex<Option<DecoderInventory>> =
    std::sync::Mutex::new(None);

/// Probe in the background the hardware decoders a connection with this
/// decoding mode will advertise. (Software AV1 support is only probed when a
/// connection accepts AV1, as before.)
pub(crate) fn prepare_native_decoder_support(
    mode: crate::media::selection::ProcessingMode,
    delay: std::time::Duration,
) {
    if !mode.hardware() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("Decoder probe".to_owned())
        .spawn(move || {
            std::thread::sleep(delay);
            let started = std::time::Instant::now();
            decoder_inventory(true, false, |_| ());
            tracing::debug!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "native decoder capabilities probed in advance"
            );
        });
    if let Err(error) = spawned {
        tracing::debug!(%error, "decoder probe thread unavailable");
    }
}

fn decoder_inventory<T>(
    hardware: bool,
    software_av1: bool,
    read: impl FnOnce(&DecoderInventory) -> T,
) -> T {
    if !hardware && !software_av1 {
        return read(&DecoderInventory::default());
    }
    let adapters = PlaybackTarget::adapters().unwrap_or_default();
    // A connection waits here for a probe already running.
    let mut cached = DECODER_INVENTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cached.as_ref().is_none_or(|inventory| inventory.adapters != adapters) {
        *cached = Some(DecoderInventory {
            adapters,
            ..Default::default()
        });
    }
    let inventory = cached.as_mut().expect("decoder inventory");
    if hardware && inventory.hardware.is_none() {
        inventory.hardware = Some(probe_hardware_decoders());
    }
    if software_av1 && inventory.software_av1.is_none() {
        inventory.software_av1 = Some(probe_software_av1(false));
    }
    let value = read(inventory);
    // Nothing found may be a passing driver state: probe again next time.
    if inventory.hardware.as_ref().is_some_and(Vec::is_empty) {
        inventory.hardware = None;
    }
    if inventory.software_av1.as_ref().is_some_and(Vec::is_empty) {
        inventory.software_av1 = None;
    }
    value
}

/// The formats this controller decodes, as the session offers them.
pub(crate) fn detect_native_decoder_support(
    profile: ConnectionMediaProfile,
) -> Result<Vec<Decoder>> {
    std::thread::spawn(move || {
        let software_av1 =
            profile.decoder.mode.software() && profile.codec.accepts(VideoCodec::Av1);
        decoder_inventory(profile.decoder.mode.hardware(), software_av1 && !profile.headless, |inventory| {
            let headless;
            let av1 = if software_av1 && profile.headless {
                headless = probe_software_av1(true);
                headless.as_slice()
            } else {
                inventory.software_av1.as_deref().unwrap_or_default()
            };
            advertised(profile, inventory.hardware.as_deref().unwrap_or_default(), av1)
        })
    })
    .join()
    .map_err(|_| anyhow!("native capability probe thread panicked"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_picture_hash_ignores_padding_and_planar_chroma() {
        let hash = |data: [u8; 12]| {
            Picture::Cpu(farwing_codec::decoder::Frame {
                pts: 0,
                width: 2,
                height: 2,
                coded_width: 4,
                coded_height: 2,
                format: farwing_codec::PixelFormat::Nv12,
                data: Bytes::copy_from_slice(&data),
            })
            .luma_hash(2, 2)
            .unwrap()
        };
        let first = hash([1, 2, 0, 0, 3, 4, 0, 0, 0, 0, 0, 0]);
        assert_eq!(first, hash([1, 2, 7, 7, 3, 4, 7, 7, 5, 6, 7, 8]));
        assert_ne!(first, hash([1, 2, 0, 0, 3, 9, 0, 0, 0, 0, 0, 0]));
    }
}

