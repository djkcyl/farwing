use crate::media::decode_api::{DecodeError, DecoderMode, VideoDecoderConfig};
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use yuv::{YuvBiPlanarImage, YuvConversionMode, YuvRange, YuvStandardMatrix, yuv_nv12_to_rgba};

use crate::media::video_color::{ColorMatrix, RenderColor};
use crate::media::{ConnectionMediaProfile, VideoCodec};
use crate::protocol::capability::{CodecCapability, DeviceCapability, QUALITY_DIMENSIONS};
use crate::transport::rtc::EncodedVideoFrame;

pub(crate) mod diagnostics;

use crate::platform::surface as windows_surface;

#[derive(Debug)]
pub(crate) struct DecodedFrame {
    pub pts: i64,
    pub width: u32,
    pub height: u32,
    pub surface: DecodedSurface,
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

#[derive(Debug)]
pub(crate) enum DecodedSurface {
    CpuNv12(Bytes),

    CpuI444(Bytes),

    D3D11(windows_surface::D3D11Surface),
}

#[derive(Debug)]
pub(crate) enum RenderSurface {
    CpuRgba8(Vec<Rgba8>),

    D3D11(windows_surface::D3D11Surface),
}

#[repr(C, align(4))]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Rgba8(pub [u8; 4]);

impl DecodedSurface {
    // Associate the decoder token with its input frame before choosing color.
    // CPU conversion remains on the decoder worker, outside the frame-queue lock.
    pub(crate) fn prepare(
        self,
        width: u32,
        height: u32,
        color: RenderColor,
    ) -> Result<RenderSurface> {
        match self {
            Self::CpuI444(data) => {
                i444_to_rgba_pixels(width, height, &data, color).map(RenderSurface::CpuRgba8)
            }
            Self::CpuNv12(data) => {
                nv12_to_rgba_pixels(width, height, &data, color).map(RenderSurface::CpuRgba8)
            }

            Self::D3D11(surface) => Ok(RenderSurface::D3D11(surface)),
        }
    }
}

pub(crate) struct NativeVideoDecoder {
    decoder: Box<WindowsVideoDecoder>,
    frame_reader: FrameReader,
    candidate: DecoderCandidate,
    label: String,
}

/// Local implementation choices, never serialized as invented UU decoder IDs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DecoderCandidate {
    WindowsD3d11 { adapter: u64 },

    Software,
}

