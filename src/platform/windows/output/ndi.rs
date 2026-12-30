//! Dynamic NDI Runtime loader and asynchronous video (NV12) + audio (48 kHz stereo f32 planar) sender.
//!
//! Never bundles proprietary NDI binaries; dynamically loads `Processing.NDI.Lib.x64.dll` from
//! the application folder or the installed NDI Runtime (`NDI_RUNTIME_DIR_V6` / `V5` / `V4`).

use crate::media::audio::tap::AudioTapReader;
use anyhow::{Context, Result, anyhow};
use core::ffi::{c_char, c_void};
use std::ffi::CString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

const NDI_FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
const NDI_FOURCC_FLTP: u32 = u32::from_le_bytes(*b"FLTp");
const NDI_FRAME_FORMAT_PROGRESSIVE: i32 = 1;
const NDI_SEND_TIMECODE_SYNTHESIZE: i64 = i64::MAX;

#[repr(C)]
struct NdiSendCreate {
    p_ndi_name: *const c_char,
    p_groups: *const c_char,
    clock_video: bool,
    clock_audio: bool,
}

#[repr(C)]
struct NdiVideoFrameV2 {
    xres: i32,
    yres: i32,
    fourcc: u32,
    frame_rate_n: i32,
    frame_rate_d: i32,
    picture_aspect_ratio: f32,
    frame_format_type: i32,
    timecode: i64,
    p_data: *mut u8,
    line_stride_in_bytes: i32,
    p_metadata: *const c_char,
    timestamp: i64,
}

#[repr(C)]
struct NdiAudioFrameV3 {
    sample_rate: i32,
    no_channels: i32,
    no_samples: i32,
    timecode: i64,
    fourcc: u32,
    p_data: *mut u8,
    channel_stride_in_bytes: i32,
    p_metadata: *const c_char,
    timestamp: i64,
}

type FnInitialize = unsafe extern "C" fn() -> bool;
type FnSendCreate = unsafe extern "C" fn(*const NdiSendCreate) -> *mut c_void;
type FnSendDestroy = unsafe extern "C" fn(*mut c_void);
type FnSendVideoAsyncV2 = unsafe extern "C" fn(*mut c_void, *const NdiVideoFrameV2);
type FnSendAudioV3 = unsafe extern "C" fn(*mut c_void, *const NdiAudioFrameV3);
type FnSendGetNoConnections = unsafe extern "C" fn(*mut c_void, u32) -> i32;

struct NdiRuntime {
    _lib: libloading::Library,
    path: PathBuf,
    send_create: FnSendCreate,
    send_destroy: FnSendDestroy,
    send_video_async_v2: FnSendVideoAsyncV2,
    send_audio_v3: Option<FnSendAudioV3>,
    send_get_no_connections: Option<FnSendGetNoConnections>,
}

unsafe impl Send for NdiRuntime {}
unsafe impl Sync for NdiRuntime {}

static RUNTIME: OnceLock<std::result::Result<NdiRuntime, String>> = OnceLock::new();

fn candidate_dll_paths() -> Vec<PathBuf> {
    const DLL: &str = "Processing.NDI.Lib.x64.dll";
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        paths.push(dir.join(DLL));
    }
    for env_key in [
        "NDI_RUNTIME_DIR_V6",
        "NDI_RUNTIME_DIR_V5",
        "NDI_RUNTIME_DIR_V4",
        "NDI_RUNTIME_DIR_V3",
    ] {
        if let Some(dir) = std::env::var_os(env_key) {
            paths.push(PathBuf::from(dir).join(DLL));
        }
    }
    for standard in [
        r"C:\Program Files\NDI\NDI 6 Runtime\v6",
        r"C:\Program Files\NDI\NDI 6 Tools\Runtime",
        r"C:\Program Files\NDI\NDI 5 Runtime\v5",
        r"C:\Program Files\NDI\NDI 5 Tools\Runtime",
        r"C:\Program Files\NewTek\NDI 4 Runtime\v4",
    ] {
        paths.push(PathBuf::from(standard).join(DLL));
    }
    paths.push(PathBuf::from(DLL));
    paths
}

