//! Windows 11 Media Foundation virtual camera source (`MFCreateVirtualCamera`).
//!
//! Runs inside Windows Camera Frame Server (`LOCAL SERVICE`, Session 0).
//! Implements `IMFActivate` (zero-translation raw vtable forwarding for `IMFAttributes`),
//! `IMFMediaSourceEx` / `IMFMediaSource` / `IMFMediaEventGenerator` / `IMFGetService` /
//! `IKsControl` / `IMFSampleAllocatorControl`, and `IMFMediaStream2` / `IMFMediaStream`.

use crate::shm::{ShmReader, to_wide};
use crate::{HighResTimer, guid_from_raw, lock_module, unlock_module};
use core::ffi::c_void;
use openuuyc_vcam_protocol as proto;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{E_INVALIDARG, E_NOINTERFACE, E_POINTER, S_OK};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows_core::{BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref, implement};

const MF_E_SHUTDOWN_HR: HRESULT = HRESULT(0xC00D_3E85_u32 as i32);
const MF_E_INVALIDSTREAMNUMBER_HR: HRESULT = HRESULT(0xC00D_36B3_u32 as i32);
const MF_E_UNSUPPORTED_SERVICE_HR: HRESULT = HRESULT(0xC00D_36BA_u32 as i32);
const ERROR_SET_NOT_FOUND_HR: HRESULT = HRESULT(0x8007_0492_u32 as i32);

/// `PINNAME_VIDEO_CAPTURE` (`{FB6C4281-0353-11d1-905F-0000C0CC16BA}`).
const PINNAME_VIDEO_CAPTURE_GUID: GUID = GUID::from_values(
    0xFB6C_4281,
    0x0353,
    0x11D1,
    [0x90, 0x5F, 0x00, 0x00, 0xC0, 0xCC, 0x16, 0xBA],
);

#[derive(Clone, Copy)]
struct MfFormat {
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
}

// Expose clean native NV12 formats only: Windows 11 Camera Frame Server automatically
// synthesizes hardware-accelerated YUY2 alongside NV12 without duplicate caps, negative
// DirectShow heights (`1920x-1080`), or mfksproxy RGB32 negative-stride crashes.
const MF_FORMATS: &[MfFormat] = &[
    // 1080p (index 0 = 1080p60 default)
    MfFormat { width: 1920, height: 1080, fps_num: 60, fps_den: 1 },
    MfFormat { width: 1920, height: 1080, fps_num: 144, fps_den: 1 },
    MfFormat { width: 1920, height: 1080, fps_num: 120, fps_den: 1 },
    MfFormat { width: 1920, height: 1080, fps_num: 90, fps_den: 1 },
    MfFormat { width: 1920, height: 1080, fps_num: 50, fps_den: 1 },
    MfFormat { width: 1920, height: 1080, fps_num: 48, fps_den: 1 },
    MfFormat { width: 1920, height: 1080, fps_num: 40, fps_den: 1 },
    MfFormat { width: 1920, height: 1080, fps_num: 30, fps_den: 1 },
    MfFormat { width: 1920, height: 1080, fps_num: 24, fps_den: 1 },
    // 720p
    MfFormat { width: 1280, height: 720, fps_num: 60, fps_den: 1 },
    MfFormat { width: 1280, height: 720, fps_num: 144, fps_den: 1 },
    MfFormat { width: 1280, height: 720, fps_num: 120, fps_den: 1 },
    MfFormat { width: 1280, height: 720, fps_num: 90, fps_den: 1 },
    MfFormat { width: 1280, height: 720, fps_num: 50, fps_den: 1 },
    MfFormat { width: 1280, height: 720, fps_num: 48, fps_den: 1 },
    MfFormat { width: 1280, height: 720, fps_num: 40, fps_den: 1 },
    MfFormat { width: 1280, height: 720, fps_num: 30, fps_den: 1 },
    MfFormat { width: 1280, height: 720, fps_num: 24, fps_den: 1 },
    // 1440p
    MfFormat { width: 2560, height: 1440, fps_num: 60, fps_den: 1 },
    MfFormat { width: 2560, height: 1440, fps_num: 144, fps_den: 1 },
    MfFormat { width: 2560, height: 1440, fps_num: 120, fps_den: 1 },
    MfFormat { width: 2560, height: 1440, fps_num: 90, fps_den: 1 },
    MfFormat { width: 2560, height: 1440, fps_num: 30, fps_den: 1 },
    // 4K
    MfFormat { width: 3840, height: 2160, fps_num: 60, fps_den: 1 },
    MfFormat { width: 3840, height: 2160, fps_num: 30, fps_den: 1 },
    // 16:10 (1920x1200)
    MfFormat { width: 1920, height: 1200, fps_num: 60, fps_den: 1 },
    MfFormat { width: 1920, height: 1200, fps_num: 144, fps_den: 1 },
    MfFormat { width: 1920, height: 1200, fps_num: 120, fps_den: 1 },
    MfFormat { width: 1920, height: 1200, fps_num: 90, fps_den: 1 },
    MfFormat { width: 1920, height: 1200, fps_num: 30, fps_den: 1 },
    // 1600x900
    MfFormat { width: 1600, height: 900, fps_num: 60, fps_den: 1 },
    MfFormat { width: 1600, height: 900, fps_num: 120, fps_den: 1 },
    MfFormat { width: 1600, height: 900, fps_num: 90, fps_den: 1 },
    MfFormat { width: 1600, height: 900, fps_num: 30, fps_den: 1 },
    // 4:3 (640x480)
    MfFormat { width: 640, height: 480, fps_num: 60, fps_den: 1 },
    MfFormat { width: 640, height: 480, fps_num: 30, fps_den: 1 },
];

fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn unpack_u64(val: u64) -> (u32, u32) {
    ((val >> 32) as u32, (val & 0xFFFF_FFFF) as u32)
}

fn create_media_type(fmt: MfFormat) -> windows_core::Result<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        mt.SetUINT32(&MF_MT_COMPRESSED, 0)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(fmt.width, fmt.height))?;
        let rate = pack_u64(fmt.fps_num, fmt.fps_den);
        mt.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        mt.SetUINT64(&MF_MT_FRAME_RATE_RANGE_MIN, rate)?;
        mt.SetUINT64(&MF_MT_FRAME_RATE_RANGE_MAX, rate)?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, fmt.width)?;
        let sample_size = (fmt.width * fmt.height * 3) / 2;
        mt.SetUINT32(&MF_MT_SAMPLE_SIZE, sample_size)?;
        mt.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        let bitrate = ((sample_size as u64) * 8 * (fmt.fps_num as u64)
            / (fmt.fps_den.max(1) as u64))
            .min(u32::MAX as u64) as u32;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(mt)
    }
}

fn parse_media_type(mt: &IMFMediaType, fallback: MfFormat) -> Option<MfFormat> {
    let packed_size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let (w, h) = unpack_u64(packed_size);
    if w < 64 || h < 64 || w > proto::MAX_WIDTH || h > proto::MAX_HEIGHT {
        return None;
    }
    let (fps_num, fps_den) = unsafe { mt.GetUINT64(&MF_MT_FRAME_RATE) }
        .map(unpack_u64)
        .unwrap_or((fallback.fps_num, fallback.fps_den));
    Some(MfFormat {
        width: w & !1,
        height: h & !1,
        fps_num: fps_num.max(1),
        fps_den: fps_den.max(1),
    })
}

fn read_attr_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let len = unsafe { attrs.GetStringLength(key) }.ok()?;
    let mut buf = vec![0u16; len as usize + 1];
    let mut actual = 0u32;
    unsafe { attrs.GetString(key, &mut buf, Some(&mut actual)) }.ok()?;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

#[implement(IMFActivate, IMFAttributes)]
struct VCamActivate {
    attrs: IMFAttributes,
    source: Mutex<Option<IMFMediaSource>>,
}

impl VCamActivate {
    fn new() -> windows_core::Result<Self> {
        let mut attrs = None;
        unsafe { MFCreateAttributes(&mut attrs, 8)? };
        lock_module();
        Ok(Self {
            attrs: attrs.ok_or_else(|| windows_core::Error::from(E_POINTER))?,
            source: Mutex::new(None),
        })
    }
}

impl Drop for VCamActivate {
    fn drop(&mut self) {
        unlock_module();
    }
}

impl IMFActivate_Impl for VCamActivate_Impl {
    fn ActivateObject(
        &self,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> windows_core::Result<()> {
        if riid.is_null() || ppv.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppv = core::ptr::null_mut() };
        let mut guard = self.source.lock().unwrap_or_else(|e| e.into_inner());
        let source = if let Some(existing) = guard.as_ref() {
            existing.clone()
        } else {
            let shm_key = guid_from_raw(proto::ATTR_SHM_NAME_RAW);
            let sid_key = guid_from_raw(proto::ATTR_USER_SID_RAW);
            let shm_name = read_attr_string(&self.attrs, &shm_key);
            let user_sid = read_attr_string(&self.attrs, &sid_key);
            let created = VCamMediaSource::create(Some(&self.attrs), shm_name, user_sid)?;
            *guard = Some(created.clone());
            created
        };
        let iid = unsafe { *riid };
        let hr = unsafe { source.query(&iid, ppv) };
        if hr.is_err() {
            return Err(E_NOINTERFACE.into());
        }
        Ok(())
    }

