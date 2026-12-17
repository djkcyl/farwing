//! Intel hardware session selected by D3D11 LUID through the oneVPL dispatcher.
use super::{
    encoder::Encoded,
    format::{Codec, Format, Rate},
    gpu_conversion::Conversion,
    qsv_allocator::Allocator,
};
use anyhow::{Context, Result, ensure};
use openuuyc_vpl_sys as v;
use std::{mem::size_of, ptr};
use windows::{
    Win32::Graphics::{Direct3D11::*, Dxgi::IDXGIDevice},
    core::Interface,
};

fn check(status: v::mfxStatus, operation: &str) -> Result<()> {
    ensure!(status >= 0, "QSV {operation} 失败（{status}）");
    if status > 0 {
        tracing::debug!(status, operation, "QSV adjusted driver parameters");
    }
    Ok(())
}
fn header<T>(id: i32) -> v::mfxExtBuffer {
    v::mfxExtBuffer {
        BufferId: id as u32,
        BufferSz: size_of::<T>() as u32,
    }
}
fn codec(format: Format) -> u32 {
    (match format.codec {
        Codec::H264 => v::MFX_CODEC_AVC,
        Codec::H265 => v::MFX_CODEC_HEVC,
        Codec::Av1 => v::MFX_CODEC_AV1,
    }) as u32
}
fn fourcc(format: Format) -> u32 {
    (match (format.chroma, format.depth) {
        (1, 8) => v::MFX_FOURCC_NV12,
        (1, 10) => v::MFX_FOURCC_P010,
        (3, 8) => v::MFX_FOURCC_AYUV,
        (3, 10) => v::MFX_FOURCC_Y410,
        _ => 0,
    }) as u32
}
struct Session {
    loader: v::mfxLoader,
    session: v::mfxSession,
}
impl Session {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let started = std::time::Instant::now();
        unsafe {
            // QSV may use the immediate context as soon as SetHandle binds it.
            // Preparing this in Allocator::new is too late: that constructor
            // runs only after the session has accepted the D3D11 device.
            let context = device.GetImmediateContext()?;
            let multithread: ID3D11Multithread = context.cast()?;
            let _ = multithread.SetMultithreadProtected(true);
            ensure!(
                multithread.GetMultithreadProtected().as_bool(),
                "QSV D3D11多线程保护未生效"
            );
            let mut result = Self {
                loader: v::MFXLoad(),
                session: ptr::null_mut(),
            };
            ensure!(!result.loader.is_null(), "无法创建oneVPL调度器");
            let dxgi: IDXGIDevice = device.cast()?;
            let mut luid = dxgi.GetAdapter()?.GetDesc()?.AdapterLuid;
            for (name, kind, data) in [
                (
                    b"mfxImplDescription.Impl\0".as_slice(),
                    5,
                    v::mfxVariant_data { U32: 2 },
                ),
                (
                    b"mfxImplDescription.AccelerationMode\0",
                    5,
                    v::mfxVariant_data { U32: 0x300 },
                ),
                (
                    b"mfxExtendedDeviceId.DeviceLUID\0",
                    11,
                    v::mfxVariant_data {
                        Ptr: ptr::from_mut(&mut luid).cast(),
                    },
                ),
            ] {
                let config = v::MFXCreateConfig(result.loader);
                ensure!(!config.is_null(), "无法创建QSV过滤条件");
                check(
                    v::MFXSetConfigFilterProperty(
                        config,
                        name.as_ptr(),
                        v::mfxVariant {
                            Version: v::mfxStructVersion { Version: 0x101 },
                            Type: kind,
                            Data: data,
                        },
                    ),
                    "SetConfigFilterProperty",
                )?;
            }
            check(
                v::MFXCreateSession(result.loader, 0, &mut result.session),
                "CreateSession",
            )?;
            ensure!(!result.session.is_null(), "oneVPL未返回编码会话");
            let status = v::MFXVideoCORE_SetHandle(result.session, 3, device.as_raw());
            if status < 0 {
                // Do not swallow -16 or give the allocator a different device.
                // Record whether the runtime already bound a device so a
                // driver/session ownership error remains distinguishable from
                // an unsupported codec. GetHandle returns an owned COM ref.
                let mut bound = ptr::null_mut();
                let query = v::MFXVideoCORE_GetHandle(result.session, 3, &mut bound);
                let existing =
                    (query >= 0 && !bound.is_null()).then(|| ID3D11Device::from_raw(bound));
                let existing_luid = existing.as_ref().and_then(|device| {
                    let adapter = device.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()?;
                    let id = adapter.GetDesc().ok()?.AdapterLuid;
                    Some((u64::from(id.HighPart as u32) << 32) | u64::from(id.LowPart))
                });
                tracing::warn!(
                    status,
                    query,
                    ?existing_luid,
                    same_device = existing.as_ref().is_some_and(|bound| bound == device),
                    "QSV D3D11 device binding failed after enabling multithread protection"
                );
            }
            check(status, "SetD3D11Device")?;
            check(v::MFXSetPriority(result.session, 2), "SetPriority")?;
            tracing::info!(
                elapsed_ms = started.elapsed().as_secs_f64() * 1000.,
                "QSV dispatcher session created"
            );
            Ok(result)
        }
    }
}
// Session is dropped before callback state, including construction failures.
// Reuse this entire owner only after ENCODE_Close has quiesced the component.
struct Resources {
    session: Session,
    allocator: Box<Allocator>,
    _callbacks: Box<v::mfxFrameAllocator>,
}
impl Resources {
    fn new(device: &ID3D11Device, bind_flags: u32) -> Result<Self> {
        let session = Session::new(device)?;
        let mut allocator = Allocator::new(device, bind_flags)?;
        let callbacks = Box::new(allocator.callbacks());
        let mut resources = Self {
            session,
            allocator,
            _callbacks: callbacks,
        };
        check(
            unsafe {
                v::MFXVideoCORE_SetFrameAllocator(
                    resources.session.session,
                    &mut *resources._callbacks,
                )
            },
            "SetFrameAllocator",
        )?;
        Ok(resources)
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                v::MFXClose(self.session);
            }
            if !self.loader.is_null() {
                v::MFXUnload(self.loader);
            }
        }
    }
}
struct Extensions {
    one: Box<v::mfxExtCodingOption>,
    two: Box<v::mfxExtCodingOption2>,
    three: Box<v::mfxExtCodingOption3>,
    color: Box<v::mfxExtVideoSignalInfo>,
    hevc: Box<v::mfxExtHEVCParam>,
    av1: Box<v::mfxExtAV1BitstreamParam>,
    av1_size: Box<v::mfxExtAV1ResolutionParam>,
    pointers: Vec<*mut v::mfxExtBuffer>,
}
impl Clone for Extensions {
    fn clone(&self) -> Self {
        let mut result = Self {
            one: self.one.clone(),
            two: self.two.clone(),
            three: self.three.clone(),
            color: self.color.clone(),
            hevc: self.hevc.clone(),
            av1: self.av1.clone(),
            av1_size: self.av1_size.clone(),
            pointers: Vec::new(),
        };
        for &pointer in &self.pointers {
            let id = unsafe { (*pointer).BufferId };
            for header in [
                &mut result.one.Header,
                &mut result.two.Header,
                &mut result.three.Header,
                &mut result.color.Header,
                &mut result.hevc.Header,
                &mut result.av1.Header,
                &mut result.av1_size.Header,
            ] {
                if header.BufferId == id {
                    result.pointers.push(ptr::from_mut(header));
                    break;
                }
            }
        }
        result
    }
}