impl DecoderCandidate {
    pub(crate) fn preferred(
        codec: VideoCodec,
        preference: crate::media::selection::DecoderPreference,
        preferred: Option<&windows_surface::D3D11SurfaceWriter>,
    ) -> Vec<Self> {
        let mut candidates = Vec::new();
        if preference.mode.hardware() {
            if let Some(writer) = preferred {
                candidates.push(Self::WindowsD3d11 {
                    adapter: writer.adapter_id(),
                });
            }
            match windows_surface::D3D11SurfaceWriter::adapter_ids() {
                Ok(adapters) => {
                    for adapter in adapters {
                        let candidate = Self::WindowsD3d11 { adapter };
                        if !candidates.contains(&candidate) {
                            candidates.push(candidate);
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "decoder adapter enumeration failed"),
            }
        }

        if let Some(adapter) = crate::media::selection::resolve_gpu(preference.gpu) {
            candidates.sort_by_key(|candidate| *candidate != Self::WindowsD3d11 { adapter });
        }
        if preference.mode.software() && matches!(codec, VideoCodec::H264 | VideoCodec::Av1) {
            candidates.push(Self::Software);
        }

        candidates
    }
}

impl NativeVideoDecoder {
    pub(crate) fn open(
        codec: VideoCodec,
        width: u32,
        height: u32,
        frame_rate: u32,
        preference: crate::media::selection::DecoderPreference,
        extra_data: Bytes,
    ) -> Result<Self> {
        Self::open_inner(
            codec, width, height, frame_rate, preference, extra_data, None,
        )
    }

    pub(crate) fn open_with_surface_writer(
        codec: VideoCodec,
        width: u32,
        height: u32,
        frame_rate: u32,
        preference: crate::media::selection::DecoderPreference,
        extra_data: Bytes,
        surface_writer: windows_surface::D3D11SurfaceWriter,
    ) -> Result<Self> {
        Self::open_inner(
            codec,
            width,
            height,
            frame_rate,
            preference,
            extra_data,
            Some(surface_writer),
        )
    }

    fn open_inner(
        codec: VideoCodec,
        width: u32,
        height: u32,
        frame_rate: u32,
        preference: crate::media::selection::DecoderPreference,
        extra_data: Bytes,
        surface_writer: Option<windows_surface::D3D11SurfaceWriter>,
    ) -> Result<Self> {
        let mut last_error = None;
        for candidate in DecoderCandidate::preferred(codec, preference, surface_writer.as_ref()) {
            match Self::open_candidate(
                candidate,
                codec,
                width,
                height,
                frame_rate,
                extra_data.clone(),
                surface_writer.clone(),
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
        surface_writer: Option<windows_surface::D3D11SurfaceWriter>,
    ) -> Result<Self> {
        if width == 0 || height == 0 || frame_rate == 0 {
            return Err(DecodeError::InvalidInput.into());
        }
        let format = crate::media::video_format::parse_stream_format(codec, &extra_data);
        let depth = format.map_or(8, |f| f.bit_depth_luma);
        let chroma = format.map_or(1, |f| f.chroma_format_idc);
        match candidate {
            DecoderCandidate::WindowsD3d11 { adapter } => {
                let supports = |writer: &windows_surface::D3D11SurfaceWriter| {
                    WindowsVideoDecoder::probe_format(
                        writer.device_handle(),
                        codec,
                        width,
                        height,
                        depth,
                        chroma,
                    )
                };
                let writer = match surface_writer.filter(|writer| {
                    writer.adapter_id() == adapter
                        && unsafe { writer.device_handle().GetDeviceRemovedReason().is_ok() }
                }) {
                    Some(writer) => writer,
                    None => windows_surface::D3D11SurfaceWriter::for_adapter(adapter)?,
                };
                if !supports(&writer) {
                    return Err(DecodeError::Unsupported.into());
                }
                Self::open_windows_hardware(codec, width, height, writer, extra_data)
            }

            DecoderCandidate::Software => {
                if !(openuuyc_codec::Format {
                    codec,
                    chroma,
                    depth,
                })
                .can_decode()
                {
                    return Err(DecodeError::Unsupported.into());
                }
                let config = decoder_config(
                    codec,
                    width,
                    height,
                    DecoderMode::Software,
                    None,
                    extra_data,
                );
                let decoder = WindowsVideoDecoder::open(&config)?;
                let frame_reader = if codec == VideoCodec::Av1 {
                    let healthy_writer = surface_writer.filter(|writer| unsafe {
                        writer.device_handle().GetDeviceRemovedReason().is_ok()
                    });
                    FrameReader::Windows(
                        healthy_writer
                            .map_or_else(windows_surface::D3D11SurfaceWriter::new, Ok)?,
                    )
                } else {
                    FrameReader::Cpu
                };
                Ok(Self {
                    decoder: Box::new(decoder),
                    frame_reader,
                    candidate,
                    label: "OpenUUYC 软件解码".to_owned(),
                })
            }
        }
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
            Some("原候选不可用，已回退")
        } else if preference.mode == ProcessingMode::Software {
            None
        } else if let Some(id) = preference.gpu {
            match resolve_gpu(Some(id)) {
                None => Some("首选显卡不可用，自动选择"),
                Some(adapter) if self.candidate != (DecoderCandidate::WindowsD3d11 { adapter }) => {
                    Some("首选显卡不支持本次格式，已回退")
                }
                _ => Some("首选显卡"),
            }
        } else {
            None
        };
        if let Some(note) = note {
            self.label.push_str(&format!("（{note}）"));
        }
        tracing::info!(preference=?preference, actual=?self.candidate, reason=note.unwrap_or("selected"), "decoder preference resolved");
    }

    pub(crate) fn is_software(&self) -> bool {
        self.candidate == DecoderCandidate::Software
    }

    pub(crate) fn surface_writer(&self) -> Option<windows_surface::D3D11SurfaceWriter> {
        match &self.frame_reader {
            FrameReader::Windows(writer) => Some(writer.clone()),
            FrameReader::Cpu => None,
        }
    }

    fn open_windows_hardware(
        codec: VideoCodec,
        width: u32,
        height: u32,
        reader: windows_surface::D3D11SurfaceWriter,
        extra_data: Bytes,
    ) -> Result<Self> {
        let config = decoder_config(
            codec,
            width,
            height,
            DecoderMode::Hardware,
            Some(reader.device_handle()),
            extra_data,
        );
        let backend = WindowsVideoDecoder::open(&config)?;
        let adapter = reader.adapter_id();
        tracing::info!(
            adapter,
            ?codec,
            width,
            height,
            "opened hardware decoder on adapter"
        );
        Ok(Self {
            decoder: Box::new(backend),
            frame_reader: FrameReader::Windows(reader),
            candidate: DecoderCandidate::WindowsD3d11 { adapter },
            label: format!(
                "{} · DXVA11 硬解",
                crate::platform::capture::encoding_adapters()
                    .ok()
                    .and_then(|items| items.into_iter().find(|a| a.luid == adapter))
                    .map_or_else(|| platform_label().into(), |a| a.name)
            ),
        })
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

    pub(crate) fn push(&mut self, frame: EncodedVideoFrame, decode_token: i64) -> DecodedBatch {
        let input_error = self
            .decoder
            .push_packet(&frame.data, decode_token)
            .context("submit encoded video frame to native decoder")
            .err();
        let mut batch = poll_platform_decoder(&mut self.decoder, &mut self.frame_reader);
        batch.input_error = input_error;
        batch
    }

    pub(crate) fn poll(&mut self) -> DecodedBatch {
        poll_platform_decoder(&mut self.decoder, &mut self.frame_reader)
    }
}

fn poll_platform_decoder(
    decoder: &mut WindowsVideoDecoder,
    frame_reader: &mut FrameReader,
) -> DecodedBatch {
    let mut batch = DecodedBatch::default();

    use crate::platform::decoder::{WindowsCpuFormat, WindowsDecodedFrame};
    loop {
        let frame = match decoder
            .poll_owned_frame()
            .context("poll owning Windows decoded frame")
        {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) => {
                batch
                    .output_issues
                    .push(DecoderOutputIssue::Failed { token: None, error });
                break;
            }
        };
        let ready_at = std::time::Instant::now();
        let (pts, width, height, surface) = match frame {
            WindowsDecodedFrame::Gpu(frame) => (
                frame.pts(),
                frame.width(),
                frame.height(),
                match frame_reader {
                    FrameReader::Windows(writer) => writer
                        .wrap_decoded_surface(frame)
                        .map(DecodedSurface::D3D11),
                    _ => Err(anyhow!("GPU decoder output has no owning device")),
                },
            ),
            WindowsDecodedFrame::Cpu(frame) => {
                let surface = if let FrameReader::Windows(writer) = frame_reader {
                    writer.upload_cpu(&frame).map(DecodedSurface::D3D11)
                } else {
                    match frame.format {
                        WindowsCpuFormat::Nv12 => {
                            nv12_layout(frame.width, frame.height, &frame.data)
                                .map(|_| DecodedSurface::CpuNv12(frame.data))
                        }
                        WindowsCpuFormat::I444 => Ok(DecodedSurface::CpuI444(frame.data)),
                        _ => Err(anyhow!("software video format requires a texture uploader")),
                    }
                };
                (frame.pts, frame.width, frame.height, surface)
            }
        };
        match surface {
            Ok(surface) => batch.frames.push(DecodedFrame {
                pts,
                width,
                height,
                surface,
                ready_at,
            }),
            Err(error) => batch.output_issues.push(DecoderOutputIssue::Failed {
                token: Some(pts),
                error,
            }),
        }
    }
    while let Some(token) = decoder.poll_dropped_token() {
        batch.output_issues.push(DecoderOutputIssue::Dropped(token));
    }
    batch
}

const DECODER_PROBE_CACHE_SCHEMA: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CachedDecoderAdapter {
    vendor_id: u32,
    device_id: u32,
    description: String,
    driver_umd_version: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct DecoderProbeCache {
    schema: u32,
    app_version: String,
    adapters: Vec<CachedDecoderAdapter>,
    by_codec: std::collections::BTreeMap<i32, Vec<CodecCapability>>,
    /// Cached `(chroma, bit_depth)` pairs supported by the primary D3D11 GPU for software AV1 upload.
    software_av1: Option<Vec<(u8, u8)>>,
}

fn decoder_probe_cache_path() -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return None;
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|home| std::path::PathBuf::from(home).join("AppData").join("Local"))
        })?;
    Some(base.join("OpenUUYC").join("decoder_probe_cache.json"))
}

