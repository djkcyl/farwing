//! AMF's D3D11 hardware producer. All COM/driver calls stay on its owner thread.
use super::{
    encoder::Encoded,
    format::{Codec, Format, Rate},
    gpu_conversion::Conversion,
};
use anyhow::{Context, Result, ensure};
use openuuyc_amf_sys as a;
use std::ptr::{self, NonNull};
use windows::{Win32::Graphics::Direct3D11::*, core::Interface};

#[derive(Debug, thiserror::Error)]
#[error("AMF {operation} 失败（{status}）")]
struct DriverError {
    status: a::AMF_RESULT,
    operation: String,
}
fn check(status: a::AMF_RESULT, operation: &str) -> Result<()> {
    if status != a::AMF_RESULT_AMF_OK {
        return Err(DriverError {
            status,
            operation: operation.into(),
        }
        .into());
    }
    Ok(())
}
const RATE_NAMES: [(&[u8], &[u8]); 4] = [
    (b"FrameRate\0", b"HevcFrameRate\0"),
    (b"TargetBitrate\0", b"HevcTargetBitrate\0"),
    (b"PeakBitrate\0", b"HevcPeakBitrate\0"),
    (b"VBVBufferSize\0", b"HevcVBVBufferSize\0"),
];

fn wide(name: &[u8]) -> Vec<u16> {
    name.iter().map(|&c| u16::from(c)).collect()
}
fn integer(value: i64) -> a::AMFVariantStruct {
    a::AMFVariantStruct {
        type_: 2,
        __bindgen_anon_1: a::AMFVariantStruct__bindgen_ty_1 { int64Value: value },
    }
}
fn boolean(value: bool) -> a::AMFVariantStruct {
    a::AMFVariantStruct {
        type_: 1,
        __bindgen_anon_1: a::AMFVariantStruct__bindgen_ty_1 {
            boolValue: u8::from(value),
        },
    }
}
fn frame_rate(value: u32) -> a::AMFVariantStruct {
    a::AMFVariantStruct {
        type_: 7,
        __bindgen_anon_1: a::AMFVariantStruct__bindgen_ty_1 {
            rateValue: a::AMFRate { num: value, den: 1 },
        },
    }
}
trait Release {
    unsafe fn release(p: *mut Self);
}
struct Owned<T: Release>(NonNull<T>);
impl<T: Release> Owned<T> {
    unsafe fn take(p: *mut T) -> Result<Self> {
        Ok(Self(NonNull::new(p).context("AMF返回空接口")?))
    }
    fn raw(&self) -> *mut T {
        self.0.as_ptr()
    }
}
impl<T: Release> Drop for Owned<T> {
    fn drop(&mut self) {
        unsafe { T::release(self.raw()) }
    }
}
macro_rules! interface {
    ($t:ty,$vt:ty) => {
        impl Release for $t {
            unsafe fn release(p: *mut Self) {
                unsafe {
                    if let Some(release) = (*(*p).pVtbl).Release {
                        release(p);
                    }
                }
            }
        }
        impl Owned<$t> {
            fn vt(&self) -> &$vt {
                unsafe { &*self.0.as_ref().pVtbl }
            }
        }
    };
}
interface!(a::AMFContext, a::AMFContextVtbl);
interface!(a::AMFComponent, a::AMFComponentVtbl);
interface!(a::AMFSurface, a::AMFSurfaceVtbl);
interface!(a::AMFData, a::AMFDataVtbl);
interface!(a::AMFBuffer, a::AMFBufferVtbl);
interface!(a::AMFCaps, a::AMFCapsVtbl);
interface!(a::AMFIOCaps, a::AMFIOCapsVtbl);