#[derive(Debug, thiserror::Error)]
#[error("QSV编码阶段失败：{0:#}")]
struct EncodeFailure(anyhow::Error);

#[derive(Debug, PartialEq, Eq)]
enum SubmitAction {
    Output,
    Grow,
    Retry,
    Failed,
}
fn submit_action(status: v::mfxStatus, has_sync: bool) -> SubmitAction {
    if status >= 0 && has_sync {
        SubmitAction::Output
    } else if status == v::mfxStatus_MFX_ERR_NOT_ENOUGH_BUFFER {
        SubmitAction::Grow
    } else if status > 0 {
        SubmitAction::Retry
    } else {
        SubmitAction::Failed
    }
}

pub(crate) struct Encoder {
    active: Option<Active>,
    device: ID3D11Device,
    size: (u32, u32),
    format: Format,
}
impl Encoder {
    pub fn new(
        device: &ID3D11Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: super::format::Color,
    ) -> Result<Self> {
        Ok(Self {
            active: Some(Active::new(device, size, format, rate, color)?),
            device: device.clone(),
            size,
            format,
        })
    }
    pub fn maximum_size(&self) -> (u32, u32) {
        self.active.as_ref().map_or(self.size, Active::maximum_size)
    }
    pub fn configure(
        &mut self,
        rate: Rate,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool> {
        self.active
            .as_mut()
            .context("QSV编码器已释放")?
            .configure(rate, cancel)
            .map_err(|error| {
                if error.is::<super::encoder::ReconfigureRequired>()
                    || error.is::<super::encoder::SwitchCandidate>()
                {
                    error
                } else {
                    super::encoder::SwitchCandidate(format!("QSV调参状态不确定：{error:#}")).into()
                }
            })
    }
    pub fn reconfigure_stream(
        &mut self,
        device: &ID3D11Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: super::format::Color,
    ) -> Result<bool> {
        let active = self.active.as_mut().context("QSV编码器已释放")?;
        if device != &self.device || !active.initialized || active.surface.Data.Locked != 0 {
            return Ok(false);
        }
        let started = std::time::Instant::now();
        let previous = self.size;
        let previous_format = self.format;
        let previous_color = active.conversion.color;
        let maximum = (format == self.format).then_some(active.maximum);
        // A chroma/depth/codec change must select its own conversion path.
        // In particular 4:4:4 uses pixel targets rather than the 4:2:0 UAVs.
        let conversion = if format != self.format {
            Conversion::aligned(device, size, format, 16, color)?
        } else if active.conversion.is_compute() {
            Conversion::compute(device, size, format, 16, color)?
        } else {
            Conversion::pixel(device, size, format, 16, color)?
        };
        let closing = std::time::Instant::now();
        check(
            unsafe { v::MFXVideoENCODE_Close(active.raw()) },
            "Close before stream reconfiguration",
        )?;
        active.initialized = false;
        let close_ms = closing.elapsed().as_secs_f64() * 1000.;
        // The session and callback addresses stay valid while native surfaces
        // are freed. Never recycle a session after failed encoding/driver loss.
        let mut resources = active.resources.take().context("QSV会话已关闭")?;
        resources
            .allocator
            .prepare_reinitialize(conversion.bind_flags())?;
        drop(self.active.take());
        self.active = Some(Active::create(
            device,
            size,
            format,
            rate,
            conversion,
            None,
            Some((resources, maximum)),
        )?);
        self.size = size;
        self.format = format;
        tracing::info!(
            ?previous,
            ?size,
            ?previous_format,
            ?format,
            ?previous_color,
            ?color,
            close_ms,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.,
            "QSV stream reconfigured with retained session"
        );
        Ok(true)
    }
    pub fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        timestamp: i64,
        keyframe: bool,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<Encoded>> {
        ensure!(
            !cancel.load(std::sync::atomic::Ordering::Acquire),
            "编码已取消"
        );
        let active = self.active.as_mut().context("QSV编码器已释放")?;
        let compute = active.conversion.is_compute();
        let result = active.encode(texture, timestamp, keyframe, cancel);
        match result {
            Err(error)
                if compute
                    && error.is::<EncodeFailure>()
                    && !cancel.load(std::sync::atomic::Ordering::Acquire) =>
            {
                let restored = (
                    active.params,
                    active.extensions.clone(),
                    active.rate_control.clone(),
                );
                let rate = active.rate;
                let color = active.conversion.color;
                // C449A0 closes the whole failed encoder BEFORE opening its
                // replacement; the old allocator/callbacks outlive that close.
                drop(self.active.take());
                tracing::debug!(%error, "QSV compute encode failed; rebuilding complete pixel path once");
                let replacement = (|| {
                    Active::create(
                        &self.device,
                        self.size,
                        self.format,
                        rate,
                        Conversion::pixel(&self.device, self.size, self.format, 16, color)?,
                        Some(restored),
                        None,
                    )
                })()
                .map_err(|error: anyhow::Error| {
                    super::encoder::SwitchCandidate(format!("QSV像素重建失败：{error:#}"))
                })?;
                self.active = Some(replacement);
                self.active
                    .as_mut()
                    .unwrap()
                    .encode(texture, timestamp, true, cancel)
                    .map_err(unwrap_encode_error)
            }
            result => result.map_err(unwrap_encode_error),
        }
    }
}
fn unwrap_encode_error(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<EncodeFailure>() {
        Ok(failure) => failure.0,
        Err(error) => error,
    }
}
impl Extensions {
    fn new(
        version: (u16, u16),
        size: (u32, u32),
        format: Format,
        low_power: bool,
        color: super::format::Color,
    ) -> Self {
        // Use the same VBR contract for SDR HEVC8/10. LowDelayBRC adds a strict
        // per-frame size constraint: on tested Iris Xe it undershoots Main10
        // and degrades HEVC8 text/IDR recovery. No-lookahead/no-reordering and
        // the negotiated target/peak remain unchanged; HDR keeps its contract.
        let low_delay_brc = match format.codec {
            Codec::Av1 => 16,
            Codec::H265 if color.is_hdr() && low_power => 16,
            Codec::H265 => 32,
            _ => 0,
        };
        let color = color.space(None);
        let mut result = Self {
            one: Box::new(v::mfxExtCodingOption {
                Header: header::<v::mfxExtCodingOption>(v::MFX_EXTBUFF_CODING_OPTION),
                NalHrdConformance: 32,
                PicTimingSEI: 32,
                VuiNalHrdParameters: 32,
                MaxDecFrameBuffering: 1,
                AUDelimiter: 32,
                ..Default::default()
            }),
            two: Box::new(v::mfxExtCodingOption2 {
                Header: header::<v::mfxExtCodingOption2>(v::MFX_EXTBUFF_CODING_OPTION2),
                MBBRC: 16,
                RepeatPPS: 32,
                LookAheadDepth: 0,
                ..Default::default()
            }),
            three: Box::new(v::mfxExtCodingOption3 {
                Header: header::<v::mfxExtCodingOption3>(v::MFX_EXTBUFF_CODING_OPTION3),
                ScenarioInfo: 8,
                LowDelayBRC: low_delay_brc,
                TargetChromaFormatPlus1: if format.chroma == 3 { 4 } else { 0 },
                TargetBitDepthLuma: format.depth.into(),
                TargetBitDepthChroma: format.depth.into(),
                ..Default::default()
            }),
            color: Box::new(v::mfxExtVideoSignalInfo {
                Header: header::<v::mfxExtVideoSignalInfo>(v::MFX_EXTBUFF_VIDEO_SIGNAL_INFO),
                VideoFormat: 5,
                VideoFullRange: u16::from(color.range == 2),
                ColourDescriptionPresent: 1,
                ColourPrimaries: color.primaries.into(),
                TransferCharacteristics: color.transfer.into(),
                MatrixCoefficients: color.matrix.into(),
            }),
            hevc: Box::new(v::mfxExtHEVCParam {
                Header: header::<v::mfxExtHEVCParam>(v::MFX_EXTBUFF_HEVC_PARAM),
                PicWidthInLumaSamples: size.0.div_ceil(16) as u16 * 16,
                PicHeightInLumaSamples: size.1.div_ceil(16) as u16 * 16,
                ..Default::default()
            }),
            av1: Box::new(v::mfxExtAV1BitstreamParam {
                Header: header::<v::mfxExtAV1BitstreamParam>(v::MFX_EXTBUFF_AV1_BITSTREAM_PARAM),
                WriteIVFHeaders: 32,
                ..Default::default()
            }),
            av1_size: Box::new(v::mfxExtAV1ResolutionParam {
                Header: header::<v::mfxExtAV1ResolutionParam>(v::MFX_EXTBUFF_AV1_RESOLUTION_PARAM),
                FrameWidth: size.0,
                FrameHeight: size.1,
                ..Default::default()
            }),
            pointers: Vec::new(),
        };
        if format.codec != Codec::Av1 {
            result.pointers.push(ptr::from_mut(&mut result.one.Header));
        }
        if format.codec == Codec::Av1 {
            result.pointers.push(ptr::from_mut(&mut result.av1.Header));
            result
                .pointers
                .push(ptr::from_mut(&mut result.av1_size.Header));
        }
        if version >= (1, 8) {
            result.pointers.push(ptr::from_mut(&mut result.two.Header));
        }
        if version >= (1, 16) {
            result
                .pointers
                .push(ptr::from_mut(&mut result.three.Header));
        }
        result
            .pointers
            .push(ptr::from_mut(&mut result.color.Header));
        if format.codec == Codec::H265 && (size.0 % 16 != 0 || size.1 % 16 != 0) {
            result.pointers.push(ptr::from_mut(&mut result.hevc.Header));
        }
        result
    }
    fn bind(&mut self, param: &mut v::mfxVideoParam) {
        param.ExtParam = self.pointers.as_mut_ptr();
        param.NumExtParam = self.pointers.len() as u16;
    }
}
struct Active {
    size: (u32, u32),
    resources: Option<Resources>,
    extensions: Extensions,
    params: v::mfxVideoParam,
    surface: Box<v::mfxFrameSurface1>,
    conversion: Conversion,
    buffer: Vec<u8>,
    rate: Rate,
    rate_control: super::encoder_rate::Controller,
    maximum: (u32, u32),
    order: u32,
    initialized: bool,
    timestamps: std::collections::VecDeque<(u64, i64)>,
    ready: Vec<Encoded>,
    reset_option: bool,
    format: Format,
}
impl Active {
    pub fn new(
        device: &ID3D11Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: super::format::Color,
    ) -> Result<Self> {
        let conversion = Conversion::aligned(device, size, format, 16, color)?;
        let compute = conversion.is_compute();
        match Self::create(device, size, format, rate, conversion, None, None) {
            Ok(encoder) => Ok(encoder),
            Err(error) if compute => {
                tracing::debug!(%error,"QSV compute path rejected; trying pixel path");
                Self::create(
                    device,
                    size,
                    format,
                    rate,
                    Conversion::pixel(device, size, format, 16, color)?,
                    None,
                    None,
                )
            }
            Err(error) => Err(error),
        }
    }
    fn create(
        device: &ID3D11Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        conversion: Conversion,
        restored: Option<(
            v::mfxVideoParam,
            Extensions,
            super::encoder_rate::Controller,
        )>,
        reuse: Option<(Resources, Option<(u32, u32)>)>,
    ) -> Result<Self> {
        let started = std::time::Instant::now();
        ensure!(
            format.valid() && size.0 > 0 && size.1 > 0 && size.0 <= 16384 && size.1 <= 16384,
            "QSV输入格式无效"
        );
        unsafe {
            let reused_session = reuse.is_some();
            let (resources, cached_maximum) = match reuse {
                Some((resources, maximum)) => (resources, maximum),
                None => (Resources::new(device, conversion.bind_flags())?, None),
            };
            let session = &resources.session;
            let mut version = v::mfxVersion::default();
            check(
                v::MFXQueryVersion(session.session, &mut version),
                "QueryVersion",
            )?;
            let version = (
                version.__bindgen_anon_1.Major,
                version.__bindgen_anon_1.Minor,
            );
            let mut params = v::mfxVideoParam {
                AsyncDepth: 1,
                IOPattern: 1,
                ..Default::default()
            };
            let mfx = &mut params.__bindgen_anon_1.mfx;
            mfx.CodecId = codec(format);
            if format.codec == Codec::Av1 {
                ensure!(version >= (2, 5), "QSV AV1需要oneVPL 2.5或更新驱动");
                mfx.CodecProfile = if format.chroma == 3 {
                    v::MFX_PROFILE_AV1_HIGH
                } else {
                    v::MFX_PROFILE_AV1_MAIN
                } as u16;
            }
            mfx.LowPower = if format.codec == Codec::H265 { 16 } else { 0 };
            mfx.FrameInfo = v::mfxFrameInfo {
                FourCC: fourcc(format),
                ChromaFormat: format.chroma.into(),
                BitDepthLuma: format.depth.into(),
                BitDepthChroma: format.depth.into(),
                Shift: u16::from(format.depth == 10),
                FrameRateExtN: rate.fps,
                FrameRateExtD: 1,
                PicStruct: 1,
                AspectRatioW: 1,
                AspectRatioH: 1,
                ..Default::default()
            };
            mfx.FrameInfo.__bindgen_anon_1.__bindgen_anon_1 =
                v::mfxFrameInfo__bindgen_ty_1__bindgen_ty_1 {
                    Width: size.0.div_ceil(16) as u16 * 16,
                    Height: size.1.div_ceil(16) as u16 * 16,
                    CropW: size.0 as u16,
                    CropH: size.1 as u16,
                    ..Default::default()
                };
            mfx.__bindgen_anon_1.__bindgen_anon_1 = v::mfxInfoMFX__bindgen_ty_1__bindgen_ty_1 {
                TargetUsage: 7,
                GopRefDist: 1,
                GopOptFlag: 1,
                RateControlMethod: 2,
                NumSlice: 1,
                ..Default::default()
            };
            set_rate(&mut params, rate);
            let mut extensions = Extensions::new(version, size, format, true, conversion.color);
            let mut rate_control = super::encoder_rate::Controller::new(rate);
            if let Some((previous, previous_extensions, previous_rate)) = restored {
                params = previous;
                extensions = previous_extensions;
                rate_control = previous_rate;
            }
            extensions.bind(&mut params);
            let mut queried = params;
            let mut queried_extensions = extensions.clone();
            queried_extensions.bind(&mut queried);
            let mut status = v::MFXVideoENCODE_Query(session.session, &mut params, &mut queried);
            if (status < 0 || validate(&queried, size, format).is_err())
                && format.codec == Codec::H265
            {
                params.__bindgen_anon_1.mfx.LowPower = 32;
                extensions.three.LowDelayBRC = 32;
                queried = params;
                queried_extensions = extensions.clone();
                queried_extensions.bind(&mut queried);
                status = v::MFXVideoENCODE_Query(session.session, &mut params, &mut queried);
            }
            check(status, "Query")?;
            validate(&queried, size, format)?;
            params = queried;
            extensions = queried_extensions;
            extensions.bind(&mut params);
            let mut request = v::mfxFrameAllocRequest::default();
            check(
                v::MFXVideoENCODE_QueryIOSurf(session.session, &mut params, &mut request),
                "QueryIOSurf",
            )?;
            ensure!(request.NumFrameSuggested > 0, "QSV未返回输入纹理要求");
            let mut surface = Box::<v::mfxFrameSurface1>::default();
            surface.Info = params.__bindgen_anon_1.mfx.FrameInfo;
            surface.Data.MemId = resources.allocator.register(conversion.output.clone());
            let mut this = Self {
                size,
                resources: Some(resources),
                extensions,
                params,
                surface,
                conversion,
                buffer: vec![0; output_capacity(size, format, &params)?],
                rate,
                rate_control,
                maximum: size,
                order: 0,
                initialized: false,
                timestamps: Default::default(),
                ready: Vec::new(),
                reset_option: false,
                format,
            };
            let prepared_ms = started.elapsed().as_secs_f64() * 1000.;
            let init_started = std::time::Instant::now();
            let mut status = v::MFXVideoENCODE_Init(this.raw(), &mut this.params);
            if status < 0
                && format.codec == Codec::H265
                && this.params.__bindgen_anon_1.mfx.LowPower == 16
            {
                v::MFXVideoENCODE_Close(this.raw());
                this.params.__bindgen_anon_1.mfx.LowPower = 32;
                this.extensions.three.LowDelayBRC = 32;
                this.extensions.bind(&mut this.params);
                let mut queried = this.params;
                let mut queried_extensions = this.extensions.clone();
                queried_extensions.bind(&mut queried);
                check(
                    v::MFXVideoENCODE_Query(this.raw(), &mut this.params, &mut queried),
                    "Query without LowPower",
                )?;
                validate(&queried, size, format)?;
                this.params = queried;
                this.extensions = queried_extensions;
                this.extensions.bind(&mut this.params);
                check(
                    v::MFXVideoENCODE_QueryIOSurf(this.raw(), &mut this.params, &mut request),
                    "QueryIOSurf without LowPower",
                )?;
                this.surface.Info = this.params.__bindgen_anon_1.mfx.FrameInfo;
                status = v::MFXVideoENCODE_Init(this.raw(), &mut this.params);
            }
            check(status, "Init")?;
            this.initialized = true;
            check(
                v::MFXVideoENCODE_GetVideoParam(this.raw(), &mut this.params),
                "GetVideoParam",
            )?;
            validate(&this.params, size, format)?;
            validate_rate(&this.params, rate)?;
            ensure!(
                av1_buffer_fits(&this.params, rate),
                "QSV实际AV1缓冲无法覆盖所选码率范围"
            );
            this.buffer
                .resize(output_capacity(size, format, &this.params)?, 0);
            this.reset_option = supports_reset_option(this.raw(), format);
            report_rate("initialized", &this.params, &this.extensions, rate);
            let init_ms = init_started.elapsed().as_secs_f64() * 1000.;
            let capabilities = std::time::Instant::now();
            this.maximum =
                cached_maximum.unwrap_or_else(|| this.maximum_for_format(format).unwrap_or(size));
            tracing::info!(
                ?size,
                reused_session,
                prepared_ms,
                init_ms,
                capabilities_ms = capabilities.elapsed().as_secs_f64() * 1000.,
                "QSV encoder component initialized"
            );
            Ok(this)
        }
    }
    fn raw(&self) -> v::mfxSession {
        self.resources.as_ref().unwrap().session.session
    }
    pub fn maximum_size(&self) -> (u32, u32) {
        self.maximum
    }
    fn maximum_for_format(&self, format: Format) -> Result<(u32, u32)> {
        unsafe {
            let loader = self.resources.as_ref().unwrap().session.loader;
            let mut description = ptr::null_mut();
            check(
                v::MFXEnumImplementations(loader, 0, 1, &mut description),
                "EnumImplementations",
            )?;
            ensure!(!description.is_null(), "QSV能力描述为空");
            let result = (|| -> Result<(u32, u32)> {
                let description = &*description.cast::<v::mfxImplDescription>();
                let mut maximum = (0, 0);
                for entry in slice(description.Enc.Codecs, description.Enc.NumCodecs)? {
                    if entry.CodecID != codec(format) {
                        continue;
                    }
                    for profile in slice(entry.Profiles, entry.NumProfiles)? {
                        for memory in slice(profile.MemDesc, profile.NumMemTypes)? {
                            if memory.MemHandleType == v::mfxResourceType_MFX_RESOURCE_DX11_TEXTURE
                                && slice(memory.ColorFormats, memory.NumColorFormats)?
                                    .contains(&fourcc(format))
                            {
                                if u64::from(memory.Width.Max) * u64::from(memory.Height.Max)
                                    > u64::from(maximum.0) * u64::from(maximum.1)
                                {
                                    maximum = (memory.Width.Max, memory.Height.Max);
                                }
                            }
                        }
                    }
                }
                ensure!(
                    maximum.0 > 0 && maximum.1 > 0 && maximum.0 <= 16384 && maximum.1 <= 16384,
                    "QSV没有有效格式上限"
                );
                Ok(maximum)
            })();
            v::MFXDispReleaseImplDescription(loader, description);
            result
        }
    }
    pub fn configure(
        &mut self,
        rate: Rate,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool> {
        ensure!(self.resources.is_some(), "QSV编码会话已关闭");
        let Some(update) = self.rate_control.decide(rate) else {
            return Ok(false);
        };
        let mut params = self.params;
        set_live_rate(&mut params, update.rate)?;
        let changed_quality = update.quality_changed || self.rate.quality != update.rate.quality;
        if same_rate_parameters(&self.params, &params) {
            self.rate = update.rate;
            self.rate_control.commit(update);
            return Ok(changed_quality);
        }
        // Every accepted input normally has synchronous output (AsyncDepth=1,
        // no B frames). If any input is still outstanding, consume its output
        // before Query/Reset and retain those bytes for the next delivery.
        let drained = !self.timestamps.is_empty();
        if drained {
            for _ in 0..128 {
                let frames = self.submit(None, false, cancel)?;
                if frames.is_empty() {
                    self.timestamps.clear();
                    break;
                }
                self.ready.extend(frames);
            }
            ensure!(self.timestamps.is_empty(), "QSV调参前输出尚未排空");
        }
        ensure!(
            !cancel.load(std::sync::atomic::Ordering::Acquire),
            "编码已取消"
        );
        if self.surface.Data.Locked != 0 {
            if !drained && !update.control_changed && self.rate_control.retry_later() {
                return Ok(false);
            }
            return Err(super::encoder::SwitchCandidate("QSV调参时表面持续占用".into()).into());
        }
        let mut extensions = self.extensions.clone();
        extensions.bind(&mut params);
        let mut reset = v::mfxExtEncoderResetOption {
            Header: header::<v::mfxExtEncoderResetOption>(v::MFX_EXTBUFF_ENCODER_RESET_OPTION),
            StartNewSequence: v::MFX_CODINGOPTION_OFF as u16,
            ..Default::default()
        };
        let continuous = self.reset_option && same_sequence_rate(&self.params, &params);
        let mut pointers = extensions.pointers.clone();
        if continuous {
            pointers.push(ptr::from_mut(&mut reset.Header));
            params.ExtParam = pointers.as_mut_ptr();
            params.NumExtParam = pointers.len() as u16;
            let mut queried = params;
            let queried_extensions = extensions.clone();
            let mut outcome = reset;
            let mut query_pointers = queried_extensions.pointers.clone();
            query_pointers.push(ptr::from_mut(&mut outcome.Header));
            queried.ExtParam = query_pointers.as_mut_ptr();
            queried.NumExtParam = query_pointers.len() as u16;
            let status = unsafe { v::MFXVideoENCODE_Query(self.raw(), &mut params, &mut queried) };
            if status != 0 && status != 5 {
                return self.rate_failure(update, status, "续接查询", !drained);
            }
            ensure!(
                outcome.StartNewSequence == v::MFX_CODINGOPTION_OFF as u16,
                "QSV无法确认码率更新保持当前编码序列"
            );
            validate(&queried, self.size, self.format)?;
            ensure!(
                same_sequence_rate(&params, &queried),
                "QSV码率查询改变了帧率或缓冲契约"
            );
            params = queried;
            extensions = queried_extensions;
            // Query's temporary extension array must not escape this block.
            pointers = extensions.pointers.clone();
            pointers.push(ptr::from_mut(&mut reset.Header));
            params.ExtParam = pointers.as_mut_ptr();
            params.NumExtParam = pointers.len() as u16;
        }
        let status = unsafe { v::MFXVideoENCODE_Reset(self.raw(), &mut params) };
        if status != 0 && status != 5 {
            return self.rate_failure(update, status, "Reset", !drained);
        }
        // Read back only normal coding extensions, not the reset-only option.
        // Official 4.51 (`0x180c34e70`): if GetVideoParam fails after an accepted
        // Reset, warn and retain the requested params rather than aborting QSV.
        let mut readback_params = params;
        extensions.bind(&mut readback_params);
        let readback = unsafe { v::MFXVideoENCODE_GetVideoParam(self.raw(), &mut readback_params) };
        if readback < 0 {
            tracing::warn!(
                status = readback,
                "QSV GetVideoParam after Reset failed; retaining requested rate parameters"
            );
        } else {
            if let Err(error) = validate(&readback_params, self.size, self.format) {
                let core_ok = unsafe {
                    let mfx = readback_params.__bindgen_anon_1.mfx;
                    let dims = mfx.FrameInfo.__bindgen_anon_1.__bindgen_anon_1;
                    readback_params.AsyncDepth == 1
                        && mfx.CodecId == codec(self.format)
                        && mfx.FrameInfo.FourCC == fourcc(self.format)
                        && (u32::from(dims.CropW), u32::from(dims.CropH)) == self.size
                        && mfx.__bindgen_anon_1.__bindgen_anon_1.GopRefDist == 1
                };
                if !core_ok {
                    return Err(error);
                }
                tracing::warn!(%error, "QSV Reset video param readback differs on non-core field; continuing");
            }
            if let Err(error) = validate_rate(&readback_params, update.rate) {
                tracing::warn!(%error, "QSV Reset rate readback differs slightly; adopting effective driver parameters");
            }
            let info = unsafe { readback_params.__bindgen_anon_1.mfx.FrameInfo };
            if info.FrameRateExtD == 0
                || u64::from(info.FrameRateExtN)
                    != u64::from(update.rate.fps) * u64::from(info.FrameRateExtD)
            {
                tracing::warn!(
                    requested_fps = update.rate.fps,
                    actual_fps_n = info.FrameRateExtN,
                    actual_fps_d = info.FrameRateExtD,
                    "QSV Reset FPS readback differs; adopting effective driver FPS"
                );
            }
            if continuous && !same_sequence_rate(&self.params, &readback_params) {
                tracing::warn!("QSV Reset changed sequence rate contract");
            }
            params = readback_params;
        }
        let info = unsafe { params.__bindgen_anon_1.mfx.FrameInfo };
        self.extensions = extensions;
        self.extensions.bind(&mut params);
        self.params = params;
        let capacity = output_capacity(self.size, self.format, &self.params)?;
        if capacity > self.buffer.len() {
            self.buffer.resize(capacity, 0);
        }
        tracing::debug!(
            reason = update.reason(),
            continuous,
            requested_fps = rate.fps,
            configured_fps = update.rate.fps,
            buffer_fps = update.rate.buffer_fps(),
            actual_fps_n = info.FrameRateExtN,
            actual_fps_d = info.FrameRateExtD,
            "QSV rate update applied"
        );
        report_rate("reconfigured", &self.params, &self.extensions, update.rate);
        self.surface.Info = info;
        self.rate = update.rate;
        self.rate_control.commit(update);
        Ok(changed_quality || !continuous)
    }
    fn rate_failure(
        &mut self,
        update: super::encoder_rate::Update,
        status: v::mfxStatus,
        operation: &str,
        allow_defer: bool,
    ) -> Result<bool> {
        let busy = matches!(
            status,
            v::mfxStatus_MFX_WRN_DEVICE_BUSY | v::mfxStatus_MFX_WRN_IN_EXECUTION
        );
        if allow_defer && !update.control_changed && busy && self.rate_control.retry_later() {
            tracing::warn!(
                status,
                operation,
                reason = update.reason(),
                "QSV rate update busy; retry deferred"
            );
            return Ok(false);
        }
        Err(super::encoder::SwitchCandidate(format!("QSV {operation}失败（{status}）")).into())
    }
    pub fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        timestamp: i64,
        keyframe: bool,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<Encoded>> {
        ensure!(self.resources.is_some(), "QSV编码会话已关闭");
        for attempt in 0..50 {
            ensure!(
                !cancel.load(std::sync::atomic::Ordering::Acquire),
                "编码已取消"
            );
            if self.surface.Data.Locked == 0 {
                break;
            }
            super::encoder::retry_pause(attempt);
        }
        if self.surface.Data.Locked != 0 {
            return Ok(Vec::new());
        }
        self.conversion
            .convert(texture)
            .map_err(|error| anyhow::Error::from(EncodeFailure(error)))?;
        let mut ready = std::mem::take(&mut self.ready);
        ready.extend(
            self.submit(Some(timestamp), keyframe, cancel)
                .map_err(|error| anyhow::Error::from(EncodeFailure(error)))?,
        );
        Ok(ready)
    }
    fn submit(
        &mut self,
        timestamp: Option<i64>,
        keyframe: bool,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<Encoded>> {
        if let Some(timestamp) = timestamp {
            self.surface.Data.TimeStamp = (timestamp.max(0) as u64) * 9 / 1000;
            self.timestamps
                .push_back((self.surface.Data.TimeStamp, timestamp));
            while self.timestamps.len() > 128 {
                self.timestamps.pop_front();
            }
            self.surface.Data.FrameOrder = self.order;
            self.order = self.order.wrapping_add(1);
        }
        let mut control = v::mfxEncodeCtrl {
            FrameType: if keyframe {
                (v::MFX_FRAMETYPE_I | v::MFX_FRAMETYPE_IDR | v::MFX_FRAMETYPE_REF) as u16
            } else {
                0
            },
            ..Default::default()
        };
        let mut stream = v::mfxBitstream::default();
        let mut sync = ptr::null_mut();
        let mut accepted = false;
        unsafe {
            for attempt in 0..50 {
                ensure!(
                    !cancel.load(std::sync::atomic::Ordering::Acquire),
                    "编码已取消"
                );
                stream.Data = self.buffer.as_mut_ptr();
                stream.MaxLength = self.buffer.len() as u32;
                let status = v::MFXVideoENCODE_EncodeFrameAsync(
                    self.raw(),
                    &mut control,
                    if timestamp.is_some() {
                        &mut *self.surface
                    } else {
                        ptr::null_mut()
                    },
                    &mut stream,
                    &mut sync,
                );
                if timestamp.is_none() && status == v::mfxStatus_MFX_ERR_MORE_DATA {
                    return Ok(Vec::new());
                }
                // A positive warning WITH a sync point owns real output.
                // Busy/not-ready without a sync point is bounded, not success.
                match submit_action(status, !sync.is_null()) {
                    SubmitAction::Output => {
                        accepted = true;
                        break;
                    }
                    SubmitAction::Grow => {
                        ensure!(self.buffer.len() < 64 * 1024 * 1024, "QSV码流超过64MiB");
                        self.buffer
                            .resize((self.buffer.len() * 2).min(64 * 1024 * 1024), 0);
                        continue;
                    }
                    SubmitAction::Retry => {
                        super::encoder::retry_pause(attempt);
                        continue;
                    }
                    SubmitAction::Failed => {}
                }
                return Err(super::encoder::SwitchCandidate(format!(
                    "QSV EncodeFrameAsync失败或无同步点（{status}）"
                ))
                .into());
            }
            if !accepted {
                return Err(super::encoder::SwitchCandidate("QSV提交重试耗尽".into()).into());
            }
            // Preserve the existing total timeout, but observe cancellation
            // between bounded waits. The stack bitstream stays alive until
            // either completion or the session is quiesced below.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            let status = loop {
                if cancel.load(std::sync::atomic::Ordering::Acquire) {
                    break v::mfxStatus_MFX_ERR_ABORTED;
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break v::mfxStatus_MFX_WRN_IN_EXECUTION;
                }
                let status = v::MFXVideoCORE_SyncOperation(
                    self.raw(),
                    sync,
                    remaining.as_millis().clamp(1, 20) as u32,
                );
                if status != v::mfxStatus_MFX_WRN_IN_EXECUTION {
                    break status;
                }
                std::thread::yield_now();
            };
            if status != 0 {
                // mfxBitstream is owned by the outstanding task. Quiesce the
                // session while this stack object and its buffer are still alive.
                v::MFXVideoENCODE_Close(self.raw());
                self.initialized = false;
                self.resources.take();
                return Err(
                    super::encoder::SwitchCandidate(format!("QSV同步未完成（{status}）")).into(),
                );
            }
        }
        let start = stream.DataOffset as usize;
        let end = start
            .checked_add(stream.DataLength as usize)
            .context("QSV码流长度溢出")?;
        ensure!(end <= self.buffer.len() && start < end, "QSV返回无效码流");
        let output_time = output_timestamp(&mut self.timestamps, stream.TimeStamp)?;
        Ok(vec![Encoded {
            data: self.buffer[start..end].to_vec(),
            keyframe: stream.FrameType & v::MFX_FRAMETYPE_IDR as u16 != 0
                || (self.format.codec == Codec::Av1
                    && crate::media::av1::parameters(&self.buffer[start..end]).is_some()
                    && stream.FrameType & v::MFX_FRAMETYPE_I as u16 != 0),
            timestamp_100ns: output_time,
            is_new: true,
            timing: None,
            format: self.format,
            color: self.conversion.color.space(None),
        }])
    }
}
unsafe fn slice<'a, T>(data: *const T, count: u16) -> Result<&'a [T]> {
    unsafe {
        ensure!(
            count <= 1024 && (count == 0 || !data.is_null()),
            "QSV能力数组无效"
        );
        Ok(if count == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(data, count as usize)
        })
    }
}
fn output_capacity(size: (u32, u32), format: Format, params: &v::mfxVideoParam) -> Result<usize> {
    // Complex IDRs can exceed the original fixed 1MiB allocation. On the Intel
    // driver this can surface from SyncOperation, after the input was accepted,
    // too late for the unsubmitted-input grow/retry path. Reserve a whole raw
    // frame plus headers up front, and honor the driver's queried requirement.
    const LIMIT: usize = 64 * 1024 * 1024;
    let pixels = size.0.div_ceil(16) as usize * 16 * size.1.div_ceil(16) as usize * 16;
    let samples = if format.chroma == 3 {
        pixels * 3
    } else {
        pixels * 3 / 2
    };
    let raw = samples * if format.depth > 8 { 2 } else { 1 };
    let driver = unsafe {
        let mfx = params.__bindgen_anon_1.mfx;
        usize::from(mfx.__bindgen_anon_1.__bindgen_anon_1.BufferSizeInKB)
            * usize::from(mfx.BRCParamMultiplier).max(1)
            * 1000
    };
    ensure!(driver <= LIMIT, "QSV驱动要求的码流缓冲超过64MiB");
    Ok((raw + 64 * 1024).min(LIMIT).max(driver).max(1024 * 1024))
}
fn report_rate(stage: &str, params: &v::mfxVideoParam, extensions: &Extensions, requested: Rate) {
    unsafe {
        let mfx = params.__bindgen_anon_1.mfx;
        let encoding = mfx.__bindgen_anon_1.__bindgen_anon_1;
        let factor = u64::from(mfx.BRCParamMultiplier).max(1);
        tracing::debug!(
            stage,
            requested_bps = requested.target,
            effective_target_bps = u64::from(encoding.__bindgen_anon_2.TargetKbps) * factor * 1000,
            effective_peak_bps = u64::from(encoding.__bindgen_anon_3.MaxKbps) * factor * 1000,
            buffer_bytes = u64::from(encoding.BufferSizeInKB) * factor * 1000,
            rate_control = encoding.RateControlMethod,
            brc_multiplier = factor,
            initial_delay_bytes =
                u64::from(encoding.__bindgen_anon_1.InitialDelayInKB) * factor * 1000,
            nal_hrd = extensions.one.NalHrdConformance,
            vui_hrd = extensions.one.VuiNalHrdParameters,
            gop_frames = encoding.GopPicSize,
            gop_reference_distance = encoding.GopRefDist,
            fps_n = mfx.FrameInfo.FrameRateExtN,
            fps_d = mfx.FrameInfo.FrameRateExtD,
            low_power = mfx.LowPower,
            profile = mfx.CodecProfile,
            level = mfx.CodecLevel,
            shift = mfx.FrameInfo.Shift,
            min_qpi = extensions.two.MinQPI,
            min_qpp = extensions.two.MinQPP,
            max_qpi = extensions.two.MaxQPI,
            max_qpp = extensions.two.MaxQPP,
            max_frame_bytes = extensions.two.MaxFrameSize,
            max_i_bytes = extensions.three.MaxFrameSizeI,
            max_p_bytes = extensions.three.MaxFrameSizeP,
            window_max_kbps = extensions.three.WinBRCMaxAvgKbps,
            window_frames = extensions.three.WinBRCSize,
            low_delay_brc = extensions.three.LowDelayBRC,
            gpb = extensions.three.GPB,
            scenario = extensions.three.ScenarioInfo,
            "QSV effective driver rate parameters"
        );
    }
}
fn set_rate(params: &mut v::mfxVideoParam, rate: Rate) {
    unsafe {
        let mfx = &mut params.__bindgen_anon_1.mfx;
        let peak = rate.peak.max(rate.target) / 1000;
        let factor = peak
            .max(rate.quality_target.bitrate / 1000)
            .div_ceil(u16::MAX as u32)
            .max(1);
        mfx.BRCParamMultiplier = factor as u16;
        let encoding = &mut mfx.__bindgen_anon_1.__bindgen_anon_1;
        encoding.__bindgen_anon_2.TargetKbps = (rate.target / 1000 / factor).max(1) as u16;
        encoding.__bindgen_anon_3.MaxKbps = (peak / factor).max(1) as u16;
        if mfx.CodecId == v::MFX_CODEC_AV1 as u32 {
            // VPL VBR requires at least two average frames plus 1 KB.
            // Size against the selected ceiling AND the 30fps dual-FPS hysteresis
            // floor now so later bandwidth rises or cadence downshifts do not
            // force Query/Reset to enlarge an immutable live VBV.
            let floor_rate = Rate {
                fps: 30.min(rate.fps.max(1)),
                ..rate
            };
            encoding.BufferSizeInKB = av1_minimum_buffer_kb(floor_rate)
                .div_ceil(u64::from(factor))
                .min(u64::from(u16::MAX)) as u16;
            encoding.__bindgen_anon_1.InitialDelayInKB = 0;
        }
        mfx.FrameInfo.FrameRateExtN = rate.fps;
        mfx.FrameInfo.FrameRateExtD = 1;
    }
}

fn av1_minimum_buffer_kb(rate: Rate) -> u64 {
    u64::from(rate.target.max(rate.quality_target.bitrate))
        .div_ceil(u64::from(rate.fps.max(1)) * 8000)
        * 2
        + 1
}
fn av1_buffer_fits(params: &v::mfxVideoParam, rate: Rate) -> bool {
    unsafe {
        let mfx = params.__bindgen_anon_1.mfx;
        mfx.CodecId != v::MFX_CODEC_AV1 as u32
            || u64::from(mfx.__bindgen_anon_1.__bindgen_anon_1.BufferSizeInKB)
                * u64::from(mfx.BRCParamMultiplier).max(1)
                >= av1_minimum_buffer_kb(rate)
    }
}

fn output_timestamp(
    pending: &mut std::collections::VecDeque<(u64, i64)>,
    driver_time: u64,
) -> Result<i64> {
    // GopRefDist=1 is validated: missing driver PTS still has FIFO submission
    // identity. Retire that entry as well, instead of inventing PTS 0 during a
    // drain or mistaking already delivered inputs for cached encoder output.
    let index = pending
        .iter()
        .position(|(clock, _)| *clock == driver_time)
        .unwrap_or(0);
    pending
        .remove(index)
        .map(|(_, original)| original)
        .context("QSV输出缺少对应输入时间戳")
}

fn supports_reset_option(session: v::mfxSession, format: Format) -> bool {
    let mut option = v::mfxExtEncoderResetOption {
        Header: header::<v::mfxExtEncoderResetOption>(v::MFX_EXTBUFF_ENCODER_RESET_OPTION),
        ..Default::default()
    };
    let mut pointers = [ptr::from_mut(&mut option.Header)];
    let mut query = v::mfxVideoParam {
        ExtParam: pointers.as_mut_ptr(),
        NumExtParam: 1,
        ..Default::default()
    };
    query.__bindgen_anon_1.mfx.CodecId = codec(format);
    let status = unsafe { v::MFXVideoENCODE_Query(session, ptr::null_mut(), &mut query) };
    tracing::debug!(
        status,
        supported = status == 0,
        "QSV sequence-reset option support"
    );
    status == 0
}
fn set_live_rate(params: &mut v::mfxVideoParam, rate: Rate) -> Result<()> {
    if !av1_buffer_fits(params, rate) {
        return Err(super::encoder::ReconfigureRequired(
            "QSV新FPS或码率上限需要更大的AV1缓冲".into(),
        )
        .into());
    }
    unsafe {
        let mfx = &mut params.__bindgen_anon_1.mfx;
        let factor = u32::from(mfx.BRCParamMultiplier).max(1);
        let target = (rate.target / 1000 / factor).max(1);
        let peak = (rate.peak.max(rate.target) / 1000 / factor).max(1);
        if peak > u32::from(u16::MAX) || target > u32::from(u16::MAX) {
            return Err(
                super::encoder::ReconfigureRequired("QSV新码率超过当前表示范围".into()).into(),
            );
        }
        let encoding = &mut mfx.__bindgen_anon_1.__bindgen_anon_1;
        encoding.__bindgen_anon_2.TargetKbps = target as u16;
        encoding.__bindgen_anon_3.MaxKbps = peak as u16;
        // Preserve the effective VBV, initial delay and multiplier, including AV1.
        mfx.FrameInfo.FrameRateExtN = rate.fps;
        mfx.FrameInfo.FrameRateExtD = 1;
    }
    Ok(())
}
fn validate_rate(params: &v::mfxVideoParam, requested: Rate) -> Result<()> {
    unsafe {
        let mfx = params.__bindgen_anon_1.mfx;
        let encoding = mfx.__bindgen_anon_1.__bindgen_anon_1;
        let quantum = u64::from(mfx.BRCParamMultiplier).max(1) * 1000;
        let target = u64::from(encoding.__bindgen_anon_2.TargetKbps) * quantum;
        let peak = u64::from(encoding.__bindgen_anon_3.MaxKbps) * quantum;
        let wanted_target = u64::from(requested.target);
        let wanted_peak = u64::from(requested.peak.max(requested.target));
        ensure!(
            target > 0
                && target <= wanted_target
                && wanted_target - target < quantum
                && peak >= target
                && peak <= wanted_peak
                && wanted_peak - peak < quantum,
            "QSV实际码率偏离请求：目标{target}/{wanted_target}，峰值{peak}/{wanted_peak}"
        );
    }
    Ok(())
}

fn same_sequence_rate(a: &v::mfxVideoParam, b: &v::mfxVideoParam) -> bool {
    unsafe {
        let a = a.__bindgen_anon_1.mfx;
        let b = b.__bindgen_anon_1.mfx;
        let ar = a.__bindgen_anon_1.__bindgen_anon_1;
        let br = b.__bindgen_anon_1.__bindgen_anon_1;
        let af = u64::from(a.BRCParamMultiplier).max(1);
        let bf = u64::from(b.BRCParamMultiplier).max(1);
        a.FrameInfo.FrameRateExtD != 0
            && b.FrameInfo.FrameRateExtD != 0
            && u64::from(a.FrameInfo.FrameRateExtN) * u64::from(b.FrameInfo.FrameRateExtD)
                == u64::from(b.FrameInfo.FrameRateExtN) * u64::from(a.FrameInfo.FrameRateExtD)
            && ar.RateControlMethod == br.RateControlMethod
            && u64::from(ar.BufferSizeInKB) * af == u64::from(br.BufferSizeInKB) * bf
            && u64::from(ar.__bindgen_anon_1.InitialDelayInKB) * af
                == u64::from(br.__bindgen_anon_1.InitialDelayInKB) * bf
    }
}
fn same_rate_parameters(a: &v::mfxVideoParam, b: &v::mfxVideoParam) -> bool {
    if !same_sequence_rate(a, b) {
        return false;
    }
    unsafe {
        let a = a.__bindgen_anon_1.mfx;
        let b = b.__bindgen_anon_1.mfx;
        let ar = a.__bindgen_anon_1.__bindgen_anon_1;
        let br = b.__bindgen_anon_1.__bindgen_anon_1;
        let af = u64::from(a.BRCParamMultiplier).max(1);
        let bf = u64::from(b.BRCParamMultiplier).max(1);
        u64::from(ar.__bindgen_anon_2.TargetKbps) * af
            == u64::from(br.__bindgen_anon_2.TargetKbps) * bf
            && u64::from(ar.__bindgen_anon_3.MaxKbps) * af
                == u64::from(br.__bindgen_anon_3.MaxKbps) * bf
    }
}

fn validate(params: &v::mfxVideoParam, size: (u32, u32), format: Format) -> Result<()> {
    unsafe {
        let mfx = params.__bindgen_anon_1.mfx;
        let info = mfx.FrameInfo;
        let dimensions = info.__bindgen_anon_1.__bindgen_anon_1;
        ensure!(
            params.AsyncDepth == 1
                && mfx.CodecId == codec(format)
                && (format.codec != Codec::Av1
                    || mfx.CodecProfile
                        == if format.chroma == 3 {
                            v::MFX_PROFILE_AV1_HIGH
                        } else {
                            v::MFX_PROFILE_AV1_MAIN
                        } as u16)
                && info.FourCC == fourcc(format)
                && info.ChromaFormat == u16::from(format.chroma)
                && (info.BitDepthLuma == u16::from(format.depth)
                    || (format.depth == 8 && info.BitDepthLuma == 0))
                && (info.BitDepthChroma == u16::from(format.depth)
                    || (format.depth == 8 && info.BitDepthChroma == 0))
                && (u32::from(dimensions.CropW), u32::from(dimensions.CropH)) == size
                && mfx.__bindgen_anon_1.__bindgen_anon_1.GopRefDist == 1,
            "QSV驱动修改了必要编码契约"
        );
        Ok(())
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        unsafe {
            if self.initialized {
                v::MFXVideoENCODE_Close(self.raw());
            }
            // Close the session before freeing callback state and its surface handles.
            self.resources.take();
        }
    }
}