fn load_decoder_probe_cache(
    path: &std::path::Path,
    adapters: &[CachedDecoderAdapter],
) -> Option<DecoderProbeCache> {
    let raw = std::fs::read(path).ok()?;
    let cache: DecoderProbeCache = serde_json::from_slice(&raw).ok()?;
    if cache.schema != DECODER_PROBE_CACHE_SCHEMA
        || cache.app_version != env!("CARGO_PKG_VERSION")
        || cache.adapters != adapters
    {
        return None;
    }
    for (&codec_id, caps) in &cache.by_codec {
        if !matches!(codec_id, 1 | 2 | 5) {
            return None;
        }
        if !caps.iter().all(|c| {
            c.video_codec == codec_id
                && matches!(c.chroma_sampling, 1 | 3)
                && matches!(c.bit_depth, 8 | 10)
                && c.width > 0
                && c.height > 0
                && c.width <= 16384
                && c.height <= 16384
                && c.codec_impl == 32
        }) {
            return None;
        }
    }
    if let Some(pairs) = &cache.software_av1
        && !pairs
            .iter()
            .all(|&(chroma, depth)| matches!(chroma, 1 | 3) && matches!(depth, 8 | 10))
    {
        return None;
    }
    Some(cache)
}

fn save_decoder_probe_cache(path: &std::path::Path, cache: &DecoderProbeCache) {
    use std::sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    };
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    static SEQ: AtomicU64 = AtomicU64::new(0);

    if cache.by_codec.values().all(|caps| caps.is_empty()) {
        // Official 4.51 rule (`0x180A86970`): do not persist when zero hardware codecs succeeded.
        return;
    }
    let _guard = LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Merge with any concurrent codec-subset probe that already persisted on disk.
    let mut merged = load_decoder_probe_cache(path, &cache.adapters).unwrap_or_else(|| {
        DecoderProbeCache {
            schema: cache.schema,
            app_version: cache.app_version.clone(),
            adapters: cache.adapters.clone(),
            by_codec: std::collections::BTreeMap::new(),
            software_av1: None,
        }
    });
    for (&codec_id, caps) in &cache.by_codec {
        merged.by_codec.insert(codec_id, caps.clone());
    }
    if cache.software_av1.is_some() {
        merged.software_av1 = cache.software_av1.clone();
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec_pretty(&merged)
        && std::fs::write(&tmp, bytes).is_ok()
        && std::fs::rename(&tmp, path).is_err()
    {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub(crate) fn detect_native_decoder_support(
    profile: ConnectionMediaProfile,
    stop: tokio_util::sync::CancellationToken,
) -> Result<DeviceCapability> {
    std::thread::spawn(move || {
        anyhow::ensure!(!stop.is_cancelled(), "native capability probe cancelled");
        let mut capabilities = Vec::new();
        let fingerprints: Option<Vec<CachedDecoderAdapter>> =
            windows_surface::D3D11SurfaceWriter::hardware_adapter_fingerprints()
                .ok()
                .map(|list| {
                    list.into_iter()
                        .map(|(vendor_id, device_id, description, driver_umd_version)| {
                            CachedDecoderAdapter {
                                vendor_id,
                                device_id,
                                description,
                                driver_umd_version,
                            }
                        })
                        .collect()
                });
        let cache_path = decoder_probe_cache_path();
        let mut cache = match (&cache_path, &fingerprints) {
            (Some(path), Some(fps)) => load_decoder_probe_cache(path, fps),
            _ => None,
        };
        let mut cache_dirty = false;
        let mut can_persist_cache = true;
        let mut opened_writers: Option<Vec<windows_surface::D3D11SurfaceWriter>> = None;

        if profile.decoder.mode.hardware() {
            let requested_codecs: Vec<(VideoCodec, i32)> = [
                (VideoCodec::H264, 1),
                (VideoCodec::H265, 2),
                (VideoCodec::Av1, 5),
            ]
            .into_iter()
            .filter(|(codec, _)| profile.codec.accepts(*codec))
            .collect();

            let missing_codecs: Vec<(VideoCodec, i32)> = requested_codecs
                .iter()
                .copied()
                .filter(|(_, id)| {
                    cache
                        .as_ref()
                        .is_none_or(|c| !c.by_codec.contains_key(id))
                })
                .collect();

            if missing_codecs.is_empty() {
                if let Some(c) = &cache {
                    for (_, id) in &requested_codecs {
                        if let Some(caps) = c.by_codec.get(id) {
                            capabilities.extend(caps.iter().cloned());
                        }
                    }
                    tracing::info!(
                        hardware_caps = capabilities.len(),
                        "loaded hardware decoder capabilities from persistent cache"
                    );
                }
            } else if let Ok(writers) = windows_surface::D3D11SurfaceWriter::available() {
                let updated = cache.get_or_insert_with(|| DecoderProbeCache {
                    schema: DECODER_PROBE_CACHE_SCHEMA,
                    app_version: env!("CARGO_PKG_VERSION").to_string(),
                    adapters: fingerprints.clone().unwrap_or_default(),
                    by_codec: std::collections::BTreeMap::new(),
                    software_av1: None,
                });
                for (codec, id) in missing_codecs {
                    let mut codec_caps = Vec::new();
                    for chroma in [1, 3] {
                        for depth in [8, 10] {
                            for &(width, height) in QUALITY_DIMENSIONS[1..].iter().rev() {
                                anyhow::ensure!(
                                    !stop.is_cancelled(),
                                    "native capability probe cancelled"
                                );
                                if writers.iter().any(|writer| {
                                    !stop.is_cancelled()
                                        && WindowsVideoDecoder::probe_format(
                                            writer.device_handle(),
                                            codec,
                                            width as u32,
                                            height as u32,
                                            depth,
                                            chroma,
                                        )
                                }) {
                                    codec_caps.push(CodecCapability {
                                        video_codec: id,
                                        width,
                                        height,
                                        chroma_sampling: chroma,
                                        bit_depth: depth,
                                        codec_impl: 32,
                                    });
                                    break;
                                }
                            }
                        }
                    }
                    anyhow::ensure!(!stop.is_cancelled(), "native capability probe cancelled");
                    updated.by_codec.insert(id, codec_caps);
                }
                if fingerprints
                    .as_ref()
                    .is_some_and(|fps| writers.len() != fps.len())
                {
                    // One or more GPUs failed to open transiently; do not poison disk
                    // cache under the full multi-GPU fingerprint.
                    can_persist_cache = false;
                }
                cache_dirty = true;
                for (_, id) in &requested_codecs {
                    if let Some(caps) = updated.by_codec.get(id) {
                        capabilities.extend(caps.iter().cloned());
                    }
                }
                opened_writers = Some(writers);
            }
        }
        // Software decoders support the full set of product quality tiers.
        // Advertised dimensions describe format support, not a frame-rate promise.
        let (software_width, software_height) = QUALITY_DIMENSIONS[QUALITY_DIMENSIONS.len() - 1];
        if profile.decoder.mode.software() && profile.codec.accepts(VideoCodec::H264) {
            for chroma_sampling in [1, 3] {
                capabilities.push(CodecCapability {
                    video_codec: 1,
                    width: software_width,
                    height: software_height,
                    chroma_sampling,
                    bit_depth: 8,
                    codec_impl: 37,
                });
            }
        }
        if profile.decoder.mode.software() && profile.codec.accepts(VideoCodec::Av1) {
            let sw_av1_pairs = if let Some(cached) = cache.as_ref().and_then(|c| c.software_av1.clone()) {
                Some(cached)
            } else {
                let primary_writer = opened_writers
                    .as_ref()
                    .and_then(|w| w.first())
                    .map(Ok)
                    .unwrap_or_else(|| Err(()));
                let owned_writer = if primary_writer.is_err() {
                    windows_surface::D3D11SurfaceWriter::new().ok()
                } else {
                    None
                };
                let writer_ref = primary_writer.ok().or(owned_writer.as_ref());
                if let Some(writer) = writer_ref {
                    let mut pairs = Vec::new();
                    for chroma in [1, 3] {
                        for depth in [8, 10] {
                            anyhow::ensure!(!stop.is_cancelled(), "native capability probe cancelled");
                            if writer.supports_software_av1(depth, chroma) {
                                pairs.push((chroma, depth));
                            }
                        }
                    }
                    anyhow::ensure!(!stop.is_cancelled(), "native capability probe cancelled");
                    if let Some(c) = cache.as_mut() {
                        c.software_av1 = Some(pairs.clone());
                        cache_dirty = true;
                    }
                    Some(pairs)
                } else {
                    None
                }
            };
            if let Some(pairs) = sw_av1_pairs {
                for (chroma, depth) in pairs {
                    capabilities.push(CodecCapability {
                        video_codec: 5,
                        width: software_width,
                        height: software_height,
                        chroma_sampling: chroma,
                        bit_depth: depth,
                        codec_impl: 37,
                    });
                }
            }
        }
        anyhow::ensure!(!stop.is_cancelled(), "native capability probe cancelled");
        if cache_dirty
            && can_persist_cache
            && let Some(path) = &cache_path
            && let Some(c) = &cache
            && !c.adapters.is_empty()
        {
            save_decoder_probe_cache(path, c);
        }
        if capabilities.is_empty() {
            bail!("no decoder supports the selected codec and decoding mode");
        }
        Ok(DeviceCapability {
            preferred_codec: profile.codec.preferred(),
            openuuyc_sdr_10bit: true,
            openuuyc_av1_visible_size: true,
            ice_id: String::new(),
            display_info: crate::platform::display_hdr::capabilities(
                profile.local_display.refresh_hz,
            ),
            video_codec_capability: capabilities,
        })
    })
    .join()
    .map_err(|_| anyhow!("native capability probe thread panicked"))?
}

fn decoder_config(
    codec: VideoCodec,
    width: u32,
    height: u32,
    mode: DecoderMode,
    gpu_device: Option<ID3D11Device>,
    extra_data: Bytes,
) -> VideoDecoderConfig {
    VideoDecoderConfig {
        codec,
        width,
        height,
        mode,
        gpu_device,
        extra_data,
    }
}

fn nv12_layout(width: u32, height: u32, nv12: &[u8]) -> Result<(usize, usize)> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("packed NV12 requires positive even dimensions, got {width}x{height}");
    }
    let width_usize = usize::try_from(width).context("decoded width does not fit usize")?;
    let height_usize = usize::try_from(height).context("decoded height does not fit usize")?;
    let luma_len = width_usize
        .checked_mul(height_usize)
        .context("decoded luma dimensions overflow")?;
    let expected_len = luma_len
        .checked_add(luma_len / 2)
        .context("decoded NV12 dimensions overflow")?;
    if nv12.len() < expected_len {
        bail!(
            "native decoder returned short NV12 frame: {} bytes for {}x{} (need {})",
            nv12.len(),
            width,
            height,
            expected_len
        );
    }
    Ok((luma_len, expected_len))
}