    fn ShutdownObject(&self) -> windows_core::Result<()> {
        if let Some(src) = self.source.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = unsafe { src.Shutdown() };
        }
        Ok(())
    }

    fn DetachObject(&self) -> windows_core::Result<()> {
        *self.source.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }
}

// Forward every IMFAttributes call directly to the underlying COM vtable so
// NULL pointers, length probes, and optional parameters behave identically to
// Microsoft's native MFCreateAttributes store.
impl IMFAttributes_Impl for VCamActivate_Impl {
    fn GetItem(&self, guidkey: *const GUID, pvalue: *mut PROPVARIANT) -> windows_core::Result<()> {
        unsafe { (Interface::vtable(&self.attrs).GetItem)(self.attrs.as_raw(), guidkey, pvalue).ok() }
    }
    fn GetItemType(&self, guidkey: *const GUID) -> windows_core::Result<MF_ATTRIBUTE_TYPE> {
        unsafe { self.attrs.GetItemType(guidkey) }
    }
    fn CompareItem(&self, guidkey: *const GUID, value: *const PROPVARIANT) -> windows_core::Result<BOOL> {
        unsafe { self.attrs.CompareItem(guidkey, value) }
    }
    fn Compare(&self, ptheirs: Ref<IMFAttributes>, matchtype: MF_ATTRIBUTES_MATCH_TYPE) -> windows_core::Result<BOOL> {
        let mut res = BOOL(0);
        let raw_theirs = ptheirs.as_ref().map_or(core::ptr::null_mut(), Interface::as_raw);
        unsafe {
            (Interface::vtable(&self.attrs).Compare)(self.attrs.as_raw(), raw_theirs, matchtype, &mut res).ok()?;
        }
        Ok(res)
    }
    fn GetUINT32(&self, guidkey: *const GUID) -> windows_core::Result<u32> {
        unsafe { self.attrs.GetUINT32(guidkey) }
    }
    fn GetUINT64(&self, guidkey: *const GUID) -> windows_core::Result<u64> {
        unsafe { self.attrs.GetUINT64(guidkey) }
    }
    fn GetDouble(&self, guidkey: *const GUID) -> windows_core::Result<f64> {
        unsafe { self.attrs.GetDouble(guidkey) }
    }
    fn GetGUID(&self, guidkey: *const GUID) -> windows_core::Result<GUID> {
        unsafe { self.attrs.GetGUID(guidkey) }
    }
    fn GetStringLength(&self, guidkey: *const GUID) -> windows_core::Result<u32> {
        unsafe { self.attrs.GetStringLength(guidkey) }
    }
    fn GetString(&self, guidkey: *const GUID, pwszvalue: PWSTR, cchbufsize: u32, pcchlength: *mut u32) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(&self.attrs).GetString)(
                self.attrs.as_raw(),
                guidkey,
                pwszvalue,
                cchbufsize,
                pcchlength,
            )
            .ok()
        }
    }
    fn GetAllocatedString(&self, guidkey: *const GUID, ppwszvalue: *mut PWSTR, pcchlength: *mut u32) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(&self.attrs).GetAllocatedString)(
                self.attrs.as_raw(),
                guidkey,
                ppwszvalue,
                pcchlength,
            )
            .ok()
        }
    }
    fn GetBlobSize(&self, guidkey: *const GUID) -> windows_core::Result<u32> {
        unsafe { self.attrs.GetBlobSize(guidkey) }
    }
    fn GetBlob(&self, guidkey: *const GUID, pbuf: *mut u8, cbbufsize: u32, pcbblobsize: *mut u32) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(&self.attrs).GetBlob)(
                self.attrs.as_raw(),
                guidkey,
                pbuf,
                cbbufsize,
                pcbblobsize,
            )
            .ok()
        }
    }
    fn GetAllocatedBlob(&self, guidkey: *const GUID, ppbuf: *mut *mut u8, pcbsize: *mut u32) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(&self.attrs).GetAllocatedBlob)(
                self.attrs.as_raw(),
                guidkey,
                ppbuf,
                pcbsize,
            )
            .ok()
        }
    }
    fn GetUnknown(&self, guidkey: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(&self.attrs).GetUnknown)(self.attrs.as_raw(), guidkey, riid, ppv)
                .ok()
        }
    }
    fn SetItem(&self, guidkey: *const GUID, value: *const PROPVARIANT) -> windows_core::Result<()> {
        unsafe { (Interface::vtable(&self.attrs).SetItem)(self.attrs.as_raw(), guidkey, value).ok() }
    }
    fn DeleteItem(&self, guidkey: *const GUID) -> windows_core::Result<()> {
        unsafe { self.attrs.DeleteItem(guidkey) }
    }
    fn DeleteAllItems(&self) -> windows_core::Result<()> {
        unsafe { self.attrs.DeleteAllItems() }
    }
    fn SetUINT32(&self, guidkey: *const GUID, unvalue: u32) -> windows_core::Result<()> {
        unsafe { self.attrs.SetUINT32(guidkey, unvalue) }
    }
    fn SetUINT64(&self, guidkey: *const GUID, unvalue: u64) -> windows_core::Result<()> {
        unsafe { self.attrs.SetUINT64(guidkey, unvalue) }
    }
    fn SetDouble(&self, guidkey: *const GUID, fvalue: f64) -> windows_core::Result<()> {
        unsafe { self.attrs.SetDouble(guidkey, fvalue) }
    }
    fn SetGUID(&self, guidkey: *const GUID, guidvalue: *const GUID) -> windows_core::Result<()> {
        unsafe { (Interface::vtable(&self.attrs).SetGUID)(self.attrs.as_raw(), guidkey, guidvalue).ok() }
    }
    fn SetString(&self, guidkey: *const GUID, wszvalue: &PCWSTR) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(&self.attrs).SetString)(self.attrs.as_raw(), guidkey, *wszvalue).ok()
        }
    }
    fn SetBlob(&self, guidkey: *const GUID, pbuf: *const u8, cbbufsize: u32) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(&self.attrs).SetBlob)(self.attrs.as_raw(), guidkey, pbuf, cbbufsize)
                .ok()
        }
    }
    fn SetUnknown(&self, guidkey: *const GUID, punknown: Ref<IUnknown>) -> windows_core::Result<()> {
        let raw_unk = punknown.as_ref().map_or(core::ptr::null_mut(), Interface::as_raw);
        unsafe {
            (Interface::vtable(&self.attrs).SetUnknown)(self.attrs.as_raw(), guidkey, raw_unk).ok()
        }
    }
    fn LockStore(&self) -> windows_core::Result<()> {
        unsafe { self.attrs.LockStore() }
    }
    fn UnlockStore(&self) -> windows_core::Result<()> {
        unsafe { self.attrs.UnlockStore() }
    }
    fn GetCount(&self) -> windows_core::Result<u32> {
        unsafe { self.attrs.GetCount() }
    }
    fn GetItemByIndex(&self, unindex: u32, pguidkey: *mut GUID, pvalue: *mut PROPVARIANT) -> windows_core::Result<()> {
        unsafe {
            (Interface::vtable(&self.attrs).GetItemByIndex)(
                self.attrs.as_raw(),
                unindex,
                pguidkey,
                pvalue,
            )
            .ok()
        }
    }
    fn CopyAllItems(&self, pdest: Ref<IMFAttributes>) -> windows_core::Result<()> {
        let raw_dest = pdest.as_ref().map_or(core::ptr::null_mut(), Interface::as_raw);
        unsafe {
            (Interface::vtable(&self.attrs).CopyAllItems)(self.attrs.as_raw(), raw_dest).ok()
        }
    }
}

