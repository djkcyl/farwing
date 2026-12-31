use crate::media::decode_api::{DecodeError, DecoderMode, VideoDecoderConfig};
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;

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
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "Only the Windows decoder produces GPU surfaces.")
)]
pub(crate) enum DecodedSurface {
    CpuNv12(Bytes),

    CpuI444(Bytes),

    /// A dmabuf the renderer imports instead of copying through the CPU.
    #[cfg(not(windows))]
    Dmabuf(crate::platform::linux::dmabuf::DmabufFrame),

    D3D11(windows_surface::D3D11Surface),
}

#[derive(Debug)]
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "Only the Windows presenter draws GPU surfaces.")
)]
pub(crate) enum RenderSurface {
    CpuRgba8(Vec<Rgba8>),

    /// Packed NV12 handed to the renderer as-is; the shader converts it.
    /// Doing that on the GPU saves a full-frame CPU conversion per picture.
    #[cfg(not(windows))]
    CpuNv12 {
        data: Bytes,
        color: RenderColor,
    },

    /// A dmabuf-backed NV12 picture; the renderer imports the planes directly.
    #[cfg(not(windows))]
    Dmabuf {
        frame: crate::platform::linux::dmabuf::DmabufFrame,
        color: RenderColor,
    },

    D3D11(windows_surface::D3D11Surface),
}

#[repr(C, align(4))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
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
            #[cfg(windows)]
            Self::CpuNv12(data) => {
                nv12_to_rgba_pixels(width, height, &data, color).map(RenderSurface::CpuRgba8)
            }
            // The Linux renderer samples NV12 directly; only validate the layout.
            #[cfg(not(windows))]
            Self::CpuNv12(data) => {
                nv12_layout(width, height, &data)?;
                Ok(RenderSurface::CpuNv12 { data, color })
            }

            // Already in the renderer's format: the shader samples it as NV12.
            #[cfg(not(windows))]
            Self::Dmabuf(frame) => Ok(RenderSurface::Dmabuf { frame, color }),

            Self::D3D11(surface) => Ok(RenderSurface::D3D11(surface)),
        }
    }
}

pub(crate) struct NativeVideoDecoder {
    decoder: Box<PlatformDecoder>,
    frame_reader: FrameReader,
    candidate: DecoderCandidate,
    label: String,
}

/// Local implementation choices, never serialized as invented UU decoder IDs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DecoderCandidate {
    #[cfg(windows)]
    WindowsD3d11 {
        adapter: u64,
    },
    /// VA-API through the local driver: NVDEC, Intel or AMD.
    #[cfg(not(windows))]
    LinuxVaapi,

    Software,
}

