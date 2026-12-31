//! DirectShow virtual camera source filter (x64 & x86).
//!
//! Implements `IBaseFilter` / `IMediaFilter` / `IPersist`, `IPin` / `IAMStreamConfig` /
//! `IKsPropertySet`, `IEnumPins`, and `IEnumMediaTypes`. Supports `NV12`, `YUY2`, and `RGB32`.

use crate::shm::ShmReader;
use crate::{dshow_clsid, lock_module, unlock_module};
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, Ordering};
use openuuyc_vcam_protocol as proto;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, E_UNEXPECTED, S_FALSE, S_OK,
};
use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER};
use windows::Win32::Media::DirectShow::*;
use windows::Win32::Media::IReferenceClock;
use windows::Win32::Media::KernelStreaming::{IKsPropertySet, IKsPropertySet_Impl};
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, AMPROPSETID_Pin, CLSID_MemoryAllocator, FORMAT_VideoInfo, MEDIASUBTYPE_NV12,
    MEDIASUBTYPE_RGB32, MEDIASUBTYPE_YUY2, MEDIATYPE_Video, PIN_CATEGORY_CAPTURE, VIDEOINFOHEADER,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc,
    CoTaskMemFree, CoUninitialize, IPersist, IPersist_Impl,
};
use windows_core::{BOOL, GUID, HRESULT, IUnknownImpl, Interface, PCWSTR, PWSTR, Ref, implement};

const KSPROPERTY_SUPPORT_GET: u32 = 1;

const VFW_E_NOT_CONNECTED: HRESULT = HRESULT(0x8004_0209_u32 as i32);
const VFW_E_ALREADY_CONNECTED: HRESULT = HRESULT(0x8004_0204_u32 as i32);
const VFW_E_TYPE_NOT_ACCEPTED: HRESULT = HRESULT(0x8004_022A_u32 as i32);
const VFW_E_NOT_STOPPED: HRESULT = HRESULT(0x8004_0224_u32 as i32);
const VFW_S_NO_MORE_ITEMS: HRESULT = HRESULT(0x0004_0103);
const E_PROP_SET_UNSUPPORTED: HRESULT = HRESULT(0x8007_0492_u32 as i32);
const E_PROP_ID_UNSUPPORTED: HRESULT = HRESULT(0x8007_0490_u32 as i32);

const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
const FOURCC_YUY2: u32 = u32::from_le_bytes(*b"YUY2");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PixelFormat {
    Nv12,
    Yuy2,
    Rgb32,
}

impl PixelFormat {
    fn subtype(self) -> GUID {
        match self {
            Self::Nv12 => MEDIASUBTYPE_NV12,
            Self::Yuy2 => MEDIASUBTYPE_YUY2,
            Self::Rgb32 => MEDIASUBTYPE_RGB32,
        }
    }

    fn from_subtype(guid: GUID) -> Option<Self> {
        if guid == MEDIASUBTYPE_NV12 {
            Some(Self::Nv12)
        } else if guid == MEDIASUBTYPE_YUY2 {
            Some(Self::Yuy2)
        } else if guid == MEDIASUBTYPE_RGB32 {
            Some(Self::Rgb32)
        } else {
            None
        }
    }

    fn bit_count(self) -> u16 {
        match self {
            Self::Nv12 => 12,
            Self::Yuy2 => 16,
            Self::Rgb32 => 32,
        }
    }

    fn compression(self) -> u32 {
        match self {
            Self::Nv12 => FOURCC_NV12,
            Self::Yuy2 => FOURCC_YUY2,
            Self::Rgb32 => BI_RGB.0,
        }
    }