struct StreamInner {
    state: MF_STREAM_STATE,
    shutdown: bool,
    format: MfFormat,
    shm_name: String,
    user_sid: Option<String>,
    shm: Option<ShmReader>,
    raw_nv12: Vec<u8>,
    standby: proto::StandbyRenderer,
    started_at: Instant,
    next_sample_at: Option<Instant>,
}

struct SourceInner {
    shutdown: bool,
    stream_sent: bool,
    _stream_desc: IMFStreamDescriptor,
    pres_desc: IMFPresentationDescriptor,
    source_attrs: IMFAttributes,
    stream_attrs: IMFAttributes,
    stream: IMFMediaStream,
    stream_events: IMFMediaEventQueue,
    stream_inner: Arc<Mutex<StreamInner>>,
}

struct SourceBackRef {
    ptr: Mutex<Option<usize>>,
}

#[implement(
    IMFMediaSourceEx,
    IMFMediaSource,
    IMFMediaEventGenerator,
    IMFGetService,
    IKsControl,
    IMFSampleAllocatorControl
)]
struct VCamMediaSource {
    events: IMFMediaEventQueue,
    inner: Mutex<SourceInner>,
    back_ref: Arc<SourceBackRef>,
}

impl VCamMediaSource {
    fn create(
        activate_attrs: Option<&IMFAttributes>,
        shm_name: Option<String>,
        user_sid: Option<String>,
    ) -> windows_core::Result<IMFMediaSource> {
        lock_module();
        let events = unsafe { MFCreateEventQueue()? };

        let media_types: Vec<Option<IMFMediaType>> = MF_FORMATS
            .iter()
            .map(|&f| create_media_type(f).map(Some))
            .collect::<windows_core::Result<_>>()?;
        let stream_desc = unsafe { MFCreateStreamDescriptor(0, &media_types)? };
        unsafe {
            let handler = stream_desc.GetMediaTypeHandler()?;
            if let Some(first) = media_types.first().and_then(|m| m.as_ref()) {
                handler.SetCurrentMediaType(first)?;
            }
            let name = to_wide("Video");
            let _ = stream_desc.SetString(&MF_SD_STREAM_NAME, PCWSTR(name.as_ptr()));
            // FrameServer inspects stream descriptor attributes during FsProxy initialization.
            stream_desc.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE_GUID)?;
            stream_desc.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
            stream_desc.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
            stream_desc.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, 1)?;
        }

        let descs = [Some(stream_desc.clone())];
        let pres_desc = unsafe { MFCreatePresentationDescriptor(Some(&descs))? };
        unsafe { pres_desc.SelectStream(0)? };

        let mut source_attrs = None;
        unsafe { MFCreateAttributes(&mut source_attrs, 8)? };
        let source_attrs = source_attrs.ok_or_else(|| windows_core::Error::from(E_POINTER))?;
        unsafe {
            if let Some(act) = activate_attrs {
                let _ = act.CopyAllItems(&source_attrs);
            }
            let friendly = to_wide(proto::FRIENDLY_NAME);
            let _ = source_attrs.SetString(
                &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
                PCWSTR(friendly.as_ptr()),
            );
            let _ = source_attrs.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            );
        }

        let mut stream_attrs = None;
        unsafe { MFCreateAttributes(&mut stream_attrs, 6)? };
        let stream_attrs = stream_attrs.ok_or_else(|| windows_core::Error::from(E_POINTER))?;
        unsafe {
            stream_attrs.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE_GUID)?;
            stream_attrs.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
            stream_attrs.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
            stream_attrs.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, 1)?;
        }

        let resolved_shm_name = shm_name.unwrap_or_else(|| match user_sid.as_deref() {
            Some(sid) if !sid.is_empty() => format!("{}{}", proto::GLOBAL_SHM_PREFIX, sid),
            _ => proto::GLOBAL_SHARED_SHM_NAME.to_owned(),
        });

        let shm = if resolved_shm_name.starts_with("Global\\") {
            ShmReader::create_for_frameserver(&resolved_shm_name, user_sid.as_deref())
                .or_else(|| ShmReader::open_readonly(&resolved_shm_name))
                .or_else(|| ShmReader::open_readonly(proto::LOCAL_SHM_NAME))
        } else {
            ShmReader::open_readonly(&resolved_shm_name)
        };

        let stream_inner = Arc::new(Mutex::new(StreamInner {
            state: MF_STREAM_STATE_STOPPED,
            shutdown: false,
            format: MF_FORMATS[0],
            shm_name: resolved_shm_name,
            user_sid,
            shm,
            raw_nv12: Vec::new(),
            standby: proto::StandbyRenderer::new(),
            started_at: Instant::now(),
            next_sample_at: None,
        }));
        let back_ref = Arc::new(SourceBackRef {
            ptr: Mutex::new(None),
        });
        let stream_events = unsafe { MFCreateEventQueue()? };
        let stream: IMFMediaStream = VCamMediaStream {
            events: stream_events.clone(),
            stream_desc: stream_desc.clone(),
            inner: Arc::clone(&stream_inner),
            back_ref: Arc::clone(&back_ref),
            timer: HighResTimer::new(),
        }
        .into();

        let source: IMFMediaSource = Self {
            events,
            inner: Mutex::new(SourceInner {
                shutdown: false,
                stream_sent: false,
                _stream_desc: stream_desc,
                pres_desc,
                source_attrs,
                stream_attrs,
                stream,
                stream_events,
                stream_inner,
            }),
            back_ref: Arc::clone(&back_ref),
        }
        .into();
        *back_ref.ptr.lock().unwrap_or_else(|e| e.into_inner()) = Some(source.as_raw() as usize);
        Ok(source)
    }
}