impl DecoderCandidate {
    #[cfg_attr(
        not(windows),
        allow(unused_variables, reason = "Only D3D11 writers name an adapter.")
    )]
    pub(crate) fn preferred(
        codec: VideoCodec,
        preference: crate::media::selection::DecoderPreference,
        preferred: Option<&windows_surface::D3D11SurfaceWriter>,
    ) -> Vec<Self> {
        let mut candidates = Vec::new();
        if preference.mode.hardware() {
            // VA-API decodes on the driver's device; there is no adapter list.
            #[cfg(not(windows))]
            candidates.push(Self::LinuxVaapi);
            #[cfg(windows)]
            {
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
        }

        if let Some(adapter) = crate::media::selection::resolve_gpu(preference.gpu) {
            candidates.sort_by_key(|candidate| candidate.adapter() != Some(adapter));
        }
        if preference.mode.software() && matches!(codec, VideoCodec::H264 | VideoCodec::Av1) {
            candidates.push(Self::Software);
        }

        candidates
    }

    /// The GPU adapter a hardware candidate decodes on, where the platform
    /// names one.
    pub(crate) const fn adapter(&self) -> Option<u64> {
        match self {
            #[cfg(windows)]
            Self::WindowsD3d11 { adapter } => Some(*adapter),
            _ => None,
        }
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
    #[cfg_attr(
        not(windows),
        allow(
            unused_variables,
            reason = "The D3D11 writer and its format probe are Windows-only."
        )
    )]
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
            #[cfg(not(windows))]
            DecoderCandidate::LinuxVaapi => {
                let config = decoder_config(
                    codec,
                    width,
                    height,
                    DecoderMode::Hardware,
                    None,
                    extra_data,
                );
                let decoder = PlatformDecoder::open(&config)?;
                Ok(Self {
                    decoder: Box::new(decoder),
                    frame_reader: FrameReader::Cpu,
                    candidate,
                    label: format!("{} 硬解", platform_label()),
                })
            }
            #[cfg(windows)]
            DecoderCandidate::WindowsD3d11 { adapter } => {
                let supports = |writer: &windows_surface::D3D11SurfaceWriter| {
                    PlatformDecoder::probe_format(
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
                let decoder = PlatformDecoder::open(&config)?;
                // Windows uploads AV1's packed formats through its texture
                // writer. The Linux presenter draws every software format it
                // advertises straight from the CPU.
                #[cfg(windows)]
                let healthy_writer = surface_writer.filter(|writer| unsafe {
                    writer.device_handle().GetDeviceRemovedReason().is_ok()
                });
                #[cfg(windows)]
                let frame_reader = if codec == VideoCodec::Av1 {
                    FrameReader::Windows(
                        healthy_writer.map_or_else(windows_surface::D3D11SurfaceWriter::new, Ok)?,
                    )
                } else {
                    match healthy_writer.map_or_else(windows_surface::D3D11SurfaceWriter::new, Ok) {
                        Ok(writer) => FrameReader::Windows(writer),
                        Err(error) => {
                            tracing::debug!(%error, "software H.264 GPU NV12 uploader unavailable; using CPU conversion");
                            FrameReader::Cpu
                        }
                    }
                };
                #[cfg(not(windows))]
                let frame_reader = {
                    let _ = surface_writer;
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
                Some(adapter) if self.candidate.adapter() != Some(adapter) => {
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

    #[cfg(windows)]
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
        let backend = PlatformDecoder::open(&config)?;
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

#[cfg_attr(
    not(windows),
    allow(
        unused_variables,
        reason = "Only the GPU arm, which is Windows-only, reads the frame reader."
    )
)]
fn poll_platform_decoder(
    decoder: &mut PlatformDecoder,
    frame_reader: &mut FrameReader,
) -> DecodedBatch {
    let mut batch = DecodedBatch::default();

    #[cfg(not(windows))]
    use crate::platform::decoder::{CpuFormat, PlatformDecodedFrame};
    #[cfg(windows)]
    use crate::platform::decoder::{
        WindowsCpuFormat as CpuFormat, WindowsDecodedFrame as PlatformDecodedFrame,
    };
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
            #[cfg(windows)]
            PlatformDecodedFrame::Gpu(frame) => (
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
            #[cfg(not(windows))]
            PlatformDecodedFrame::Dmabuf(frame) => {
                let surface = Ok(DecodedSurface::Dmabuf(frame.frame));
                (frame.pts, frame.width, frame.height, surface)
            }
            PlatformDecodedFrame::Cpu(frame) => {
                #[cfg(windows)]
                let can_upload_gpu = match frame.format {
                    CpuFormat::I444 => false,
                    CpuFormat::Nv12 | CpuFormat::P010 => {
                        frame.coded_width % 2 == 0 && frame.coded_height % 2 == 0
                    }
                    CpuFormat::Ayuv | CpuFormat::Y410 => true,
                };
                #[cfg(not(windows))]
                let can_upload_gpu = false;
                let surface = if can_upload_gpu && let FrameReader::Windows(writer) = frame_reader {
                    writer.upload_cpu(&frame).map(DecodedSurface::D3D11)
                } else {
                    match frame.format {
                        CpuFormat::Nv12 => nv12_layout(frame.width, frame.height, &frame.data)
                            .map(|_| DecodedSurface::CpuNv12(frame.data)),
                        CpuFormat::I444 => Ok(DecodedSurface::CpuI444(frame.data)),
                        #[allow(unreachable_patterns, reason = "Linux decodes only these two.")]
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

#[cfg(windows)]
const DECODER_PROBE_CACHE_SCHEMA: u32 = 3;

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CachedDecoderAdapter {
    vendor_id: u32,
    device_id: u32,
    description: String,
    driver_umd_version: u64,
}

#[cfg(windows)]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct DecoderProbeCache {
    schema: u32,
    app_version: String,
    adapters: Vec<CachedDecoderAdapter>,
    by_codec: std::collections::BTreeMap<i32, Vec<CodecCapability>>,
    /// Cached `(chroma, bit_depth)` pairs supported by the primary D3D11 GPU for software AV1 upload.
    software_av1: Option<Vec<(u8, u8)>>,
}

#[cfg(windows)]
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

#[cfg(windows)]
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
            .all(|&(chroma, depth)| matches!(chroma, 1 | 3) && depth == 8)
    {
        return None;
    }
    Some(cache)
}

#[cfg(windows)]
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
    let mut merged =
        load_decoder_probe_cache(path, &cache.adapters).unwrap_or_else(|| DecoderProbeCache {
            schema: cache.schema,
            app_version: cache.app_version.clone(),
            adapters: cache.adapters.clone(),
            by_codec: std::collections::BTreeMap::new(),
            software_av1: None,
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
        #[cfg(not(windows))]
        if profile.decoder.mode.hardware()
            && let Ok(probe) = hardware_probe(stop.clone())
        {
            for (codec, id) in [
                (VideoCodec::H264, 1),
                (VideoCodec::H265, 2),
                (VideoCodec::Av1, 5),
            ] {
                if !profile.codec.accepts(codec) {
                    continue;
                }
                for chroma in [1, 3] {
                    for depth in [8, 10] {
                        for &(width, height) in QUALITY_DIMENSIONS[1..].iter().rev() {
                            anyhow::ensure!(
                                !stop.is_cancelled(),
                                "native capability probe cancelled"
                            );
                            if probe(codec, width as u32, height as u32, depth, chroma) {
                                capabilities.push(CodecCapability {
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
            }
        }
        #[cfg(windows)]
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
        #[cfg(windows)]
        let cache_path = decoder_probe_cache_path();
        #[cfg(windows)]
        let mut cache = match (&cache_path, &fingerprints) {
            (Some(path), Some(fps)) => load_decoder_probe_cache(path, fps),
            _ => None,
        };
        #[cfg(windows)]
        let mut cache_dirty = false;
        #[cfg(windows)]
        let mut can_persist_cache = true;
        #[cfg(windows)]
        let mut opened_writers: Option<Vec<windows_surface::D3D11SurfaceWriter>> = None;

        #[cfg(windows)]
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
                .filter(|(_, id)| cache.as_ref().is_none_or(|c| !c.by_codec.contains_key(id)))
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
                                        && PlatformDecoder::probe_format(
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
        // The Linux presenter draws software frames as NV12, which the AV1
        // decoder produces for 8-bit 4:2:0 only.
        #[cfg(not(windows))]
        if profile.decoder.mode.software() && profile.codec.accepts(VideoCodec::Av1) {
            capabilities.push(CodecCapability {
                video_codec: 5,
                width: software_width,
                height: software_height,
                chroma_sampling: 1,
                bit_depth: 8,
                codec_impl: 37,
            });
        }
        #[cfg(windows)]
        if profile.decoder.mode.software() && profile.codec.accepts(VideoCodec::Av1) {
            let sw_av1_pairs = if let Some(cached) =
                cache.as_ref().and_then(|c| c.software_av1.clone())
            {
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
                        anyhow::ensure!(!stop.is_cancelled(), "native capability probe cancelled");
                        if writer.supports_software_av1(8, chroma) {
                            pairs.push((chroma, 8));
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
        #[cfg(windows)]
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

/// A closure that answers whether the Linux VA-API driver decodes a format in hardware.
#[cfg(not(windows))]
fn hardware_probe(
    stop: tokio_util::sync::CancellationToken,
) -> Result<impl Fn(VideoCodec, u32, u32, u8, u8) -> bool> {
    Ok(move |codec, width, height, depth, chroma| {
        !stop.is_cancelled()
            && crate::platform::decoder::probe_hardware(codec, width, height, depth, chroma)
    })
}

fn decoder_config(
    codec: VideoCodec,
    width: u32,
    height: u32,
    mode: DecoderMode,
    gpu_device: Option<crate::platform::decoder::GpuDevice>,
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

#[derive(Clone, Copy)]
struct YuvCoeffsQ10 {
    y_bias: i32,
    cy: i32,
    rv: i32,
    gu: i32,
    gv: i32,
    bu: i32,
}

impl YuvCoeffsQ10 {
    fn from_render_color(color: RenderColor) -> Self {
        let (kr, kb): (f64, f64) = match color.matrix {
            ColorMatrix::Bt601 => (0.299, 0.114),
            ColorMatrix::Bt709 => (0.2126, 0.0722),
            ColorMatrix::Bt2020 => (0.2627, 0.0593),
        };
        let kg = 1.0 - kr - kb;
        let (y_bias, y_scale, c_scale) = if color.full_range {
            (0, 1.0, 1.0)
        } else {
            (16, 255.0 / 219.0, 255.0 / 224.0)
        };
        let q = |v: f64| (v * 1024.0).round() as i32;
        Self {
            y_bias,
            cy: q(y_scale),
            rv: q(c_scale * 2.0 * (1.0 - kr)),
            gu: q(c_scale * -2.0 * kb * (1.0 - kb) / kg),
            gv: q(c_scale * -2.0 * kr * (1.0 - kr) / kg),
            bu: q(c_scale * 2.0 * (1.0 - kb)),
        }
    }

    #[inline(always)]
    fn pixel(self, y: u8, u: u8, v: u8) -> Rgba8 {
        let yy = self.cy * (i32::from(y) - self.y_bias) + 512;
        let uu = i32::from(u) - 128;
        let vv = i32::from(v) - 128;
        let r = ((yy + self.rv * vv) >> 10).clamp(0, 255) as u8;
        let g = ((yy + self.gu * uu + self.gv * vv) >> 10).clamp(0, 255) as u8;
        let b = ((yy + self.bu * uu) >> 10).clamp(0, 255) as u8;
        Rgba8([r, g, b, 255])
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn yuv_row_to_rgba_avx2(
    y_ptr: *const u8,
    u_ptr: *const u8,
    v_ptr: *const u8,
    dst_ptr: *mut u8,
    len: usize,
    c: YuvCoeffsQ10,
) {
    use std::arch::x86_64::*;
    let y_bias = _mm256_set1_epi32(c.y_bias);
    let c128 = _mm256_set1_epi32(128);
    let c512 = _mm256_set1_epi32(512);
    let cy = _mm256_set1_epi32(c.cy);
    let rv = _mm256_set1_epi32(c.rv);
    let gu = _mm256_set1_epi32(c.gu);
    let gv = _mm256_set1_epi32(c.gv);
    let bu = _mm256_set1_epi32(c.bu);
    let zero = _mm256_setzero_si256();
    let max255 = _mm256_set1_epi32(255);
    let alpha = _mm256_set1_epi32(0xFF00_0000u32 as i32);

    let mut i = 0usize;
    while i + 8 <= len {
        unsafe {
            let y8 = _mm_loadl_epi64(y_ptr.add(i).cast());
            let u8v = _mm_loadl_epi64(u_ptr.add(i).cast());
            let v8v = _mm_loadl_epi64(v_ptr.add(i).cast());
            let y = _mm256_sub_epi32(_mm256_cvtepu8_epi32(y8), y_bias);
            let u = _mm256_sub_epi32(_mm256_cvtepu8_epi32(u8v), c128);
            let v = _mm256_sub_epi32(_mm256_cvtepu8_epi32(v8v), c128);
            let yy = _mm256_add_epi32(_mm256_mullo_epi32(y, cy), c512);
            let r = _mm256_min_epi32(
                _mm256_max_epi32(
                    _mm256_srai_epi32(_mm256_add_epi32(yy, _mm256_mullo_epi32(v, rv)), 10),
                    zero,
                ),
                max255,
            );
            let g = _mm256_min_epi32(
                _mm256_max_epi32(
                    _mm256_srai_epi32(
                        _mm256_add_epi32(
                            yy,
                            _mm256_add_epi32(_mm256_mullo_epi32(u, gu), _mm256_mullo_epi32(v, gv)),
                        ),
                        10,
                    ),
                    zero,
                ),
                max255,
            );
            let b = _mm256_min_epi32(
                _mm256_max_epi32(
                    _mm256_srai_epi32(_mm256_add_epi32(yy, _mm256_mullo_epi32(u, bu)), 10),
                    zero,
                ),
                max255,
            );
            let rgba = _mm256_or_si256(
                _mm256_or_si256(r, _mm256_slli_epi32(g, 8)),
                _mm256_or_si256(_mm256_slli_epi32(b, 16), alpha),
            );
            _mm256_storeu_si256(dst_ptr.add(i * 4).cast(), rgba);
        }
        i += 8;
    }
    while i < len {
        unsafe {
            let px = c.pixel(*y_ptr.add(i), *u_ptr.add(i), *v_ptr.add(i));
            std::ptr::copy_nonoverlapping(px.0.as_ptr(), dst_ptr.add(i * 4), 4);
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn nv12_row_to_rgba_avx2(
    y_ptr: *const u8,
    uv_ptr: *const u8,
    dst_ptr: *mut u8,
    width: usize,
    c: YuvCoeffsQ10,
) {
    use std::arch::x86_64::*;
    let y_bias = _mm256_set1_epi32(c.y_bias);
    let c128 = _mm256_set1_epi32(128);
    let c512 = _mm256_set1_epi32(512);
    let cy = _mm256_set1_epi32(c.cy);
    let rv = _mm256_set1_epi32(c.rv);
    let gu = _mm256_set1_epi32(c.gu);
    let gv = _mm256_set1_epi32(c.gv);
    let bu = _mm256_set1_epi32(c.bu);
    let zero = _mm256_setzero_si256();
    let max255 = _mm256_set1_epi32(255);
    let alpha = _mm256_set1_epi32(0xFF00_0000u32 as i32);
    // Unpack 4 interleaved (U,V) pairs -> duplicate each to 8 pixels: [0,0,2,2,4,4,6,6] & [1,1,3,3,5,5,7,7].
    let shuf_u = _mm_setr_epi8(0, 0, 2, 2, 4, 4, 6, 6, -1, -1, -1, -1, -1, -1, -1, -1);
    let shuf_v = _mm_setr_epi8(1, 1, 3, 3, 5, 5, 7, 7, -1, -1, -1, -1, -1, -1, -1, -1);

    let mut x = 0usize;
    while x + 8 <= width {
        unsafe {
            let y8 = _mm_loadl_epi64(y_ptr.add(x).cast());
            let uv8 = _mm_loadl_epi64(uv_ptr.add(x).cast());
            let u8v = _mm_shuffle_epi8(uv8, shuf_u);
            let v8v = _mm_shuffle_epi8(uv8, shuf_v);
            let y = _mm256_sub_epi32(_mm256_cvtepu8_epi32(y8), y_bias);
            let u = _mm256_sub_epi32(_mm256_cvtepu8_epi32(u8v), c128);
            let v = _mm256_sub_epi32(_mm256_cvtepu8_epi32(v8v), c128);
            let yy = _mm256_add_epi32(_mm256_mullo_epi32(y, cy), c512);
            let r = _mm256_min_epi32(
                _mm256_max_epi32(
                    _mm256_srai_epi32(_mm256_add_epi32(yy, _mm256_mullo_epi32(v, rv)), 10),
                    zero,
                ),
                max255,
            );
            let g = _mm256_min_epi32(
                _mm256_max_epi32(
                    _mm256_srai_epi32(
                        _mm256_add_epi32(
                            yy,
                            _mm256_add_epi32(_mm256_mullo_epi32(u, gu), _mm256_mullo_epi32(v, gv)),
                        ),
                        10,
                    ),
                    zero,
                ),
                max255,
            );
            let b = _mm256_min_epi32(
                _mm256_max_epi32(
                    _mm256_srai_epi32(_mm256_add_epi32(yy, _mm256_mullo_epi32(u, bu)), 10),
                    zero,
                ),
                max255,
            );
            let rgba = _mm256_or_si256(
                _mm256_or_si256(r, _mm256_slli_epi32(g, 8)),
                _mm256_or_si256(_mm256_slli_epi32(b, 16), alpha),
            );
            _mm256_storeu_si256(dst_ptr.add(x * 4).cast(), rgba);
        }
        x += 8;
    }
    while x < width {
        unsafe {
            let uv_idx = x & !1;
            let px = c.pixel(*y_ptr.add(x), *uv_ptr.add(uv_idx), *uv_ptr.add(uv_idx + 1));
            std::ptr::copy_nonoverlapping(px.0.as_ptr(), dst_ptr.add(x * 4), 4);
        }
        x += 1;
    }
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
    let coeffs = YuvCoeffsQ10::from_render_color(color);
    let mut pixels = vec![Rgba8([0, 0, 0, 255]); plane];
    let y_plane = &data[..plane];
    let u_plane = &data[plane..2 * plane];
    let v_plane = &data[2 * plane..];
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        unsafe {
            yuv_row_to_rgba_avx2(
                y_plane.as_ptr(),
                u_plane.as_ptr(),
                v_plane.as_ptr(),
                pixels.as_mut_ptr().cast(),
                plane,
                coeffs,
            );
        }
        return Ok(pixels);
    }
    for i in 0..plane {
        pixels[i] = coeffs.pixel(y_plane[i], u_plane[i], v_plane[i]);
    }
    Ok(pixels)
}

#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "The Linux renderer converts NV12 on the GPU.")
)]
fn nv12_to_rgba_pixels(
    width: u32,
    height: u32,
    nv12: &[u8],
    color: RenderColor,
) -> Result<Vec<Rgba8>> {
    let (luma_len, expected_len) = nv12_layout(width, height, nv12)?;
    let w = width as usize;
    let h = height as usize;
    let coeffs = YuvCoeffsQ10::from_render_color(color);
    let mut pixels = vec![Rgba8([0, 0, 0, 255]); luma_len];
    let y_plane = &nv12[..luma_len];
    let uv_plane = &nv12[luma_len..expected_len];
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        for row in 0..h {
            let y_row = &y_plane[row * w..];
            let uv_row = &uv_plane[(row / 2) * w..];
            let dst_row = &mut pixels[row * w..];
            unsafe {
                nv12_row_to_rgba_avx2(
                    y_row.as_ptr(),
                    uv_row.as_ptr(),
                    dst_row.as_mut_ptr().cast(),
                    w,
                    coeffs,
                );
            }
        }
        return Ok(pixels);
    }
    for row in 0..h {
        let y_row = &y_plane[row * w..(row + 1) * w];
        let uv_row = &uv_plane[(row / 2) * w..(row / 2 + 1) * w];
        let dst_row = &mut pixels[row * w..(row + 1) * w];
        for x in 0..w {
            let uv = x & !1;
            dst_row[x] = coeffs.pixel(y_row[x], uv_row[uv], uv_row[uv + 1]);
        }
    }
    Ok(pixels)
}

#[cfg(windows)]
type PlatformDecoder = crate::platform::decoder::WindowsVideoDecoder;
#[cfg(not(windows))]
type PlatformDecoder = crate::platform::decoder::LinuxVideoDecoder;

fn platform_label() -> &'static str {
    #[cfg(windows)]
    {
        "DXVA11"
    }
    #[cfg(not(windows))]
    {
        "VA-API"
    }
}

enum FrameReader {
    Cpu,
    #[cfg_attr(
        not(windows),
        allow(dead_code, reason = "Only the D3D11 decoder owns surfaces.")
    )]
    Windows(windows_surface::D3D11SurfaceWriter),
}

#[cfg(test)]
mod yuv_tests {
    use super::*;

    #[test]
    fn avx2_and_scalar_yuv_match_float_transform_for_all_matrices() {
        for matrix in [ColorMatrix::Bt601, ColorMatrix::Bt709, ColorMatrix::Bt2020] {
            for full_range in [false, true] {
                let color = RenderColor {
                    matrix,
                    full_range,
                    hdr_peak_nits: None,
                };
                let coeffs = YuvCoeffsQ10::from_render_color(color);
                let mat = color.transform(8);
                // Odd-tail width (18x4) exercises both 8-wide AVX2 loop and scalar tail.
                let (w, h) = (18u32, 4u32);
                let plane = (w * h) as usize;
                let mut i444 = vec![0u8; plane * 3];
                let mut nv12 = vec![0u8; plane + plane / 2];
                for row in 0..h as usize {
                    for col in 0..w as usize {
                        let idx = row * w as usize + col;
                        let y = ((idx * 17 + 16) % 240) as u8;
                        let u = ((col * 13 + 40) % 220) as u8;
                        let v = ((row * 41 + col * 7 + 32) % 220) as u8;
                        i444[idx] = y;
                        i444[plane + idx] = u;
                        i444[2 * plane + idx] = v;
                        nv12[idx] = y;
                        if row % 2 == 0 && col % 2 == 0 {
                            let uv = (row / 2) * w as usize + col;
                            nv12[plane + uv] = u;
                            nv12[plane + uv + 1] = v;
                        }
                    }
                }
                let rgba444 = i444_to_rgba_pixels(w, h, &i444, color).unwrap();
                for i in 0..plane {
                    let expected = coeffs.pixel(i444[i], i444[plane + i], i444[2 * plane + i]);
                    assert_eq!(rgba444[i], expected, "I444 AVX2/scalar mismatch at {i}");
                    let yf = f32::from(i444[i]) / 255.0;
                    let uf = f32::from(i444[plane + i]) / 255.0;
                    let vf = f32::from(i444[2 * plane + i]) / 255.0;
                    for ch in 0..3 {
                        let ref_f =
                            (mat[ch][0] * yf + mat[ch][1] * uf + mat[ch][2] * vf + mat[ch][3])
                                .clamp(0.0, 1.0)
                                * 255.0;
                        let diff = (f32::from(rgba444[i].0[ch]) - ref_f).abs();
                        assert!(
                            diff <= 1.1,
                            "matrix={matrix:?} full={full_range} ch={ch} diff={diff}"
                        );
                    }
                }
                let rgba_nv12 = nv12_to_rgba_pixels(w, h, &nv12, color).unwrap();
                for row in 0..h as usize {
                    for col in 0..w as usize {
                        let idx = row * w as usize + col;
                        let uv = (row / 2) * w as usize + (col & !1);
                        let expected =
                            coeffs.pixel(nv12[idx], nv12[plane + uv], nv12[plane + uv + 1]);
                        assert_eq!(
                            rgba_nv12[idx], expected,
                            "NV12 AVX2/scalar mismatch at {idx}"
                        );
                    }
                }
            }
        }
    }
}