fn i444_to_rgba_pixels(
    width: u32,
    height: u32,
    data: &[u8],
    color: RenderColor,
) -> Result<Vec<Rgba8>> {
    let plane = (width as usize)
        .checked_mul(height as usize)
        .context("I444 dimensions overflow")?;
    if plane == 0 || plane.checked_mul(3) != Some(data.len()) {
        bail!(
            "invalid packed I444 frame {width}x{height}: {} bytes",
            data.len()
        );
    }
    let mut pixels = vec![Rgba8([0, 0, 0, 255]); plane];
    let image = yuv::YuvPlanarImage {
        y_plane: &data[..plane],
        y_stride: width,
        u_plane: &data[plane..2 * plane],
        u_stride: width,
        v_plane: &data[2 * plane..],
        v_stride: width,
        width,
        height,
    };
    yuv::yuv444_to_rgba(
        &image,
        bytemuck::cast_slice_mut(&mut pixels),
        width.checked_mul(4).context("RGBA stride overflow")?,
        if color.full_range {
            YuvRange::Full
        } else {
            YuvRange::Limited
        },
        match color.matrix {
            ColorMatrix::Bt601 => YuvStandardMatrix::Bt601,
            ColorMatrix::Bt709 => YuvStandardMatrix::Bt709,
            ColorMatrix::Bt2020 => YuvStandardMatrix::Bt2020,
        },
    )
    .map_err(|error| anyhow!("convert I444 to RGBA: {error}"))?;
    Ok(pixels)
}