impl Drop for VCamMediaSource {
    fn drop(&mut self) {
        if let Ok(mut g) = self.back_ref.ptr.lock() {
            *g = None;
        }
        unlock_module();
    }
}

impl IMFMediaEventGenerator_Impl for VCamMediaSource_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> windows_core::Result<IMFMediaEvent> {
        unsafe { self.events.GetEvent(dwflags.0) }
    }
    fn BeginGetEvent(&self, pcallback: Ref<IMFAsyncCallback>, punkstate: Ref<IUnknown>) -> windows_core::Result<()> {
        unsafe { self.events.BeginGetEvent(pcallback.ok()?, punkstate.as_ref()) }
    }
    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> windows_core::Result<IMFMediaEvent> {
        unsafe { self.events.EndGetEvent(presult.ok()?) }
    }
    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> windows_core::Result<()> {
        unsafe { self.events.QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue) }
    }
}

impl IMFMediaSource_Impl for VCamMediaSource_Impl {
    fn GetCharacteristics(&self) -> windows_core::Result<u32> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN_HR.into());
        }
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> windows_core::Result<IMFPresentationDescriptor> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN_HR.into());
        }
        unsafe { guard.pres_desc.Clone() }
    }

    fn Start(
        &self,
        ppresentationdescriptor: Ref<IMFPresentationDescriptor>,
        pguidtimeformat: *const GUID,
        pvarstartposition: *const PROPVARIANT,
    ) -> windows_core::Result<()> {
        if !pguidtimeformat.is_null() && unsafe { *pguidtimeformat } != GUID::zeroed() {
            return Err(E_INVALIDARG.into());
        }
        let pd = ppresentationdescriptor.ok()?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN_HR.into());
        }
        let mut selected = BOOL(0);
        let mut sd = None;
        let is_selected = unsafe { pd.GetStreamDescriptorByIndex(0, &mut selected, &mut sd) }
            .is_ok()
            && selected.as_bool();
        if is_selected {
            if let Some(sd) = sd
                && let Ok(handler) = unsafe { sd.GetMediaTypeHandler() }
                && let Ok(cur) = unsafe { handler.GetCurrentMediaType() }
            {
                // Keep our internal stream_desc synchronized with the negotiated media type
                // from the caller's cloned presentation descriptor so SetStreamState(RUNNING)
                // never reverts back to the initial default format.
                if let Ok(own_handler) = unsafe { guard._stream_desc.GetMediaTypeHandler() } {
                    let _ = unsafe { own_handler.SetCurrentMediaType(&cur) };
                }
                let mut st = guard.stream_inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(parsed) = parse_media_type(&cur, st.format) {
                    st.format = parsed;
                }
            }

            let stream_unk: IUnknown = guard.stream.cast()?;
            let event_type = if guard.stream_sent {
                MEUpdatedStream.0 as u32
            } else {
                guard.stream_sent = true;
                MENewStream.0 as u32
            };
            unsafe {
                self.events.QueueEventParamUnk(
                    event_type,
                    &GUID::zeroed(),
                    S_OK,
                    Some(&stream_unk),
                )?;
            }

            let stream2: IMFMediaStream2 = guard.stream.cast()?;
            unsafe { stream2.SetStreamState(MF_STREAM_STATE_RUNNING)? };
        } else {
            let stream2: IMFMediaStream2 = guard.stream.cast()?;
            let _ = unsafe { stream2.SetStreamState(MF_STREAM_STATE_STOPPED) };
        }

        unsafe {
            self.events.QueueEventParamVar(
                MESourceStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                pvarstartposition,
            )?;
        }
        Ok(())
    }

    fn Stop(&self) -> windows_core::Result<()> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN_HR.into());
        }
        let stream2: IMFMediaStream2 = guard.stream.cast()?;
        unsafe { stream2.SetStreamState(MF_STREAM_STATE_STOPPED)? };
        unsafe {
            self.events.QueueEventParamVar(
                MESourceStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                core::ptr::null(),
            )?;
        }
        Ok(())
    }

    fn Pause(&self) -> windows_core::Result<()> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN_HR.into());
        }
        let stream2: IMFMediaStream2 = guard.stream.cast()?;
        unsafe { stream2.SetStreamState(MF_STREAM_STATE_PAUSED)? };
        unsafe {
            self.events.QueueEventParamVar(
                MESourcePaused.0 as u32,
                &GUID::zeroed(),
                S_OK,
                core::ptr::null(),
            )?;
        }
        Ok(())
    }

    fn Shutdown(&self) -> windows_core::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.shutdown {
            guard.shutdown = true;
            {
                let mut st = guard.stream_inner.lock().unwrap_or_else(|e| e.into_inner());
                st.shutdown = true;
                st.state = MF_STREAM_STATE_STOPPED;
                st.shm = None;
            }
            let _ = unsafe { guard.stream_events.Shutdown() };
            let _ = unsafe { self.events.Shutdown() };
        }
        Ok(())
    }
}