pub(crate) struct Encoder {
    component: Option<Owned<a::AMFComponent>>,
    context: Option<Owned<a::AMFContext>>,
    /// Persistent AMF surface wrapping `conversion.output` (4.51 `0x180c432b0`),
    /// avoiding per-frame `CreateSurfaceFromDX11Native` COM allocations.
    surface: Option<Owned<a::AMFSurface>>,
    surface_forced_keyframe: bool,
    queued_keyframe: bool,
    pending_keyframe: Option<bool>,
    conversion: Conversion,
    format: Format,
    rate: Rate,
    size: (u32, u32),
    maximum: (u32, u32),
    max_bitrate: Option<u32>,
    rate_control: super::encoder_rate::Controller,
    configured_fps: u32,
    rate_properties: [Option<i64>; 4],
    dynamic_vbv: bool,
    _library: libloading::os::windows::Library,
}
impl Encoder {
    pub fn new(
        device: &ID3D11Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: super::format::Color,
    ) -> Result<Self> {
        ensure!(format.valid(), "AMF输入格式无效");
        // Official 4.51 tries [ULTRA_LOW_LATENCY (1), LOW_LATENCY (2)] for both AVC and HEVC.
        let usages: &[i64] = if format.codec == Codec::Av1 {
            &[2]
        } else {
            &[1, 2]
        };
        let paths: &[bool] = if format.chroma == 1 {
            &[true, false]
        } else {
            &[false]
        };
        let mut failure = None;
        for &usage in usages {
            for &compute in paths {
                let candidate = (|| {
                    let conversion = if compute {
                        Conversion::compute(device, size, format, 1, color)?
                    } else {
                        Conversion::pixel(device, size, format, 1, color)?
                    };
                    Self::create(device, size, format, rate, conversion, usage)
                })();
                match candidate {
                    Ok(encoder) => return Ok(encoder),
                    Err(error) => {
                        tracing::debug!(%error, usage, compute, "AMF input/usage candidate rejected");
                        failure = Some(error);
                    }
                }
            }
        }
        Err(failure.context("AMF没有输入候选")?)
    }
    fn create(
        device: &ID3D11Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        conversion: Conversion,
        usage: i64,
    ) -> Result<Self> {
        unsafe {
            let library = libloading::os::windows::Library::load_with_flags("amfrt64.dll", 0x800)?;
            let init = library
                .get::<unsafe extern "C" fn(u64, *mut *mut a::AMFFactory) -> a::AMF_RESULT>(
                    b"AMFInit\0",
                )?;
            let mut factory = ptr::null_mut();
            check(init(0x1_0005_0002_0000, &mut factory), "Init")?;
            ensure!(
                !factory.is_null() && !(*factory).pVtbl.is_null(),
                "AMF工厂无效"
            );
            let factory_vt = &*(*factory).pVtbl;
            let mut context = ptr::null_mut();
            check(
                factory_vt
                    .CreateContext
                    .context("AMF CreateContext接口缺失")?(factory, &mut context),
                "CreateContext",
            )?;
            let context = Owned::<a::AMFContext>::take(context)?;
            check(
                context.vt().InitDX11.context("AMF InitDX11接口缺失")?(
                    context.raw(),
                    device.as_raw(),
                    110,
                ),
                "InitDX11",
            )?;
            let mut component = ptr::null_mut();
            let id = wide(if format.codec == Codec::Av1 {
                a::AMFVideoEncoder_AV1
            } else if format.codec == Codec::H264 {
                a::AMFVideoEncoderVCE_AVC
            } else {
                a::AMFVideoEncoder_HEVC
            });
            check(
                factory_vt
                    .CreateComponent
                    .context("AMF CreateComponent接口缺失")?(
                    factory,
                    context.raw(),
                    id.as_ptr(),
                    &mut component,
                ),
                "CreateComponent",
            )?;
            let component = Owned::<a::AMFComponent>::take(component)?;
            let mut this = Self {
                component: Some(component),
                context: Some(context),
                surface: None,
                surface_forced_keyframe: false,
                queued_keyframe: false,
                pending_keyframe: None,
                conversion,
                format,
                rate,
                size,
                maximum: size,
                max_bitrate: None,
                rate_control: super::encoder_rate::Controller::new(rate),
                configured_fps: rate.fps,
                rate_properties: [None; 4],
                dynamic_vbv: true,
                _library: library,
            };
            this.max_bitrate = this.query_max_bitrate().ok();
            let rate = this.clamp_rate(rate);
            this.rate = rate;
            this.rate_control = super::encoder_rate::Controller::new(rate);
            if format.codec == Codec::Av1 {
                this.configure_av1(size, rate)?;
            } else {
                this.set_initial(b"Usage\0", b"HevcUsage\0", integer(usage))?;
                this.set_initial(
                    b"FrameSize\0",
                    b"HevcFrameSize\0",
                    a::AMFVariantStruct {
                        type_: 5,
                        __bindgen_anon_1: a::AMFVariantStruct__bindgen_ty_1 {
                            sizeValue: a::AMFSize {
                                width: size.0 as i32,
                                height: size.1 as i32,
                            },
                        },
                    },
                )?;
                this.set_initial(
                    b"QualityPreset\0",
                    b"HevcQualityPreset\0",
                    integer(if format.codec == Codec::H265 { 10 } else { 1 }),
                )?;
                this.set_initial(
                    b"RateControlMethod\0",
                    b"HevcRateControlMethod\0",
                    // AVC latency-constrained VBR reduces coded repeats during
                    // scene/IDR recovery at the same target and peak budget.
                    // Select it before Init; runtime property acceptance alone
                    // does not establish that this driver changed its RC mode.
                    integer(if format.codec == Codec::H264 { 3 } else { 2 }),
                )?;
                this.set_initial(b"FrameRate\0", b"HevcFrameRate\0", frame_rate(rate.fps))?;
                this.set_initial(
                    b"TargetBitrate\0",
                    b"HevcTargetBitrate\0",
                    integer(rate.target.into()),
                )?;
                this.set_initial(
                    b"PeakBitrate\0",
                    b"HevcPeakBitrate\0",
                    integer(rate.peak.max(rate.target).into()),
                )?;
                this.set_initial(
                    b"VBVBufferSize\0",
                    b"HevcVBVBufferSize\0",
                    integer(vbv(rate)),
                )?;
                this.set_initial(b"EnableVBAQ\0", b"HevcEnableVBAQ\0", boolean(true))?;
                this.set_initial(b"EnforceHRD\0", b"HevcEnforceHRD\0", boolean(false))?;
                this.set_initial(
                    b"HighMotionQualityBoostEnable\0",
                    b"HevcHighMotionQualityBoostEnable\0",
                    boolean(false),
                )?;
                this.set_initial(b"QueryTimeout\0", b"HevcQueryTimeout\0", integer(10))?;
                this.set_initial(
                    b"LowLatencyInternal\0",
                    b"LowLatencyInternal\0",
                    boolean(true),
                )?;
                // Keep overflow protection: disabling it can exceed the target
                // substantially on difficult AVC content. Runtime VBV headroom
                // reduces the repeated pictures caused by ordinary IDR bursts.
                this.set_initial(
                    b"RateControlSkipFrameEnable\0",
                    b"HevcRateControlSkipFrameEnable\0",
                    boolean(true),
                )?;
                this.set_initial(
                    b"FillerDataEnable\0",
                    b"HevcFillerDataEnable\0",
                    boolean(false),
                )?;
                if format.codec == Codec::H264 {
                    for (name, value) in [
                        (b"BPicturesPattern\0".as_slice(), integer(0)),
                        (b"IDRPeriod\0", integer(0)),
                        (b"SlicesPerFrame\0", integer(1)),
                        (b"CABACEnable\0", integer(1)),
                        (b"DeBlockingFilter\0", boolean(true)),
                        (b"EnableVBAQ\0", boolean(true)),
                    ] {
                        this.set_initial(name, name, value)?;
                    }
                } else {
                    for (name, value) in [
                        (b"HevcColorBitDepth\0".as_slice(), i64::from(format.depth)),
                        (b"HevcHeaderInsertionMode\0", 2),
                        (b"HevcOutputMode\0", 0),
                        (b"HevcGOPSize\0", 1_000_000),
                        (b"HevcSlicesPerFrame\0", 1),
                    ] {
                        this.set_initial(name, name, integer(value))?;
                    }
                }
                let color = this.conversion.color.space(None);
                // The GPU conversion already produced YUV. Explicitly describe
                // that matrix/range instead of AMF's size-dependent defaults.
                this.set_initial(
                    a::AMF_VIDEO_ENCODER_OUTPUT_COLOR_PROFILE,
                    a::AMF_VIDEO_ENCODER_HEVC_OUTPUT_COLOR_PROFILE,
                    integer(color_profile(this.conversion.color)),
                )?;
                if format.codec == Codec::H265 {
                    // Official 4.51 explicitly disables multi-hw-instance HEVC encode
                    // to avoid reordering/latency jitter across VCN engines.
                    this.log_hw_instances();
                }
                this.set_initial(
                    b"OutColorPrimaries\0",
                    b"HevcOutColorPrimaries\0",
                    integer(color.primaries.into()),
                )?;
                this.set_initial(
                    a::AMF_VIDEO_ENCODER_OUTPUT_TRANSFER_CHARACTERISTIC,
                    a::AMF_VIDEO_ENCODER_HEVC_OUTPUT_TRANSFER_CHARACTERISTIC,
                    integer(color.transfer.into()),
                )?;
                this.set_initial(
                    b"OutMatrixCoeff\0",
                    b"HevcOutMatrixCoeff\0",
                    integer(color.matrix.into()),
                )?;
                this.set_initial(
                    b"FullRangeColor\0",
                    b"HevcNominalRange\0",
                    boolean(color.range == 2),
                )?;
            }
            let native = match (format.chroma, format.depth) {
                (1, 8) => 1,
                (1, 10) => 10,
                (3, 8) => 15,
                (3, 10) => 16,
                _ => unreachable!(),
            };
            let comp = this.component.as_ref().unwrap();
            check(
                comp.vt().Init.context("AMF Init接口缺失")?(
                    comp.raw(),
                    native,
                    size.0 as i32,
                    size.1 as i32,
                ),
                "Encoder Init",
            )?;
            for index in 0..4 {
                this.rate_properties[index] = this.read_rate_property(index).ok();
            }
            let effective_fps = this.rate_properties[0]
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0)
                .unwrap_or(rate.fps);
            let actual = Rate {
                fps: effective_fps,
                target: this.rate_properties[1]
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0)
                    .unwrap_or(rate.target),
                peak: this.rate_properties[2]
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0)
                    .unwrap_or(rate.peak),
                ..rate
            };
            this.configured_fps = actual.fps;
            this.rate = actual;
            this.rate_control = super::encoder_rate::Controller::new(actual);
            this.maximum = this.query_maximum(native).unwrap_or(size);
            this.report_parameters("initialized");
            ensure!(
                size.0 <= this.maximum.0 && size.1 <= this.maximum.1,
                "AMF尺寸超出实际能力"
            );
            let context = this.context.as_ref().unwrap();
            let mut surface = ptr::null_mut();
            check(
                context
                    .vt()
                    .CreateSurfaceFromDX11Native
                    .context("AMF DX11Surface接口缺失")?(
                    context.raw(),
                    this.conversion.output.as_raw(),
                    &mut surface,
                    ptr::null_mut(),
                ),
                "CreateSurfaceFromDX11Native",
            )?;
            this.surface = Some(Owned::<a::AMFSurface>::take(surface)?);
            Ok(this)
        }
    }
    fn query_max_bitrate(&self) -> Result<u32> {
        unsafe {
            let comp = self.component.as_ref().context("AMF编码器已关闭")?;
            let mut caps = ptr::null_mut();
            check(
                comp.vt().GetCaps.context("AMF能力接口缺失")?(comp.raw(), &mut caps),
                "GetCaps",
            )?;
            let caps = Owned::<a::AMFCaps>::take(caps)?;
            let mut value = a::AMFVariantStruct::default();
            let name = if self.format.codec == Codec::Av1 {
                a::AMF_VIDEO_ENCODER_AV1_CAP_MAX_BITRATE
            } else if self.format.codec == Codec::H265 {
                b"HevcMaxBitrate\0".as_slice()
            } else {
                b"MaxBitrate\0".as_slice()
            };
            check(
                caps.vt().GetProperty.context("AMF能力属性接口缺失")?(
                    caps.raw(),
                    wide(name).as_ptr(),
                    &mut value,
                ),
                "MaxBitrate",
            )?;
            ensure!(
                value.type_ == 2 && value.__bindgen_anon_1.int64Value > 0,
                "AMF最大码率无效"
            );
            Ok(u32::try_from(value.__bindgen_anon_1.int64Value).unwrap_or(u32::MAX))
        }
    }
    fn clamp_rate(&self, mut rate: Rate) -> Rate {
        if let Some(maximum) = self.max_bitrate {
            if rate.peak.max(rate.target) > maximum {
                rate.target = rate.target.min(maximum);
                rate.peak = rate.peak.min(maximum).max(rate.target);
                tracing::debug!(maximum, "AMF bitrate clamped by hardware MaxBitrate");
            }
        }
        rate
    }
    fn report_parameters(&self, stage: &str) {
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let Some(component) = self.component.as_ref() else {
            return;
        };
        let Some(get) = component.vt().GetProperty else {
            return;
        };
        let mut values = serde_json::Map::new();
        for (avc, hevc) in [
            ("FrameRate", "HevcFrameRate"),
            ("TargetBitrate", "HevcTargetBitrate"),
            ("PeakBitrate", "HevcPeakBitrate"),
            ("VBVBufferSize", "HevcVBVBufferSize"),
            ("Usage", "HevcUsage"),
            ("QualityPreset", "HevcQualityPreset"),
            ("RateControlMethod", "HevcRateControlMethod"),
            ("QueryTimeout", "HevcQueryTimeout"),
            ("LowLatencyInternal", "LowLatencyInternal"),
            ("EnablePreAnalysis", "HevcEnablePreAnalysis"),
            (
                "RateControlPreanalysisEnable",
                "HevcRateControlPreAnalysisEnable",
            ),
            (
                "RateControlSkipFrameEnable",
                "HevcRateControlSkipFrameEnable",
            ),
            ("EnforceHRD", "HevcEnforceHRD"),
            ("FillerDataEnable", "HevcFillerDataEnable"),
            ("MinQP", "HevcMinQP_I"),
            ("MaxQP", "HevcMaxQP_I"),
        ] {
            let name = match self.format.codec {
                Codec::H264 => avc.to_owned(),
                Codec::H265 => hevc.to_owned(),
                Codec::Av1 => format!("Av1{avc}"),
            };
            let mut value = a::AMFVariantStruct::default();
            unsafe {
                let result = get(
                    component.raw(),
                    wide(format!("{name}\0").as_bytes()).as_ptr(),
                    &mut value,
                );
                if result != a::AMF_RESULT_AMF_OK {
                    values.insert(name, serde_json::json!({"status":result}));
                    continue;
                }
                let field = match value.type_ {
                    1 => serde_json::json!(value.__bindgen_anon_1.boolValue != 0),
                    2 => serde_json::json!(value.__bindgen_anon_1.int64Value),
                    7 => {
                        let r = value.__bindgen_anon_1.rateValue;
                        serde_json::json!({"num":r.num,"den":r.den})
                    }
                    _ => serde_json::json!({"type":value.type_}),
                };
                values.insert(name, field);
            }
        }
        tracing::debug!(stage,?self.format,parameters=%serde_json::Value::Object(values),"AMF reported encoder parameters");
    }
    fn set_initial(&self, avc: &[u8], hevc: &[u8], value: a::AMFVariantStruct) -> Result<()> {
        let result = self.set(avc, hevc, value);
        // Official 4.51 mandatory set:
        // AVC: Usage, FrameSize; HEVC: HevcUsage, HevcFrameSize, HevcColorBitDepth;
        // AV1: Av1Usage, Av1FrameSize, Av1ColorBitDepth.
        // All other tuning/rate properties log and continue so Init & probe decide.
        let mandatory = match self.format.codec {
            Codec::H264 => matches!(avc, b"Usage\0" | b"FrameSize\0"),
            Codec::H265 => matches!(
                hevc,
                b"HevcUsage\0" | b"HevcFrameSize\0" | b"HevcColorBitDepth\0"
            ),
            Codec::Av1 => matches!(
                avc,
                b"Av1Usage\0" | b"Av1FrameSize\0" | b"Av1ColorBitDepth\0"
            ),
        };
        if mandatory {
            return result;
        }
        if let Err(error) = result {
            tracing::debug!(%error, "AMF initial property rejected; continuing actual probe");
        }
        Ok(())
    }
    fn property_name(&self, avc: &[u8], hevc: &[u8]) -> Vec<u16> {
        let av1;
        wide(if self.format.codec == Codec::Av1 {
            if avc.starts_with(b"Av1") {
                avc
            } else {
                av1 = [b"Av1".as_slice(), avc].concat();
                &av1
            }
        } else if self.format.codec == Codec::H264 {
            avc
        } else {
            hevc
        })
    }
    fn read_rate_property(&self, index: usize) -> Result<i64> {
        let (avc, hevc) = RATE_NAMES[index];
        let name = self.property_name(avc, hevc);
        let comp = self.component.as_ref().context("AMF编码器已关闭")?;
        let mut value = a::AMFVariantStruct::default();
        unsafe {
            check(
                comp.vt().GetProperty.context("AMF GetProperty接口缺失")?(
                    comp.raw(),
                    name.as_ptr(),
                    &mut value,
                ),
                "rate property readback",
            )?;
            if index == 0 {
                ensure!(value.type_ == 7, "AMF帧率属性类型无效");
                let fps = value.__bindgen_anon_1.rateValue;
                ensure!(
                    fps.den != 0 && fps.num != 0 && fps.num % fps.den == 0,
                    "AMF帧率读回无效"
                );
                Ok(i64::from(fps.num / fps.den))
            } else {
                ensure!(
                    value.type_ == 2 && value.__bindgen_anon_1.int64Value > 0,
                    "AMF码率属性读回无效"
                );
                Ok(value.__bindgen_anon_1.int64Value)
            }
        }
    }
    fn set(&self, avc: &[u8], hevc: &[u8], value: a::AMFVariantStruct) -> Result<()> {
        let name = self.property_name(avc, hevc);
        let comp = self.component.as_ref().context("AMF编码器已关闭")?;
        unsafe {
            check(
                comp.vt().SetProperty.context("AMF SetProperty接口缺失")?(
                    comp.raw(),
                    name.as_ptr(),
                    value,
                ),
                &String::from_utf16_lossy(name.strip_suffix(&[0]).unwrap_or(&name)),
            )
        }
    }
    fn configure_av1(&self, size: (u32, u32), rate: Rate) -> Result<()> {
        let color = self.conversion.color.space(None);
        // Same rule as AVC/HEVC: only usage and depth are mandatory. Drivers
        // differ in the optional properties they accept (the 780M rejects the
        // output matrix coefficient for every codec), so Init and the output
        // probe decide, not a single rejected tuning or colour property.
        for (name, value) in [
            (a::AMF_VIDEO_ENCODER_AV1_USAGE, 2),
            (a::AMF_VIDEO_ENCODER_AV1_ENCODING_LATENCY_MODE, 3),
            (a::AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET, 100),
            (a::AMF_VIDEO_ENCODER_AV1_PROFILE, 1),
            (
                a::AMF_VIDEO_ENCODER_AV1_OUTPUT_COLOR_PROFILE,
                color_profile(self.conversion.color),
            ),
            (
                a::AMF_VIDEO_ENCODER_AV1_COLOR_BIT_DEPTH,
                self.format.depth as i64,
            ),
            (a::AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD, 1),
            (a::AMF_VIDEO_ENCODER_AV1_TARGET_BITRATE, rate.target as i64),
            (
                a::AMF_VIDEO_ENCODER_AV1_PEAK_BITRATE,
                rate.peak.max(rate.target) as i64,
            ),
            (
                a::AMF_VIDEO_ENCODER_AV1_VBV_BUFFER_SIZE,
                (i64::from(rate.peak.max(rate.target)) / i64::from(rate.buffer_fps())).max(1),
            ),
            (a::AMF_VIDEO_ENCODER_AV1_INITIAL_VBV_BUFFER_FULLNESS, 0),
            (a::AMF_VIDEO_ENCODER_AV1_INTRA_PERIOD, 0),
            (a::AMF_VIDEO_ENCODER_AV1_HEADER_INSERTION_MODE, 2),
            (a::AMF_VIDEO_ENCODER_AV1_NUM_TEMPORAL_LAYERS, 1),
            (a::AMF_VIDEO_ENCODER_AV1_QUERY_TIMEOUT, 10),
            (
                a::AMF_VIDEO_ENCODER_AV1_OUTPUT_COLOR_PRIMARIES,
                color.primaries as i64,
            ),
            (
                a::AMF_VIDEO_ENCODER_AV1_OUTPUT_TRANSFER_CHARACTERISTIC,
                color.transfer as i64,
            ),
            (
                a::AMF_VIDEO_ENCODER_AV1_OUTPUT_MATRIX_COEFF,
                color.matrix as i64,
            ),
        ] {
            self.set_initial(name, name, integer(value))?;
        }
        self.set_initial(
            a::AMF_VIDEO_ENCODER_AV1_OUTPUT_FULL_RANGE_COLOR,
            a::AMF_VIDEO_ENCODER_AV1_OUTPUT_FULL_RANGE_COLOR,
            boolean(color.range == 2),
        )?;
        for name in [
            a::AMF_VIDEO_ENCODER_AV1_PRE_ANALYSIS_ENABLE,
            a::AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_PREENCODE,
            a::AMF_VIDEO_ENCODER_AV1_TILE_GROUP_OBU,
            a::AMF_VIDEO_ENCODER_AV1_ENFORCE_HRD,
            a::AMF_VIDEO_ENCODER_AV1_FILLER_DATA,
        ] {
            self.set_initial(name, name, boolean(false))?;
        }
        // Older AV1 runtimes have no B-picture properties and only encode
        // forward frames. On runtimes exposing them, keep reordering disabled.
        for name in [
            a::AMF_VIDEO_ENCODER_AV1_MAX_CONSECUTIVE_BPICTURES,
            a::AMF_VIDEO_ENCODER_AV1_B_PIC_PATTERN,
        ] {
            self.set_initial(name, name, integer(0))?;
        }
        // VCN4 (RX 7000, 780M) only codes 64x16-aligned pictures, and the
        // default 64X16_ONLY mode rejects every other size, 1080p included.
        // NO_RESTRICTIONS pads instead; `output` declares the real size.
        self.set_initial(
            a::AMF_VIDEO_ENCODER_AV1_ALIGNMENT_MODE,
            a::AMF_VIDEO_ENCODER_AV1_ALIGNMENT_MODE,
            integer(3),
        )?;
        self.set_initial(
            a::AMF_VIDEO_ENCODER_AV1_FRAMESIZE,
            a::AMF_VIDEO_ENCODER_AV1_FRAMESIZE,
            a::AMFVariantStruct {
                type_: 5,
                __bindgen_anon_1: a::AMFVariantStruct__bindgen_ty_1 {
                    sizeValue: a::AMFSize {
                        width: size.0 as i32,
                        height: size.1 as i32,
                    },
                },
            },
        )?;
        self.set_initial(
            a::AMF_VIDEO_ENCODER_AV1_FRAMERATE,
            a::AMF_VIDEO_ENCODER_AV1_FRAMERATE,
            frame_rate(rate.fps),
        )
    }
    fn log_hw_instances(&self) {
        unsafe {
            let Some(comp) = self.component.as_ref() else {
                return;
            };
            let Some(get_caps) = comp.vt().GetCaps else {
                return;
            };
            let mut caps = ptr::null_mut();
            if get_caps(comp.raw(), &mut caps) != a::AMF_RESULT_AMF_OK {
                return;
            }
            let Ok(caps) = Owned::<a::AMFCaps>::take(caps) else {
                return;
            };
            let Some(get_prop) = caps.vt().GetProperty else {
                return;
            };
            let mut count = a::AMFVariantStruct::default();
            if get_prop(
                caps.raw(),
                wide(a::AMF_VIDEO_ENCODER_HEVC_CAP_NUM_OF_HW_INSTANCES).as_ptr(),
                &mut count,
            ) == a::AMF_RESULT_AMF_OK
                && count.type_ == 2
            {
                tracing::debug!(
                    instances = count.__bindgen_anon_1.int64Value,
                    "AMF HEVC HW instances detected; multi-hw-instance encode disabled (4.51 policy)"
                );
            }
        }
    }
    fn query_maximum(&self, native: i32) -> Result<(u32, u32)> {
        unsafe {
            let comp = self.component.as_ref().unwrap();
            let mut caps = ptr::null_mut();
            check(
                comp.vt().GetCaps.context("AMF GetCaps接口缺失")?(comp.raw(), &mut caps),
                "GetCaps",
            )?;
            let caps = Owned::<a::AMFCaps>::take(caps)?;
            let mut input = ptr::null_mut();
            check(
                caps.vt().GetInputCaps.context("AMF GetInputCaps接口缺失")?(
                    caps.raw(),
                    &mut input,
                ),
                "GetInputCaps",
            )?;
            let input = Owned::<a::AMFIOCaps>::take(input)?;
            let vt = input.vt();
            let count = vt.GetNumOfFormats.context("AMF GetNumOfFormats接口缺失")?(input.raw());
            ensure!((0..=128).contains(&count), "AMF格式能力无效");
            let mut supported = false;
            for index in 0..count {
                let (mut format, mut is_native) = (0, 0u8);
                check(
                    vt.GetFormatAt.context("AMF GetFormatAt接口缺失")?(
                        input.raw(),
                        index,
                        &mut format,
                        &mut is_native,
                    ),
                    "GetFormatAt",
                )?;
                supported |= format == native;
            }
            ensure!(supported, "AMF实际能力不支持请求格式");
            let (mut min_w, mut max_w, mut min_h, mut max_h) = (0, 0, 0, 0);
            vt.GetWidthRange.context("AMF GetWidthRange接口缺失")?(
                input.raw(),
                &mut min_w,
                &mut max_w,
            );
            vt.GetHeightRange.context("AMF GetHeightRange接口缺失")?(
                input.raw(),
                &mut min_h,
                &mut max_h,
            );
            ensure!(
                (1..=16384).contains(&max_w) && (1..=16384).contains(&max_h),
                "AMF最大尺寸无效"
            );
            Ok((max_w as u32, max_h as u32))
        }
    }
    pub fn maximum_size(&self) -> (u32, u32) {
        self.maximum
    }
    pub fn configure(&mut self, rate: Rate) -> Result<bool> {
        let clamped = self.clamp_rate(rate);
        let Some(update) = self.rate_control.decide(clamped) else {
            return Ok(false);
        };
        let eff = self.clamp_rate(update.rate);
        let changed_quality = update.quality_changed || self.rate.quality != eff.quality;
        let values = [
            i64::from(eff.fps),
            i64::from(eff.target),
            i64::from(eff.peak.max(eff.target)),
            runtime_vbv(eff, self.format.codec),
        ];
        // Raise the peak before the target; lower the target before the peak.
        let order = if self.rate_properties[1].is_none_or(|old| values[1] > old) {
            [0, 2, 1, 3]
        } else {
            [0, 1, 2, 3]
        };
        for index in order {
            if self.rate_properties[index] == Some(values[index])
                || (index == 3 && !self.dynamic_vbv)
            {
                continue;
            }
            let (avc, hevc) = RATE_NAMES[index];
            let value = if index == 0 {
                frame_rate(eff.fps)
            } else {
                integer(values[index])
            };
            if let Err(error) = self.set(avc, hevc, value) {
                let status = error.downcast_ref::<DriverError>().map(|e| e.status);
                if index == 3
                    && matches!(
                        status,
                        Some(a::AMF_RESULT_AMF_NOT_SUPPORTED | a::AMF_RESULT_AMF_NOT_IMPLEMENTED)
                    )
                {
                    self.dynamic_vbv = false;
                    tracing::warn!(%error, actual_vbv = ?self.rate_properties[3], "AMF runtime VBV unavailable; retaining driver buffer");
                    continue;
                }
                let busy = matches!(
                    status,
                    Some(a::AMF_RESULT_AMF_REPEAT | a::AMF_RESULT_AMF_INPUT_FULL)
                );
                if busy && self.rate_control.retry_later() {
                    tracing::warn!(%error, reason = update.reason(), ?self.rate_properties, "AMF rate update busy; retry deferred");
                    return Ok(false);
                }
                // Official 4.51 (`0x180c2de70`) tolerates individual runtime property
                // rejections by logging and continuing rather than killing the HW session.
                tracing::warn!(%error, index, requested = values[index], "AMF runtime rate property rejected; continuing");
                continue;
            }
            let actual = match self.read_rate_property(index) {
                Ok(actual) => actual,
                Err(error) => {
                    if index == 3 {
                        self.dynamic_vbv = false;
                    }
                    tracing::debug!(%error, index, "AMF rate property readback unavailable; assuming requested value");
                    values[index]
                }
            };
            self.rate_properties[index] = Some(actual);
            if actual != values[index] {
                if index == 3 {
                    self.dynamic_vbv = false;
                }
                tracing::debug!(
                    index,
                    requested = values[index],
                    actual,
                    "AMF driver clamped runtime rate property; adopting effective value"
                );
            }
            match index {
                0 => {
                    self.configured_fps = u32::try_from(actual).unwrap_or(u32::MAX).max(1);
                    self.rate.fps = self.configured_fps;
                }
                1 => self.rate.target = u32::try_from(actual).unwrap_or(u32::MAX),
                2 => self.rate.peak = u32::try_from(actual).unwrap_or(u32::MAX),
                _ => {}
            }
        }
        self.rate.observed_fps = eff.observed_fps;
        self.rate.quality = eff.quality;
        self.rate.quality_target = eff.quality_target;
        // Commit the requested `update` so `rate_control` deduplicates identical
        // inputs instead of re-issuing SetProperty every frame when AMF clamps
        // or rejects a runtime property; `self.rate`/`self.configured_fps` still
        // hold the driver-effective readback values.
        self.rate_control.commit(update);
        tracing::debug!(
            reason = update.reason(),
            requested_fps = rate.fps,
            configured_fps = self.configured_fps,
            buffer_fps = eff.buffer_fps(),
            properties = ?self.rate_properties,
            "AMF rate parameters applied"
        );
        self.report_parameters("reconfigured");
        Ok(changed_quality)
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
        if self.pending_keyframe.is_some() {
            self.queued_keyframe |= keyframe;
            return self.output(cancel);
        }
        let keyframe = keyframe || std::mem::take(&mut self.queued_keyframe);
        self.conversion.convert(texture)?;
        unsafe {
            let surface = self.surface.as_ref().context("AMF持久输入表面未初始化")?;
            let vt = surface.vt();
            vt.SetPts.context("AMF SetPts接口缺失")?(surface.raw(), timestamp);
            vt.SetDuration.context("AMF SetDuration接口缺失")?(
                surface.raw(),
                10_000_000 / i64::from(self.configured_fps.max(1)),
            );
            if keyframe || self.surface_forced_keyframe {
                // Mark forced-keyframe dirty BEFORE setting properties so a partial
                // failure on 2nd/3rd property cannot leave ForcePictureType=2 latched.
                if keyframe {
                    self.surface_forced_keyframe = true;
                }
                let settings: Vec<(&[u8], a::AMFVariantStruct)> =
                    if self.format.codec == Codec::H264 {
                        vec![
                            (b"ForcePictureType\0", integer(if keyframe { 2 } else { 0 })),
                            (b"InsertSPS\0", boolean(keyframe)),
                            (b"InsertPPS\0", boolean(keyframe)),
                        ]
                    } else if self.format.codec == Codec::Av1 {
                        vec![
                            (
                                a::AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE,
                                integer(if keyframe { 1 } else { 0 }),
                            ),
                            (
                                a::AMF_VIDEO_ENCODER_AV1_FORCE_INSERT_SEQUENCE_HEADER,
                                boolean(keyframe),
                            ),
                        ]
                    } else {
                        vec![
                            (
                                b"HevcForcePictureType\0",
                                integer(if keyframe { 2 } else { 0 }),
                            ),
                            (b"HevcInsertHeader\0", boolean(keyframe)),
                        ]
                    };
                for (name, value) in settings {
                    check(
                        vt.SetProperty.context("AMF surface SetProperty接口缺失")?(
                            surface.raw(),
                            wide(name).as_ptr(),
                            value,
                        ),
                        "force IDR",
                    )?;
                }
                if !keyframe {
                    self.surface_forced_keyframe = false;
                }
            }
            let comp = self.component.as_ref().unwrap();
            let submit = comp.vt().SubmitInput.context("AMF SubmitInput接口缺失")?;
            let mut accepted = false;
            for attempt in 0..500 {
                ensure!(
                    !cancel.load(std::sync::atomic::Ordering::Acquire),
                    "编码已取消"
                );
                let status = submit(comp.raw(), surface.raw().cast());
                if status == a::AMF_RESULT_AMF_OK {
                    accepted = true;
                    break;
                }
                if status != a::AMF_RESULT_AMF_INPUT_FULL && status != a::AMF_RESULT_AMF_REPEAT {
                    check(status, "SubmitInput")?;
                }
                super::encoder::retry_pause(attempt);
            }
            ensure!(accepted, "AMF提交输入超过500次尝试");
            self.pending_keyframe = Some(keyframe);
        }
        self.output(cancel)
    }
    fn output(&mut self, cancel: &std::sync::atomic::AtomicBool) -> Result<Vec<Encoded>> {
        unsafe {
            let comp = self.component.as_ref().unwrap();
            let mut data = ptr::null_mut();
            for attempt in 0..500 {
                // Keep pending native input alive until Terminate in Drop.
                ensure!(
                    !cancel.load(std::sync::atomic::Ordering::Acquire),
                    "编码已取消"
                );
                let status = comp.vt().QueryOutput.context("AMF QueryOutput接口缺失")?(
                    comp.raw(),
                    &mut data,
                );
                if status != a::AMF_RESULT_AMF_OK && status != a::AMF_RESULT_AMF_REPEAT {
                    self.pending_keyframe = None;
                    // Keep the outstanding surface alive until the encoder is closed.
                    if !data.is_null() {
                        drop(Owned::<a::AMFData>::take(data)?);
                    }
                    check(status, "QueryOutput")?;
                }
                if !data.is_null() {
                    break;
                }
                super::encoder::retry_pause(attempt);
            }
            ensure!(!data.is_null(), "AMF拉取输出超过500次尝试");
            let requested_keyframe = self.pending_keyframe.take().unwrap_or(false);
            let data = Owned::<a::AMFData>::take(data)?;
            let iid = a::AMFGuid {
                data1: 0xb04b7248,
                data2: 0xb6f0,
                data3: 0x4321,
                data41: 0xb6,
                data42: 0x91,
                data43: 0xba,
                data44: 0xa4,
                data45: 0x74,
                data46: 0x0f,
                data47: 0x9f,
                data48: 0xcb,
            };
            let mut buffer = ptr::null_mut();
            check(
                data.vt()
                    .QueryInterface
                    .context("AMF QueryInterface接口缺失")?(
                    data.raw(), &iid, &mut buffer
                ),
                "Buffer interface",
            )?;
            let buffer = Owned::<a::AMFBuffer>::take(buffer.cast())?;
            let size = buffer.vt().GetSize.context("AMF GetSize接口缺失")?(buffer.raw());
            let bytes =
                buffer.vt().GetNative.context("AMF GetNative接口缺失")?(buffer.raw()).cast::<u8>();
            ensure!(
                !bytes.is_null() && size > 0 && size <= 64 * 1024 * 1024,
                "AMF输出码流无效"
            );
            let mut kind = a::AMFVariantStruct::default();
            let name = wide(if self.format.codec == Codec::Av1 {
                a::AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE
            } else if self.format.codec == Codec::H264 {
                b"OutputDataType\0"
            } else {
                b"HevcOutputDataType\0"
            });
            let status = buffer.vt().GetProperty.context("AMF GetProperty接口缺失")?(
                buffer.raw(),
                name.as_ptr(),
                &mut kind,
            );
            let keyframe = if status == a::AMF_RESULT_AMF_OK && kind.type_ == 2 {
                kind.__bindgen_anon_1.int64Value == 0
            } else {
                tracing::debug!(
                    status,
                    "AMF frame type unavailable; preserving requested type"
                );
                requested_keyframe
            };
            let data = std::slice::from_raw_parts(bytes, size).to_vec();
            let frame = Encoded {
                data: if self.format.codec == Codec::Av1 {
                    // AV1 has no cropping syntax for the driver's alignment
                    // padding, so the sequence header carries the padded size.
                    openuuyc_codec::syntax::av1::visible::declare(data, self.size)
                } else {
                    data
                },
                keyframe,
                timestamp_100ns: buffer.vt().GetPts.context("AMF GetPts接口缺失")?(
                    buffer.raw(),
                ),
                is_new: true,
                timing: None,
                format: self.format,
                color: self.conversion.color.space(None),
            };
            Ok(vec![frame])
        }
    }
}
fn vbv(rate: Rate) -> i64 {
    i64::from(rate.peak.max(rate.target))
}
fn runtime_vbv(rate: Rate, codec: Codec) -> i64 {
    let peak = rate.peak.max(rate.target);
    let buffer_fps = rate.buffer_fps();
    if codec == Codec::Av1 {
        return (i64::from(peak) / i64::from(buffer_fps)).max(1);
    }
    i64::from(Rate::vbv_bits(peak, buffer_fps)).max(1)
}
fn color_profile(color: super::format::Color) -> i64 {
    if color.is_hdr() {
        a::AMF_VIDEO_CONVERTER_COLOR_PROFILE_ENUM_AMF_VIDEO_CONVERTER_COLOR_PROFILE_FULL_2020.into()
    } else {
        a::AMF_VIDEO_CONVERTER_COLOR_PROFILE_ENUM_AMF_VIDEO_CONVERTER_COLOR_PROFILE_601.into()
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            if let Some(comp) = self.component.as_ref() {
                if let Some(terminate) = comp.vt().Terminate {
                    terminate(comp.raw());
                }
            }
            self.pending_keyframe = None;
            self.surface.take();
            self.component.take();
            if let Some(context) = self.context.as_ref() {
                if let Some(terminate) = context.vt().Terminate {
                    terminate(context.raw());
                }
            }
            self.context.take();
        }
    }
}