fn load_runtime() -> std::result::Result<&'static NdiRuntime, String> {
    RUNTIME
        .get_or_init(|| {
            let mut last_err = String::from("未找到 Processing.NDI.Lib.x64.dll");
            for path in candidate_dll_paths() {
                if path.components().count() > 1 && !path.exists() {
                    continue;
                }
                let loaded = unsafe { libloading::Library::new(&path) };
                let lib = match loaded {
                    Ok(lib) => lib,
                    Err(err) => {
                        last_err = format!("{}：{}", path.display(), err);
                        continue;
                    }
                };
                let init: FnInitialize = match unsafe { lib.get(b"NDIlib_initialize\0") } {
                    Ok(sym) => *sym,
                    Err(err) => {
                        last_err = format!("缺少 NDIlib_initialize：{err}");
                        continue;
                    }
                };
                if !unsafe { init() } {
                    last_err = "NDIlib_initialize 返回失败（CPU 可能不支持 NDI Runtime）".to_owned();
                    continue;
                }
                let send_create: FnSendCreate = match unsafe { lib.get(b"NDIlib_send_create\0") } {
                    Ok(sym) => *sym,
                    Err(err) => {
                        last_err = format!("缺少 NDIlib_send_create：{err}");
                        continue;
                    }
                };
                let send_destroy: FnSendDestroy = match unsafe { lib.get(b"NDIlib_send_destroy\0") }
                {
                    Ok(sym) => *sym,
                    Err(err) => {
                        last_err = format!("缺少 NDIlib_send_destroy：{err}");
                        continue;
                    }
                };
                let send_video_async_v2: FnSendVideoAsyncV2 =
                    match unsafe { lib.get(b"NDIlib_send_send_video_async_v2\0") } {
                        Ok(sym) => *sym,
                        Err(err) => {
                            last_err = format!("缺少 NDIlib_send_send_video_async_v2：{err}");
                            continue;
                        }
                    };
                let send_audio_v3 = unsafe { lib.get::<FnSendAudioV3>(b"NDIlib_send_send_audio_v3\0") }
                    .ok()
                    .map(|s| *s);
                let send_get_no_connections = unsafe {
                    lib.get::<FnSendGetNoConnections>(b"NDIlib_send_get_no_connections\0")
                }
                .ok()
                .map(|s| *s);
                tracing::info!(dll = %path.display(), "loaded NDI Runtime");
                return Ok(NdiRuntime {
                    _lib: lib,
                    path,
                    send_create,
                    send_destroy,
                    send_video_async_v2,
                    send_audio_v3,
                    send_get_no_connections,
                });
            }
            Err(format!(
                "未检测到 NDI Runtime（请安装官方免费 NDI Runtime 或将 Processing.NDI.Lib.x64.dll 置于程序目录）。{last_err}"
            ))
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub(crate) fn runtime_available() -> std::result::Result<PathBuf, String> {
    load_runtime().map(|r| r.path.clone())
}

pub(crate) struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub data: Vec<u8>,
}

struct SharedSlot {
    pending: Mutex<Option<Nv12Frame>>,
    stop: AtomicBool,
    audio_enabled: AtomicBool,
    connections: AtomicI32,
}

pub(crate) struct NdiSender {
    name: String,
    shared: Arc<SharedSlot>,
    wake: std::thread::Thread,
    worker: Option<JoinHandle<()>>,
}

impl NdiSender {
    pub fn new(
        name: &str,
        audio_tap: Option<AudioTapReader>,
        audio_enabled: bool,
    ) -> Result<Self> {
        let runtime = load_runtime().map_err(|msg| anyhow!(msg))?;
        let clean_name = if name.trim().is_empty() {
            "OpenUUYC".to_owned()
        } else {
            name.trim().to_owned()
        };
        let c_name = CString::new(clean_name.as_str()).context("NDI 名称包含空字符")?;
        let create_desc = NdiSendCreate {
            p_ndi_name: c_name.as_ptr(),
            p_groups: core::ptr::null(),
            clock_video: false,
            clock_audio: false,
        };
        let raw_sender = unsafe { (runtime.send_create)(&create_desc) };
        if raw_sender.is_null() {
            anyhow::bail!("创建 NDI 发送端失败");
        }
        let sender_addr = raw_sender as usize;
        let shared = Arc::new(SharedSlot {
            pending: Mutex::new(None),
            stop: AtomicBool::new(false),
            audio_enabled: AtomicBool::new(audio_enabled),
            connections: AtomicI32::new(0),
        });
        let worker_shared = Arc::clone(&shared);
        let thread_name = clean_name.clone();
        let worker = std::thread::Builder::new()
            .name("OpenUUYC NDI Sender".to_owned())
            .spawn(move || {
                let sender_ptr = sender_addr as *mut c_void;
                let mut front_buf: Vec<u8> = Vec::new();
                let mut back_buf: Vec<u8> = Vec::new();
                let mut planar_audio = [0.0_f32; crate::media::audio::BLOCK * 2];
                let mut last_conn_poll = std::time::Instant::now();

                while !worker_shared.stop.load(Ordering::Acquire) {
                    let mut did_work = false;

                    // 1. Drain 10 ms stereo audio blocks and send planar float audio to NDI.
                    if let (Some(tap), Some(send_audio)) = (&audio_tap, runtime.send_audio_v3) {
                        let send_enabled = worker_shared.audio_enabled.load(Ordering::Acquire);
                        while let Some(block) = tap.pop() {
                            if !send_enabled {
                                continue;
                            }
                            let frames = crate::media::audio::BLOCK;
                            for i in 0..frames {
                                planar_audio[i] = block.samples[i * 2];
                                planar_audio[frames + i] = block.samples[i * 2 + 1];
                            }
                            let audio_frame = NdiAudioFrameV3 {
                                sample_rate: 48_000,
                                no_channels: 2,
                                no_samples: frames as i32,
                                timecode: NDI_SEND_TIMECODE_SYNTHESIZE,
                                fourcc: NDI_FOURCC_FLTP,
                                p_data: planar_audio.as_mut_ptr().cast(),
                                channel_stride_in_bytes: (frames * 4) as i32,
                                p_metadata: core::ptr::null(),
                                timestamp: 0,
                            };
                            unsafe { send_audio(sender_ptr, &audio_frame) };
                            did_work = true;
                        }
                    }

                    // 2. Take newest NV12 video frame (dropping older unread frames).
                    let next_video = worker_shared
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    if let Some(frame) = next_video {
                        core::mem::swap(&mut front_buf, &mut back_buf);
                        front_buf = frame.data;
                        let aspect = if frame.height > 0 {
                            frame.width as f32 / frame.height as f32
                        } else {
                            16.0 / 9.0
                        };
                        let video_frame = NdiVideoFrameV2 {
                            xres: frame.width as i32,
                            yres: frame.height as i32,
                            fourcc: NDI_FOURCC_NV12,
                            frame_rate_n: frame.fps_num.max(1) as i32,
                            frame_rate_d: frame.fps_den.max(1) as i32,
                            picture_aspect_ratio: aspect,
                            frame_format_type: NDI_FRAME_FORMAT_PROGRESSIVE,
                            timecode: NDI_SEND_TIMECODE_SYNTHESIZE,
                            p_data: front_buf.as_mut_ptr(),
                            line_stride_in_bytes: frame.width as i32,
                            p_metadata: core::ptr::null(),
                            timestamp: 0,
                        };
                        unsafe { (runtime.send_video_async_v2)(sender_ptr, &video_frame) };
                        did_work = true;
                    }

                    if last_conn_poll.elapsed() >= Duration::from_millis(500) {
                        last_conn_poll = std::time::Instant::now();
                        if let Some(get_conns) = runtime.send_get_no_connections {
                            let count = unsafe { get_conns(sender_ptr, 0) };
                            worker_shared.connections.store(count, Ordering::Relaxed);
                        }
                    }

                    if !did_work {
                        let wait = if audio_tap.is_some()
                            && worker_shared.audio_enabled.load(Ordering::Acquire)
                        {
                            Duration::from_millis(5)
                        } else {
                            Duration::from_millis(20)
                        };
                        std::thread::park_timeout(wait);
                    }
                }

                // Flush any in-flight async video buffer before freeing `front_buf`/`back_buf`.
                unsafe {
                    (runtime.send_video_async_v2)(sender_ptr, core::ptr::null());
                    (runtime.send_destroy)(sender_ptr);
                }
                tracing::info!(sender = %thread_name, "NDI sender stopped");
            })
            .context("create NDI sender thread")?;
        let wake = worker.thread().clone();
        tracing::info!(sender = %clean_name, "NDI sender started");
        Ok(Self {
            name: clean_name,
            shared,
            wake,
            worker: Some(worker),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn set_audio_enabled(&self, enabled: bool) {
        self.shared.audio_enabled.store(enabled, Ordering::Release);
    }

    pub fn connections(&self) -> i32 {
        self.shared.connections.load(Ordering::Relaxed)
    }

    pub fn submit_nv12(&self, frame: Nv12Frame) {
        *self
            .shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(frame);
        self.wake.unpark();
    }
}

impl Drop for NdiSender {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.wake.unpark();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