impl IMFMediaSourceEx_Impl for VCamMediaSource_Impl {
    fn GetSourceAttributes(&self) -> windows_core::Result<IMFAttributes> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN_HR.into());
        }
        Ok(guard.source_attrs.clone())
    }

    fn GetStreamAttributes(&self, dwstreamidentifier: u32) -> windows_core::Result<IMFAttributes> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN_HR.into());
        }
        if dwstreamidentifier != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER_HR.into());
        }
        Ok(guard.stream_attrs.clone())
    }

    fn SetD3DManager(&self, _pmanager: Ref<IUnknown>) -> windows_core::Result<()> {
        Ok(())
    }
}

impl IMFGetService_Impl for VCamMediaSource_Impl {
    fn GetService(
        &self,
        _guidservice: *const GUID,
        _riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows_core::Result<()> {
        if !ppvobject.is_null() {
            unsafe { *ppvobject = core::ptr::null_mut() };
        }
        Err(MF_E_UNSUPPORTED_SERVICE_HR.into())
    }
}

impl IMFSampleAllocatorControl_Impl for VCamMediaSource_Impl {
    fn SetDefaultAllocator(
        &self,
        dwoutputstreamid: u32,
        _pallocator: Ref<IUnknown>,
    ) -> windows_core::Result<()> {
        if dwoutputstreamid != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER_HR.into());
        }
        Ok(())
    }

    fn GetAllocatorUsage(
        &self,
        dwoutputstreamid: u32,
        pdwinputstreamid: *mut u32,
        peusage: *mut MFSampleAllocatorUsage,
    ) -> windows_core::Result<()> {
        if dwoutputstreamid != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER_HR.into());
        }
        if !pdwinputstreamid.is_null() {
            unsafe { *pdwinputstreamid = 0 };
        }
        if !peusage.is_null() {
            unsafe { *peusage = MFSampleAllocatorUsage_UsesCustomAllocator };
        }
        Ok(())
    }
}