    fn frame_bytes(self, width: u32, height: u32) -> usize {
        let px = (width as usize) * (height as usize);
        match self {
            Self::Nv12 => px * 3 / 2,
            Self::Yuy2 => px * 2,
            Self::Rgb32 => px * 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VideoFormat {
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    pixel: PixelFormat,
}

impl VideoFormat {
    fn avg_time_per_frame(self) -> i64 {
        (10_000_000i64 * i64::from(self.fps_den)) / i64::from(self.fps_num.max(1))
    }

    fn frame_bytes(self) -> usize {
        self.pixel.frame_bytes(self.width, self.height)
    }
}

const SUPPORTED_FORMATS: &[VideoFormat] = &[
    VideoFormat { width: 1920, height: 1080, fps_num: 60, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1920, height: 1080, fps_num: 144, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1920, height: 1080, fps_num: 120, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1920, height: 1080, fps_num: 90, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1920, height: 1080, fps_num: 30, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1280, height: 720, fps_num: 60, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1280, height: 720, fps_num: 144, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1280, height: 720, fps_num: 120, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1280, height: 720, fps_num: 90, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1280, height: 720, fps_num: 30, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 2560, height: 1440, fps_num: 60, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 2560, height: 1440, fps_num: 144, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 2560, height: 1440, fps_num: 120, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 2560, height: 1440, fps_num: 90, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 2560, height: 1440, fps_num: 30, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 3840, height: 2160, fps_num: 60, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 3840, height: 2160, fps_num: 30, fps_den: 1, pixel: PixelFormat::Nv12 },
    VideoFormat { width: 1920, height: 1080, fps_num: 60, fps_den: 1, pixel: PixelFormat::Yuy2 },
    VideoFormat { width: 1920, height: 1080, fps_num: 120, fps_den: 1, pixel: PixelFormat::Yuy2 },
    VideoFormat { width: 1920, height: 1080, fps_num: 30, fps_den: 1, pixel: PixelFormat::Yuy2 },
    VideoFormat { width: 1280, height: 720, fps_num: 60, fps_den: 1, pixel: PixelFormat::Yuy2 },
    VideoFormat { width: 1280, height: 720, fps_num: 30, fps_den: 1, pixel: PixelFormat::Yuy2 },
    VideoFormat { width: 1920, height: 1080, fps_num: 60, fps_den: 1, pixel: PixelFormat::Rgb32 },
    VideoFormat { width: 1920, height: 1080, fps_num: 30, fps_den: 1, pixel: PixelFormat::Rgb32 },
    VideoFormat { width: 1280, height: 720, fps_num: 60, fps_den: 1, pixel: PixelFormat::Rgb32 },
    VideoFormat { width: 1280, height: 720, fps_num: 30, fps_den: 1, pixel: PixelFormat::Rgb32 },
    VideoFormat { width: 640, height: 480, fps_num: 30, fps_den: 1, pixel: PixelFormat::Yuy2 },
    VideoFormat { width: 640, height: 480, fps_num: 30, fps_den: 1, pixel: PixelFormat::Rgb32 },
];

unsafe fn write_media_type(dst: *mut AM_MEDIA_TYPE, fmt: VideoFormat) -> windows_core::Result<()> {
    let vih_size = core::mem::size_of::<VIDEOINFOHEADER>();
    let pb = unsafe { CoTaskMemAlloc(vih_size) } as *mut VIDEOINFOHEADER;
    if pb.is_null() {
        return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
    }
    unsafe {
        core::ptr::write_bytes(pb, 0, 1);
        (*pb).rcSource.right = fmt.width as i32;
        (*pb).rcSource.bottom = fmt.height as i32;
        (*pb).rcTarget.right = fmt.width as i32;
        (*pb).rcTarget.bottom = fmt.height as i32;
        let bytes = fmt.frame_bytes();
        (*pb).dwBitRate = (bytes as u64 * 8 * fmt.fps_num as u64 / fmt.fps_den.max(1) as u64)
            .min(u32::MAX as u64) as u32;
        (*pb).AvgTimePerFrame = fmt.avg_time_per_frame();
        (*pb).bmiHeader = BITMAPINFOHEADER {
            biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: fmt.width as i32,
            biHeight: fmt.height as i32,
            biPlanes: 1,
            biBitCount: fmt.pixel.bit_count(),
            biCompression: fmt.pixel.compression(),
            biSizeImage: bytes as u32,
            ..Default::default()
        };
        *dst = AM_MEDIA_TYPE {
            majortype: MEDIATYPE_Video,
            subtype: fmt.pixel.subtype(),
            bFixedSizeSamples: BOOL(1),
            bTemporalCompression: BOOL(0),
            lSampleSize: bytes as u32,
            formattype: FORMAT_VideoInfo,
            pUnk: core::mem::ManuallyDrop::new(None),
            cbFormat: vih_size as u32,
            pbFormat: pb.cast(),
        };
    }
    Ok(())
}

unsafe fn alloc_media_type(fmt: VideoFormat) -> windows_core::Result<*mut AM_MEDIA_TYPE> {
    let mt = unsafe { CoTaskMemAlloc(core::mem::size_of::<AM_MEDIA_TYPE>()) } as *mut AM_MEDIA_TYPE;
    if mt.is_null() {
        return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
    }
    if let Err(err) = unsafe { write_media_type(mt, fmt) } {
        unsafe { CoTaskMemFree(Some(mt.cast())) };
        return Err(err);
    }
    Ok(mt)
}

unsafe fn parse_media_type(pmt: *const AM_MEDIA_TYPE) -> Option<VideoFormat> {
    if pmt.is_null() {
        return None;
    }
    let mt = unsafe { &*pmt };
    if mt.majortype != MEDIATYPE_Video {
        return None;
    }
    let pixel = PixelFormat::from_subtype(mt.subtype)?;
    if mt.formattype != FORMAT_VideoInfo
        || mt.pbFormat.is_null()
        || (mt.cbFormat as usize) < core::mem::size_of::<VIDEOINFOHEADER>()
    {
        return None;
    }
    let vih = unsafe { &*(mt.pbFormat as *const VIDEOINFOHEADER) };
    let w = vih.bmiHeader.biWidth;
    let h = vih.bmiHeader.biHeight.abs();
    if w <= 0 || h <= 0 || w > proto::MAX_WIDTH as i32 || h > proto::MAX_HEIGHT as i32 {
        return None;
    }
    let w = w as u32;
    let h = h as u32;
    if w % 2 != 0 || h % 2 != 0 {
        return None;
    }
    let fps_num = if vih.AvgTimePerFrame > 0 {
        ((10_000_000i64 + vih.AvgTimePerFrame / 2) / vih.AvgTimePerFrame).clamp(5, 120) as u32
    } else {
        30
    };
    Some(VideoFormat {
        width: w,
        height: h,
        fps_num,
        fps_den: 1,
        pixel,
    })
}

struct SendInterface<T>(T);
unsafe impl<T> Send for SendInterface<T> {}
impl<T> SendInterface<T> {
    fn into_inner(self) -> T {
        self.0
    }
}

struct FilterState {
    state: FILTER_STATE,
    graph: Option<IFilterGraph>,
    clock: Option<IReferenceClock>,
    name: String,
    connected_pin: Option<IPin>,
    mem_input: Option<IMemInputPin>,
    allocator: Option<IMemAllocator>,
    format: VideoFormat,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Default for FilterState {
    fn default() -> Self {
        Self {
            state: State_Stopped,
            graph: None,
            clock: None,
            name: proto::FRIENDLY_NAME.to_owned(),
            connected_pin: None,
            mem_input: None,
            allocator: None,
            format: SUPPORTED_FORMATS[0],
            stop_flag: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }
}

struct SharedState {
    inner: Mutex<FilterState>,
}

struct RawFilterPtr(usize);

fn stop_worker(shared: &Arc<SharedState>) {
    let (stop_flag, allocator, worker) = {
        let mut guard = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.state = State_Stopped;
        let stop_flag = Arc::clone(&guard.stop_flag);
        stop_flag.store(true, Ordering::Release);
        let allocator = guard.allocator.clone();
        let worker = guard.worker.take();
        (stop_flag, allocator, worker)
    };
    let _ = stop_flag;
    if let Some(alloc) = allocator {
        let _ = unsafe { alloc.Decommit() };
    }
    if let Some(handle) = worker {
        let _ = handle.join();
    }
}

fn start_worker(shared: &Arc<SharedState>) -> windows_core::Result<()> {
    let (allocator, mem_input, format, stop_flag) = {
        let mut guard = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.worker.is_some() {
            return Ok(());
        }
        let Some(alloc) = guard.allocator.clone() else {
            return Ok(());
        };
        let Some(input) = guard.mem_input.clone() else {
            return Ok(());
        };
        unsafe { alloc.Commit()? };
        let stop_flag = Arc::new(AtomicBool::new(false));
        guard.stop_flag = Arc::clone(&stop_flag);
        (
            SendInterface(alloc),
            SendInterface(input),
            guard.format,
            stop_flag,
        )
    };

    let worker = std::thread::Builder::new()
        .name("OpenUUYC VCam DShow".to_owned())
        .spawn(move || {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let allocator = allocator.into_inner();
            let mem_input = mem_input.into_inner();
            let mut shm: Option<ShmReader> = None;
            let mut raw_nv12 = Vec::new();
            let mut scaled_nv12 = vec![0u8; proto::nv12_size(format.width, format.height).unwrap_or(0)];
            let frame_duration = Duration::from_nanos(
                (1_000_000_000u64 * u64::from(format.fps_den.max(1)))
                    / u64::from(format.fps_num.max(1)),
            );
            let sample_step_100ns = format.avg_time_per_frame();
            let mut pts: i64 = 0;
            let started_at = Instant::now();
            let mut standby = proto::StandbyRenderer::new();
            let timer = crate::HighResTimer::new();
            let mut next_tick = Instant::now();
            let mut last_probe = Instant::now() - Duration::from_secs(2);

            while !stop_flag.load(Ordering::Acquire) {
                let now = Instant::now();
                if now < next_tick {
                    let sleep = (next_tick - now).min(Duration::from_millis(5));
                    if let Some(t) = &timer {
                        t.sleep(sleep);
                    } else {
                        std::thread::sleep(sleep);
                    }
                    continue;
                }
                next_tick = if now.saturating_duration_since(next_tick) > frame_duration * 4 {
                    now + frame_duration
                } else {
                    next_tick + frame_duration
                };

                if shm.is_none() && last_probe.elapsed() >= Duration::from_millis(500) {
                    last_probe = Instant::now();
                    shm = ShmReader::open_readonly(proto::LOCAL_SHM_NAME);
                }

                let mut sample = None;
                let sample = match unsafe { allocator.GetBuffer(&mut sample, None, None, 0) } {
                    Ok(()) => match sample {
                        Some(s) => s,
                        None => continue,
                    },
                    Err(_) => {
                        if stop_flag.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };

                let Ok(buf_ptr) = (unsafe { sample.GetPointer() }) else {
                    continue;
                };
                let capacity = unsafe { sample.GetSize() }.max(0) as usize;
                let needed = format.frame_bytes();
                if buf_ptr.is_null() || capacity < needed {
                    continue;
                }

                let got_frame = shm
                    .as_ref()
                    .and_then(|reader| reader.read_frame(&mut raw_nv12));
                if let Some(meta) = got_frame {
                    proto::scale_letterbox_nv12(
                        &raw_nv12,
                        meta.width,
                        meta.height,
                        &mut scaled_nv12,
                        format.width,
                        format.height,
                        format.width as usize,
                    );
                } else {
                    let fmt_label = match format.pixel {
                        PixelFormat::Nv12 => "NV12",
                        PixelFormat::Yuy2 => "YUY2",
                        PixelFormat::Rgb32 => "RGB32",
                    };
                    standby.render_nv12_with_info(
                        &mut scaled_nv12,
                        format.width,
                        format.height,
                        format.width as usize,
                        (format.fps_num / format.fps_den.max(1)).max(1),
                        fmt_label,
                        started_at.elapsed().as_secs_f32(),
                    );
                }

                let dst_slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, needed) };
                match format.pixel {
                    PixelFormat::Nv12 => dst_slice.copy_from_slice(&scaled_nv12[..needed]),
                    PixelFormat::Yuy2 => {
                        proto::nv12_to_yuy2(&scaled_nv12, format.width, format.height, dst_slice)
                    }
                    PixelFormat::Rgb32 => proto::nv12_to_rgb32_bottom_up(
                        &scaled_nv12,
                        format.width,
                        format.height,
                        dst_slice,
                    ),
                }

                let _ = unsafe { sample.SetActualDataLength(needed as i32) };
                let end_pts = pts + sample_step_100ns;
                let _ = unsafe { sample.SetTime(Some(&pts), Some(&end_pts)) };
                pts = end_pts;
                let _ = unsafe { sample.SetSyncPoint(true) };
                let _ = unsafe { sample.SetDiscontinuity(false) };

                if unsafe { mem_input.Receive(&sample) }.is_err() {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }

            drop(mem_input);
            drop(allocator);
            unsafe { CoUninitialize() };
        });

    if let Ok(handle) = worker {
        let mut guard = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.worker = Some(handle);
    }
    Ok(())
}

// Wrap filter + pin with non-owning back-pointer stored as usize to avoid COM cycles.
struct FilterBackRef {
    ptr: Mutex<Option<RawFilterPtr>>,
}

#[implement(IBaseFilter, IMediaFilter, IPersist)]
struct VCamFilterNode {
    shared: Arc<SharedState>,
    back_ref: Arc<FilterBackRef>,
    pin: IPin,
}

impl Drop for VCamFilterNode {
    fn drop(&mut self) {
        stop_worker(&self.shared);
        if let Ok(mut g) = self.back_ref.ptr.lock() {
            *g = None;
        }
        unlock_module();
    }
}

impl IPersist_Impl for VCamFilterNode_Impl {
    fn GetClassID(&self) -> windows_core::Result<GUID> {
        Ok(dshow_clsid())
    }
}

impl IMediaFilter_Impl for VCamFilterNode_Impl {
    fn Stop(&self) -> windows_core::Result<()> {
        stop_worker(&self.shared);
        Ok(())
    }

    fn Pause(&self) -> windows_core::Result<()> {
        let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.state = State_Paused;
        if let Some(alloc) = guard.allocator.as_ref() {
            let _ = unsafe { alloc.Commit() };
        }
        Ok(())
    }

    fn Run(&self, _tstart: i64) -> windows_core::Result<()> {
        {
            let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.state = State_Running;
        }
        start_worker(&self.shared)
    }

    fn GetState(&self, _dwmillisecondstimeout: u32) -> windows_core::Result<FILTER_STATE> {
        let guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.state)
    }

    fn SetSyncSource(&self, pclock: Ref<IReferenceClock>) -> windows_core::Result<()> {
        let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.clock = pclock.cloned();
        Ok(())
    }

    fn GetSyncSource(&self) -> windows_core::Result<IReferenceClock> {
        let guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.clock.clone().ok_or_else(|| E_FAIL.into())
    }
}

impl IBaseFilter_Impl for VCamFilterNode_Impl {
    fn EnumPins(&self) -> windows_core::Result<IEnumPins> {
        Ok(PinEnumerator {
            pin: self.pin.clone(),
            index: Mutex::new(0),
        }
        .into())
    }

    fn FindPin(&self, id: &PCWSTR) -> windows_core::Result<IPin> {
        let wanted = unsafe { id.to_string() }.unwrap_or_default();
        if wanted == "Capture" || wanted == "0" {
            Ok(self.pin.clone())
        } else {
            Err(VFW_E_NOT_CONNECTED.into())
        }
    }

    fn QueryFilterInfo(&self, pinfo: *mut FILTER_INFO) -> windows_core::Result<()> {
        if pinfo.is_null() {
            return Err(E_POINTER.into());
        }
        let guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            core::ptr::write_bytes(pinfo, 0, 1);
            let wide: Vec<u16> = guard.name.encode_utf16().take(127).collect();
            core::ptr::copy_nonoverlapping(wide.as_ptr(), (*pinfo).achName.as_mut_ptr(), wide.len());
            (*pinfo).pGraph = core::mem::ManuallyDrop::new(guard.graph.clone());
        }
        Ok(())
    }

    fn JoinFilterGraph(
        &self,
        pgraph: Ref<IFilterGraph>,
        pname: &PCWSTR,
    ) -> windows_core::Result<()> {
        let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.graph = pgraph.cloned();
        if !pname.is_null()
            && let Ok(name) = unsafe { pname.to_string() }
            && !name.is_empty()
        {
            guard.name = name;
        }
        Ok(())
    }

    fn QueryVendorInfo(&self) -> windows_core::Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IEnumPins)]
struct PinEnumerator {
    pin: IPin,
    index: Mutex<usize>,
}

impl IEnumPins_Impl for PinEnumerator_Impl {
    fn Next(&self, cpins: u32, pppins: *mut Option<IPin>, pcfetched: *mut u32) -> HRESULT {
        if pppins.is_null() {
            return E_POINTER;
        }
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let mut fetched = 0u32;
        if *idx == 0 && cpins > 0 {
            unsafe {
                pppins.write(Some(self.pin.clone()));
            }
            *idx = 1;
            fetched = 1;
        }
        if !pcfetched.is_null() {
            unsafe { *pcfetched = fetched };
        }
        if fetched == cpins { S_OK } else { S_FALSE }
    }

    fn Skip(&self, cpins: u32) -> windows_core::Result<()> {
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let next = (*idx).saturating_add(cpins as usize);
        if next > 1 {
            *idx = 1;
            return Err(S_FALSE.into());
        }
        *idx = next;
        Ok(())
    }

    fn Reset(&self) -> windows_core::Result<()> {
        *self.index.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        Ok(())
    }

    fn Clone(&self) -> windows_core::Result<IEnumPins> {
        let idx = *self.index.lock().unwrap_or_else(|e| e.into_inner());
        Ok(PinEnumerator {
            pin: self.pin.clone(),
            index: Mutex::new(idx),
        }
        .into())
    }
}

#[implement(IEnumMediaTypes)]
struct MediaTypeEnumerator {
    formats: Vec<VideoFormat>,
    index: Mutex<usize>,
}

impl IEnumMediaTypes_Impl for MediaTypeEnumerator_Impl {
    fn Next(
        &self,
        cmediatypes: u32,
        ppmediatypes: *mut *mut AM_MEDIA_TYPE,
        pcfetched: *mut u32,
    ) -> HRESULT {
        if ppmediatypes.is_null() {
            return E_POINTER;
        }
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let mut fetched = 0u32;
        while fetched < cmediatypes && *idx < self.formats.len() {
            match unsafe { alloc_media_type(self.formats[*idx]) } {
                Ok(mt) => {
                    unsafe { *ppmediatypes.add(fetched as usize) = mt };
                    *idx += 1;
                    fetched += 1;
                }
                Err(err) => return err.code(),
            }
        }
        if !pcfetched.is_null() {
            unsafe { *pcfetched = fetched };
        }
        if fetched == cmediatypes {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn Skip(&self, cmediatypes: u32) -> windows_core::Result<()> {
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let next = (*idx).saturating_add(cmediatypes as usize);
        if next > self.formats.len() {
            *idx = self.formats.len();
            return Err(S_FALSE.into());
        }
        *idx = next;
        Ok(())
    }

    fn Reset(&self) -> windows_core::Result<()> {
        *self.index.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        Ok(())
    }

    fn Clone(&self) -> windows_core::Result<IEnumMediaTypes> {
        let idx = *self.index.lock().unwrap_or_else(|e| e.into_inner());
        Ok(MediaTypeEnumerator {
            formats: self.formats.clone(),
            index: Mutex::new(idx),
        }
        .into())
    }
}

// Version with back_ref for proper QueryPinInfo.
#[implement(IPin, IAMStreamConfig, IKsPropertySet)]
struct VCamPinNode {
    shared: Arc<SharedState>,
    back_ref: Arc<FilterBackRef>,
}

impl VCamPinNode {
    fn negotiate_allocator(
        &self,
        mem_input: &IMemInputPin,
        fmt: VideoFormat,
    ) -> windows_core::Result<IMemAllocator> {
        let allocator = unsafe { mem_input.GetAllocator() }.or_else(|_| unsafe {
            CoCreateInstance::<_, IMemAllocator>(&CLSID_MemoryAllocator, None, CLSCTX_INPROC_SERVER)
        })?;
        let mut req = ALLOCATOR_PROPERTIES {
            cBuffers: 2,
            cbBuffer: fmt.frame_bytes() as i32,
            cbAlign: 16,
            cbPrefix: 0,
        };
        if let Ok(down) = unsafe { mem_input.GetAllocatorRequirements() } {
            if down.cBuffers > req.cBuffers {
                req.cBuffers = down.cBuffers;
            }
            if down.cbBuffer > req.cbBuffer {
                req.cbBuffer = down.cbBuffer;
            }
            if down.cbAlign > req.cbAlign {
                req.cbAlign = down.cbAlign;
            }
            if down.cbPrefix > req.cbPrefix {
                req.cbPrefix = down.cbPrefix;
            }
        }
        let _actual = unsafe { allocator.SetProperties(&req)? };
        unsafe { mem_input.NotifyAllocator(&allocator, false)? };
        Ok(allocator)
    }
}

impl IPin_Impl for VCamPinNode_Impl {
    fn Connect(
        &self,
        preceivepin: Ref<IPin>,
        pmt: *const AM_MEDIA_TYPE,
    ) -> windows_core::Result<()> {
        let receive_pin = preceivepin.ok()?;
        let current_fmt = {
            let guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.connected_pin.is_some() {
                return Err(VFW_E_ALREADY_CONNECTED.into());
            }
            if guard.state != State_Stopped {
                return Err(VFW_E_NOT_STOPPED.into());
            }
            guard.format
        };

        let candidates: Vec<VideoFormat> = if !pmt.is_null() {
            if let Some(parsed) = unsafe { parse_media_type(pmt) } {
                vec![parsed]
            } else {
                // Partial media type: filter supported list.
                let mt = unsafe { &*pmt };
                SUPPORTED_FORMATS
                    .iter()
                    .copied()
                    .filter(|f| {
                        (mt.majortype == GUID::zeroed() || mt.majortype == MEDIATYPE_Video)
                            && (mt.subtype == GUID::zeroed() || mt.subtype == f.pixel.subtype())
                    })
                    .collect()
            }
        } else {
            let mut list = Vec::with_capacity(SUPPORTED_FORMATS.len() + 1);
            list.push(current_fmt);
            for &f in SUPPORTED_FORMATS {
                if f != current_fmt {
                    list.push(f);
                }
            }
            list
        };

        let mem_input: IMemInputPin = receive_pin.cast()?;
        let self_pin: IPin = self.to_interface();

        for fmt in candidates {
            let mut mt = AM_MEDIA_TYPE::default();
            unsafe { write_media_type(&mut mt, fmt)? };
            let res = unsafe { receive_pin.ReceiveConnection(&self_pin, &mt) };
            if !mt.pbFormat.is_null() {
                unsafe { CoTaskMemFree(Some(mt.pbFormat.cast())) };
            }
            if res.is_ok() {
                let allocator = match self.negotiate_allocator(&mem_input, fmt) {
                    Ok(a) => a,
                    Err(err) => {
                        let _ = unsafe { receive_pin.Disconnect() };
                        return Err(err);
                    }
                };
                let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.format = fmt;
                guard.connected_pin = Some(receive_pin.clone());
                guard.mem_input = Some(mem_input);
                guard.allocator = Some(allocator);
                return Ok(());
            }
        }
        Err(VFW_E_TYPE_NOT_ACCEPTED.into())
    }

    fn ReceiveConnection(
        &self,
        _pconnector: Ref<IPin>,
        _pmt: *const AM_MEDIA_TYPE,
    ) -> windows_core::Result<()> {
        Err(E_UNEXPECTED.into())
    }

    fn Disconnect(&self) -> windows_core::Result<()> {
        let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.state != State_Stopped {
            return Err(VFW_E_NOT_STOPPED.into());
        }
        guard.connected_pin = None;
        guard.mem_input = None;
        guard.allocator = None;
        Ok(())
    }

    fn ConnectedTo(&self) -> windows_core::Result<IPin> {
        let guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .connected_pin
            .clone()
            .ok_or_else(|| VFW_E_NOT_CONNECTED.into())
    }

    fn ConnectionMediaType(&self, pmt: *mut AM_MEDIA_TYPE) -> windows_core::Result<()> {
        if pmt.is_null() {
            return Err(E_POINTER.into());
        }
        let guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.connected_pin.is_none() {
            return Err(VFW_E_NOT_CONNECTED.into());
        }
        unsafe { write_media_type(pmt, guard.format) }
    }

    fn QueryPinInfo(&self, pinfo: *mut PIN_INFO) -> windows_core::Result<()> {
        if pinfo.is_null() {
            return Err(E_POINTER.into());
        }
        let filter = self
            .back_ref
            .ptr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|raw| {
                let ptr = raw.0 as *mut c_void;
                if ptr.is_null() {
                    None
                } else {
                    // Borrowed ABI pointer -> clone into owned COM reference (AddRef).
                    unsafe {
                        let borrowed: IBaseFilter = core::mem::transmute_copy(&ptr);
                        let owned = borrowed.clone();
                        core::mem::forget(borrowed);
                        Some(owned)
                    }
                }
            });
        unsafe {
            core::ptr::write_bytes(pinfo, 0, 1);
            (*pinfo).pFilter = core::mem::ManuallyDrop::new(filter);
            (*pinfo).dir = PINDIR_OUTPUT;
            let name: Vec<u16> = "Capture".encode_utf16().collect();
            core::ptr::copy_nonoverlapping(name.as_ptr(), (*pinfo).achName.as_mut_ptr(), name.len());
        }
        Ok(())
    }

    fn QueryDirection(&self) -> windows_core::Result<PIN_DIRECTION> {
        Ok(PINDIR_OUTPUT)
    }

    fn QueryId(&self) -> windows_core::Result<PWSTR> {
        let wide: Vec<u16> = "Capture\0".encode_utf16().collect();
        let bytes = wide.len() * 2;
        let mem = unsafe { CoTaskMemAlloc(bytes) } as *mut u16;
        if mem.is_null() {
            return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
        }
        unsafe { core::ptr::copy_nonoverlapping(wide.as_ptr(), mem, wide.len()) };
        Ok(PWSTR(mem))
    }

    fn QueryAccept(&self, pmt: *const AM_MEDIA_TYPE) -> HRESULT {
        if unsafe { parse_media_type(pmt) }.is_some() {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn EnumMediaTypes(&self) -> windows_core::Result<IEnumMediaTypes> {
        let current = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .format;
        let mut formats = Vec::with_capacity(SUPPORTED_FORMATS.len() + 1);
        formats.push(current);
        for &f in SUPPORTED_FORMATS {
            if f != current {
                formats.push(f);
            }
        }
        Ok(MediaTypeEnumerator {
            formats,
            index: Mutex::new(0),
        }
        .into())
    }

    fn QueryInternalConnections(
        &self,
        _appin: windows_core::OutRef<IPin>,
        _npin: *mut u32,
    ) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EndOfStream(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn BeginFlush(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn EndFlush(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn NewSegment(&self, _tstart: i64, _tstop: i64, _drate: f64) -> windows_core::Result<()> {
        Ok(())
    }
}

impl IAMStreamConfig_Impl for VCamPinNode_Impl {
    fn SetFormat(&self, pmt: *const AM_MEDIA_TYPE) -> windows_core::Result<()> {
        let Some(fmt) = (unsafe { parse_media_type(pmt) }) else {
            return Err(E_INVALIDARG.into());
        };
        let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.state != State_Stopped {
            return Err(VFW_E_NOT_STOPPED.into());
        }
        guard.format = fmt;
        Ok(())
    }

    fn GetFormat(&self) -> windows_core::Result<*mut AM_MEDIA_TYPE> {
        let fmt = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .format;
        unsafe { alloc_media_type(fmt) }
    }

    fn GetNumberOfCapabilities(&self, picount: *mut i32, pisize: *mut i32) -> windows_core::Result<()> {
        if picount.is_null() || pisize.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *picount = SUPPORTED_FORMATS.len() as i32;
            *pisize = core::mem::size_of::<VIDEO_STREAM_CONFIG_CAPS>() as i32;
        }
        Ok(())
    }

    fn GetStreamCaps(
        &self,
        iindex: i32,
        ppmt: *mut *mut AM_MEDIA_TYPE,
        pscc: *mut u8,
    ) -> windows_core::Result<()> {
        if ppmt.is_null() || pscc.is_null() {
            return Err(E_POINTER.into());
        }
        let Some(&fmt) = SUPPORTED_FORMATS.get(iindex as usize) else {
            return Err(VFW_S_NO_MORE_ITEMS.into());
        };
        let mt = unsafe { alloc_media_type(fmt)? };
        unsafe {
            *ppmt = mt;
            let caps = pscc as *mut VIDEO_STREAM_CONFIG_CAPS;
            core::ptr::write_bytes(caps, 0, 1);
            (*caps).guid = FORMAT_VideoInfo;
            (*caps).InputSize.cx = fmt.width as i32;
            (*caps).InputSize.cy = fmt.height as i32;
            (*caps).MinCroppingSize = (*caps).InputSize;
            (*caps).MaxCroppingSize = (*caps).InputSize;
            (*caps).CropGranularityX = 2;
            (*caps).CropGranularityY = 2;
            (*caps).MinOutputSize = (*caps).InputSize;
            (*caps).MaxOutputSize = (*caps).InputSize;
            (*caps).OutputGranularityX = 2;
            (*caps).OutputGranularityY = 2;
            (*caps).MinFrameInterval = 166_666; // 60 fps
            (*caps).MaxFrameInterval = 1_000_000; // 10 fps
            (*caps).MinBitsPerSecond = 1_000_000;
            (*caps).MaxBitsPerSecond = (fmt.frame_bytes() as i32).saturating_mul(60 * 8);
        }
        Ok(())
    }
}

impl IKsPropertySet_Impl for VCamPinNode_Impl {
    fn Set(
        &self,
        _guidpropset: *const GUID,
        _dwpropid: u32,
        _pinstancedata: *const c_void,
        _cbinstancedata: u32,
        _ppropdata: *const c_void,
        _cbpropdata: u32,
    ) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Get(
        &self,
        guidpropset: *const GUID,
        dwpropid: u32,
        _pinstancedata: *const c_void,
        _cbinstancedata: u32,
        ppropdata: *mut c_void,
        cbpropdata: u32,
        pcbreturned: *mut u32,
    ) -> windows_core::Result<()> {
        if guidpropset.is_null() {
            return Err(E_POINTER.into());
        }
        if unsafe { *guidpropset } != AMPROPSETID_Pin {
            return Err(E_PROP_SET_UNSUPPORTED.into());
        }
        if dwpropid != AMPROPERTY_PIN_CATEGORY.0 as u32 {
            return Err(E_PROP_ID_UNSUPPORTED.into());
        }
        let needed = core::mem::size_of::<GUID>() as u32;
        if !pcbreturned.is_null() {
            unsafe { *pcbreturned = needed };
        }
        if ppropdata.is_null() {
            return Ok(());
        }
        if cbpropdata < needed {
            return Err(E_UNEXPECTED.into());
        }
        unsafe {
            *(ppropdata as *mut GUID) = PIN_CATEGORY_CAPTURE;
        }
        Ok(())
    }

    fn QuerySupported(&self, guidpropset: *const GUID, dwpropid: u32) -> windows_core::Result<u32> {
        if guidpropset.is_null() {
            return Err(E_POINTER.into());
        }
        if unsafe { *guidpropset } != AMPROPSETID_Pin {
            return Err(E_PROP_SET_UNSUPPORTED.into());
        }
        if dwpropid != AMPROPERTY_PIN_CATEGORY.0 as u32 {
            return Err(E_PROP_ID_UNSUPPORTED.into());
        }
        Ok(KSPROPERTY_SUPPORT_GET as u32)
    }
}

pub fn create_filter(riid: &GUID, object: *mut *mut c_void) -> windows_core::Result<()> {
    lock_module();
    let shared = Arc::new(SharedState {
        inner: Mutex::new(FilterState::default()),
    });
    let back_ref = Arc::new(FilterBackRef {
        ptr: Mutex::new(None),
    });
    let pin: IPin = VCamPinNode {
        shared: Arc::clone(&shared),
        back_ref: Arc::clone(&back_ref),
    }
    .into();
    let filter: IBaseFilter = VCamFilterNode {
        shared,
        back_ref: Arc::clone(&back_ref),
        pin,
    }
    .into();
    *back_ref.ptr.lock().unwrap_or_else(|e| e.into_inner()) = Some(RawFilterPtr(filter.as_raw() as usize));
    let hr = unsafe { filter.query(riid, object) };
    if hr.is_err() {
        return Err(E_NOINTERFACE.into());
    }
    Ok(())
}