fn nv12_to_rgba_pixels(
    width: u32,
    height: u32,
    nv12: &[u8],
    color: RenderColor,
) -> Result<Vec<Rgba8>> {
    let (luma_len, expected_len) = nv12_layout(width, height, nv12)?;
    let pixel_count = luma_len;
    let mut pixels = vec![Rgba8([0, 0, 0, 255]); pixel_count];
    let image = YuvBiPlanarImage {
        y_plane: &nv12[..luma_len],
        y_stride: width,
        uv_plane: &nv12[luma_len..expected_len],
        uv_stride: width,
        width,
        height,
    };
    yuv_nv12_to_rgba(
        &image,
        bytemuck::cast_slice_mut(&mut pixels),
        width
            .checked_mul(4)
            .context("decoded RGBA stride overflow")?,
        if color.full_range {
            YuvRange::Full
        } else {
            YuvRange::Limited
        },
        match color.matrix {
            ColorMatrix::Bt601 => YuvStandardMatrix::Bt601,
            ColorMatrix::Bt709 => YuvStandardMatrix::Bt709,
            ColorMatrix::Bt2020 => YuvStandardMatrix::Bt2020,
        },
        YuvConversionMode::Balanced,
    )
    .map_err(|error| anyhow!("convert native NV12 frame to RGBA: {error}"))?;
    Ok(pixels)
}