impl IKsControl_Impl for VCamMediaSource_Impl {
    fn KsProperty(
        &self,
        _property: *const KSIDENTIFIER,
        _propertylength: u32,
        _propertydata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> windows_core::Result<()> {
        if !bytesreturned.is_null() {
            unsafe { *bytesreturned = 0 };
        }
        Err(ERROR_SET_NOT_FOUND_HR.into())
    }

    fn KsMethod(
        &self,
        _method: *const KSIDENTIFIER,
        _methodlength: u32,
        _methoddata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> windows_core::Result<()> {
        if !bytesreturned.is_null() {
            unsafe { *bytesreturned = 0 };
        }
        Err(ERROR_SET_NOT_FOUND_HR.into())
    }

    fn KsEvent(
        &self,
        _event: *const KSIDENTIFIER,
        _eventlength: u32,
        _eventdata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> windows_core::Result<()> {
        if !bytesreturned.is_null() {
            unsafe { *bytesreturned = 0 };
        }
        Err(ERROR_SET_NOT_FOUND_HR.into())
    }
}

#[implement(IMFMediaStream2, IMFMediaStream, IMFMediaEventGenerator)]
struct VCamMediaStream {
    events: IMFMediaEventQueue,
    stream_desc: IMFStreamDescriptor,
    inner: Arc<Mutex<StreamInner>>,
    back_ref: Arc<SourceBackRef>,
    timer: Option<HighResTimer>,
}

impl IMFMediaEventGenerator_Impl for VCamMediaStream_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> windows_core::Result<IMFMediaEvent> {
        unsafe { self.events.GetEvent(dwflags.0) }
    }
    fn BeginGetEvent(&self, pcallback: Ref<IMFAsyncCallback>, punkstate: Ref<IUnknown>) -> windows_core::Result<()> {
        unsafe { self.events.BeginGetEvent(pcallback.ok()?, punkstate.as_ref()) }
    }
    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> windows_core::Result<IMFMediaEvent> {
        unsafe { self.events.EndGetEvent(presult.ok()?) }
    }
    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> windows_core::Result<()> {
        unsafe { self.events.QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue) }
    }
}

impl IMFMediaStream_Impl for VCamMediaStream_Impl {
    fn GetMediaSource(&self) -> windows_core::Result<IMFMediaSource> {
        let guard = self.back_ref.ptr.lock().unwrap_or_else(|e| e.into_inner());
        let ptr = guard.ok_or_else(|| windows_core::Error::from(MF_E_SHUTDOWN_HR))? as *mut c_void;
        unsafe {
            let borrowed: IMFMediaSource = core::mem::transmute_copy(&ptr);
            let owned = borrowed.clone();
            core::mem::forget(borrowed);
            Ok(owned)
        }
    }

    fn GetStreamDescriptor(&self) -> windows_core::Result<IMFStreamDescriptor> {
        Ok(self.stream_desc.clone())
    }

    fn RequestSample(&self, ptoken: Ref<IUnknown>) -> windows_core::Result<()> {
        let (fmt, frame_wait) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return Err(MF_E_SHUTDOWN_HR.into());
            }
            let interval = Duration::from_nanos(
                (1_000_000_000u64 * u64::from(guard.format.fps_den.max(1)))
                    / u64::from(guard.format.fps_num.max(1)),
            );
            let now = Instant::now();
            let target = match guard.next_sample_at {
                Some(next) if now.saturating_duration_since(next) <= interval * 4 => next,
                _ => now,
            };
            guard.next_sample_at = Some(target + interval);
            let wait = target.checked_duration_since(now);
            (guard.format, wait)
        };
        if let Some(wait) = frame_wait {
            let clamped = wait.min(Duration::from_millis(100));
            if let Some(timer) = &self.timer {
                timer.sleep(clamped);
            } else {
                std::thread::sleep(clamped);
            }
        }

        let sample_size = (fmt.width * fmt.height * 3) / 2;
        let buffer = unsafe { MFCreateMemoryBuffer(sample_size)? };
        {
            let mut ptr = core::ptr::null_mut();
            let mut max_len = 0u32;
            unsafe { buffer.Lock(&mut ptr, Some(&mut max_len), None)? };
            let slice = unsafe { core::slice::from_raw_parts_mut(ptr, sample_size as usize) };

            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                drop(guard);
                let _ = unsafe { buffer.Unlock() };
                return Err(MF_E_SHUTDOWN_HR.into());
            }
            if guard.shm.is_none() {
                guard.shm = if guard.shm_name.starts_with("Global\\") {
                    ShmReader::create_for_frameserver(&guard.shm_name, guard.user_sid.as_deref())
                        .or_else(|| ShmReader::open_readonly(&guard.shm_name))
                } else {
                    ShmReader::open_readonly(&guard.shm_name)
                };
            }
            let StreamInner {
                shm,
                raw_nv12,
                standby,
                started_at,
                ..
            } = &mut *guard;
            let got = shm.as_ref().and_then(|r| r.read_frame(raw_nv12));
            let display_fps = ((fmt.fps_num as f32 / fmt.fps_den.max(1) as f32).round() as u32)
                .clamp(1, 240);
            if let Some(meta) = got {
                proto::scale_letterbox_nv12(
                    raw_nv12,
                    meta.width,
                    meta.height,
                    slice,
                    fmt.width,
                    fmt.height,
                    fmt.width as usize,
                );
            } else {
                standby.render_nv12_with_info(
                    slice,
                    fmt.width,
                    fmt.height,
                    fmt.width as usize,
                    display_fps,
                    "NV12",
                    started_at.elapsed().as_secs_f32(),
                );
            }
            drop(guard);

            unsafe {
                buffer.Unlock()?;
                buffer.SetCurrentLength(sample_size)?;
            }
        }

        let sample = unsafe { MFCreateSample()? };
        let duration_100ns =
            (10_000_000i64 * i64::from(fmt.fps_den.max(1))) / i64::from(fmt.fps_num.max(1));
        unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(MFGetSystemTime())?;
            sample.SetSampleDuration(duration_100ns)?;
            if let Some(tok) = ptoken.as_ref() {
                sample.SetUnknown(&MFSampleExtension_Token, tok)?;
            }
            let sample_unk: IUnknown = sample.cast()?;
            self.events.QueueEventParamUnk(
                MEMediaSample.0 as u32,
                &GUID::zeroed(),
                S_OK,
                Some(&sample_unk),
            )?;
        }
        Ok(())
    }
}

impl IMFMediaStream2_Impl for VCamMediaStream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> windows_core::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN_HR.into());
        }
        if value == MF_STREAM_STATE_RUNNING
            && let Ok(handler) = unsafe { self.stream_desc.GetMediaTypeHandler() }
            && let Ok(cur) = unsafe { handler.GetCurrentMediaType() }
            && let Some(parsed) = parse_media_type(&cur, guard.format)
        {
            guard.format = parsed;
            guard.next_sample_at = None;
        }
        guard.state = value;
        drop(guard);
        let met = match value {
            MF_STREAM_STATE_RUNNING => MEStreamStarted.0 as u32,
            MF_STREAM_STATE_PAUSED => MEStreamPaused.0 as u32,
            _ => MEStreamStopped.0 as u32,
        };
        let _ = unsafe {
            self.events
                .QueueEventParamVar(met, &GUID::zeroed(), S_OK, core::ptr::null())
        };
        Ok(())
    }

    fn GetStreamState(&self) -> windows_core::Result<MF_STREAM_STATE> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(MF_E_SHUTDOWN_HR.into());
        }
        Ok(guard.state)
    }
}

pub fn create_activate(riid: &GUID, object: *mut *mut c_void) -> windows_core::Result<()> {
    let activate: IMFActivate = VCamActivate::new()?.into();
    let hr = unsafe { activate.query(riid, object) };
    if hr.is_ok() {
        return Ok(());
    }
    let source = VCamMediaSource::create(None, None, None)?;
    let hr2 = unsafe { source.query(riid, object) };
    if hr2.is_ok() {
        return Ok(());
    }
    Err(E_NOINTERFACE.into())
}