use crate::platform::decoder::WindowsVideoDecoder;

fn platform_label() -> &'static str {
    "DXVA11"
}

enum FrameReader {
    Cpu,

    Windows(windows_surface::D3D11SurfaceWriter),
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn decoder_probe_cache_validates_fingerprint_and_skips_empty_hw() {
        let dir = std::env::temp_dir().join(format!(
            "openuuyc_decoder_cache_test_{}",
            std::process::id()
        ));
        let path = dir.join("decoder_probe_cache.json");
        let _ = std::fs::remove_dir_all(&dir);

        let adapters = vec![CachedDecoderAdapter {
            vendor_id: 0x10DE,
            device_id: 0x2C05,
            description: "Test GPU".to_string(),
            driver_umd_version: 0x0020_0000_000F_1234,
        }];

        // Empty hardware capabilities must NOT be written to disk (4.51 rule).
        let empty_cache = DecoderProbeCache {
            schema: DECODER_PROBE_CACHE_SCHEMA,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            adapters: adapters.clone(),
            by_codec: std::collections::BTreeMap::from([(1, vec![])]),
            software_av1: None,
        };
        save_decoder_probe_cache(&path, &empty_cache);
        assert!(!path.exists(), "empty HW decoder probe must not write cache");

        // Non-empty hardware capabilities roundtrip cleanly.
        let mut by_codec = std::collections::BTreeMap::new();
        by_codec.insert(
            2,
            vec![CodecCapability {
                video_codec: 2,
                width: 3840,
                height: 2160,
                chroma_sampling: 1,
                bit_depth: 10,
                codec_impl: 32,
            }],
        );
        let cache = DecoderProbeCache {
            schema: DECODER_PROBE_CACHE_SCHEMA,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            adapters: adapters.clone(),
            by_codec,
            software_av1: Some(vec![(1, 8), (1, 10), (3, 8), (3, 10)]),
        };
        save_decoder_probe_cache(&path, &cache);
        let loaded = load_decoder_probe_cache(&path, &adapters).expect("cache should hit");
        assert_eq!(loaded.by_codec.get(&2).unwrap().len(), 1);

        // Driver UMD version change invalidates cache.
        let mut changed = adapters.clone();
        changed[0].driver_umd_version += 1;
        assert!(
            load_decoder_probe_cache(&path, &changed).is_none(),
            "driver version bump must invalidate decoder probe cache"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
