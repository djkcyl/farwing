//! Headless video decoding tap & zero-overhead GUI viewer snapshot hub.
//!
//! - When a GUI viewer window is already displaying a device, MCP attaches to
//!   `FrameSnapshotHub` and captures frames on demand with zero idle overhead
//!   and without competing for the `RtpForwarder` lease.
//! - When no GUI viewer is open, `HeadlessVideoTap` owns the viewing lease,
//!   decodes frames via `DecoderPool` (software-first for zero swapchain overhead,
//!   D3D11 DXVA readback fallback for H.265/HW-only streams), and cleanly returns
//!   the lease whenever the user opens a GUI viewer window.

use crate::media::VideoCodec;
use crate::media::decoder::{DecoderCandidate, NativeVideoDecoder, RenderSurface};
use crate::media::decoder_pool::DecoderPool;
use crate::media::selection::DecoderPreference;
use crate::media::video_color::{ColorMatrix, RenderColor};
use crate::media::video_format::parse_stream_format;
use crate::platform::surface::D3D11Surface;
use crate::transport::rtc::{EncodedVideoFrame, VideoFrameSink};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine as _;
use image::{ImageBuffer, Rgba, RgbaImage};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub captured_at: Instant,
    pub source: &'static str,
}

#[derive(Clone, Debug)]
pub struct CaptureOptions {
    pub format: ImageFormatChoice,
    pub quality: u8,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    /// Optional crop region in normalized [0, 1] coordinates: (x, y, w, h).
    pub region: Option<(f64, f64, f64, f64)>,
    pub grid_overlay: bool,
    /// Only accept a frame decoded after this instant.
    pub min_timestamp: Option<Instant>,
    pub timeout: Duration,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            format: ImageFormatChoice::Jpeg,
            quality: 85,
            max_width: Some(1280),
            max_height: None,
            region: None,
            grid_overlay: false,
            min_timestamp: None,
            timeout: Duration::from_secs(8),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormatChoice {
    Jpeg,
    Png,
}

impl ImageFormatChoice {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "jpeg" | "jpg" => Ok(Self::Jpeg),
            "png" => Ok(Self::Png),
            other => bail!("不支持的截图格式 `{other}`，可选 jpeg 或 png"),
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }
}

pub struct EncodedSnapshot {
    pub mime_type: &'static str,
    pub base64_data: String,
    pub source_width: u32,
    pub source_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub crop_origin: (u32, u32),
    pub crop_size: (u32, u32),
    pub source: &'static str,
}

// ============================================================================
// GUI Viewer Zero-Overhead Snapshot Hub
// ============================================================================

struct PendingGuiRequest {
    min_timestamp: Option<Instant>,
    reply: oneshot::Sender<Result<CapturedFrame>>,
}

struct GuiHubState {
    /// Active viewer devices -> pending snapshot waiters.
    viewers: HashMap<String, Vec<PendingGuiRequest>>,
}

static GUI_HUB_PENDING: AtomicU64 = AtomicU64::new(0);

fn gui_hub() -> &'static Mutex<GuiHubState> {
    static HUB: OnceLock<Mutex<GuiHubState>> = OnceLock::new();
    HUB.get_or_init(|| {
        Mutex::new(GuiHubState {
            viewers: HashMap::new(),
        })
    })
}

/// Fast-path atomic check called per rendered frame inside the GUI viewer.
/// Costs a single relaxed/acquire atomic load when no MCP snapshot is pending.
#[inline]
pub fn has_pending_gui_snapshot() -> bool {
    GUI_HUB_PENDING.load(Ordering::Acquire) > 0
}

pub fn register_gui_viewer(device_id: &str) {
    let mut hub = gui_hub().lock().unwrap_or_else(|e| e.into_inner());
    hub.viewers.entry(device_id.to_owned()).or_default();
}

pub fn unregister_gui_viewer(device_id: &str) {
    let mut hub = gui_hub().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(waiters) = hub.viewers.remove(device_id) {
        let count = waiters.len() as u64;
        GUI_HUB_PENDING.fetch_sub(count, Ordering::AcqRel);
        for waiter in waiters {
            let _ = waiter.reply.send(Err(anyhow!("GUI 观看窗口已关闭")));
        }
    }
}

pub fn is_gui_viewer_registered(device_id: &str) -> bool {
    gui_hub()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .viewers
        .contains_key(device_id)
}

/// Called from the GUI viewer pipeline ONLY when `has_pending_gui_snapshot()` is true.
pub(crate) fn maybe_fulfill_gui_snapshot(
    device_id: &str,
    width: u32,
    height: u32,
    surface: &RenderSurface,
    color: RenderColor,
) {
    if !has_pending_gui_snapshot() {
        return;
    }
    let now = Instant::now();
    let waiters: Vec<PendingGuiRequest> = {
        let mut hub = gui_hub().lock().unwrap_or_else(|e| e.into_inner());
        let Some(list) = hub.viewers.get_mut(device_id) else {
            return;
        };
        if list.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        let mut remaining = Vec::new();
        for req in list.drain(..) {
            if req.min_timestamp.is_none_or(|min| now >= min) {
                ready.push(req);
            } else {
                remaining.push(req);
            }
        }
        *list = remaining;
        if ready.is_empty() {
            return;
        }
        GUI_HUB_PENDING.fetch_sub(ready.len() as u64, Ordering::AcqRel);
        ready
    };

    let result = render_surface_to_rgba8(surface, width, height, color).map(|rgba| CapturedFrame {
        width,
        height,
        rgba,
        captured_at: now,
        source: "gui_viewer",
    });

    for req in waiters {
        let _ = req.reply.send(match &result {
            Ok(frame) => Ok(frame.clone()),
            Err(err) => Err(anyhow!("{err:#}")),
        });
    }
}

/// Request a live frame from an already-open GUI viewer window for `device_id`.
pub async fn capture_from_gui_viewer(
    device_id: &str,
    min_timestamp: Option<Instant>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Option<CapturedFrame>> {
    let rx = {
        let mut hub = gui_hub().lock().unwrap_or_else(|e| e.into_inner());
        let Some(list) = hub.viewers.get_mut(device_id) else {
            return Ok(None);
        };
        let (tx, rx) = oneshot::channel();
        list.push(PendingGuiRequest {
            min_timestamp,
            reply: tx,
        });
        GUI_HUB_PENDING.fetch_add(1, Ordering::AcqRel);
        rx
    };

    let res = tokio::select! {
        _ = cancel.cancelled() => Err(anyhow!("截屏已取消")),
        out = tokio::time::timeout(timeout, rx) => match out {
            Ok(Ok(frame_res)) => frame_res,
            Ok(Err(_)) => Err(anyhow!("GUI 观看窗口截屏通道已关闭")),
            Err(_) => Err(anyhow!("等待 GUI 观看窗口出帧超时（远端画面可能静止，请重试或请求关键帧）")),
        }
    };

    // Clean up any dangling waiter on timeout/cancel so atomic counter stays exact.
    if res.is_err() {
        let mut hub = gui_hub().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(list) = hub.viewers.get_mut(device_id) {
            let before = list.len();
            list.retain(|w| !w.reply.is_closed());
            let removed = (before - list.len()) as u64;
            if removed > 0 {
                GUI_HUB_PENDING.fetch_sub(removed, Ordering::AcqRel);
            }
        }
    }

    res.map(Some)
}

// ============================================================================
// Headless Video Decoder Tap (zero window / zero swapchain)
// ============================================================================

pub struct HeadlessVideoTap {
    latest: Arc<Mutex<Option<CapturedFrame>>>,
    capture_waiters: Arc<AtomicUsize>,
    frame_notify: Arc<tokio::sync::Notify>,
    request_keyframe_cb: Arc<dyn Fn() + Send + Sync>,
    stop: CancellationToken,
    thread: Option<std::thread::JoinHandle<()>>,
    sink: VideoFrameSink,
}

struct CaptureWaiterGuard<'a>(&'a AtomicUsize);

impl Drop for CaptureWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl HeadlessVideoTap {
    pub fn start(
        codec: VideoCodec,
        request_keyframe_cb: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<EncodedVideoFrame>();
        let latest: Arc<Mutex<Option<CapturedFrame>>> = Arc::new(Mutex::new(None));
        let capture_waiters = Arc::new(AtomicUsize::new(0));
        let frame_notify = Arc::new(tokio::sync::Notify::new());
        let stop = CancellationToken::new();

        let worker_latest = Arc::clone(&latest);
        let worker_waiters = Arc::clone(&capture_waiters);
        let worker_notify = Arc::clone(&frame_notify);
        let worker_pli = Arc::clone(&request_keyframe_cb);
        let worker_stop = stop.clone();

        let thread = std::thread::Builder::new()
            .name("mcp-headless-decode".into())
            .spawn(move || {
                // Prefer software decoding for H.264/AV1 (zero GPU swapchain overhead,
                // instant CPU RGBA8 output); automatically falls back to offscreen D3D11
                // DXVA for H.265 or hardware-only bitstreams.
                let preference =
                    DecoderPreference::from_hardware(matches!(codec, VideoCodec::H265));
                let candidates = DecoderCandidate::preferred(codec, preference, None);
                let initial_decoder = candidates.into_iter().find_map(|cand| {
                    NativeVideoDecoder::open_candidate(
                        cand,
                        codec,
                        1920,
                        1080,
                        30,
                        bytes::Bytes::new(),
                        None,
                    )
                    .ok()
                });
                let Some(initial_decoder) = initial_decoder else {
                    tracing::warn!(
                        ?codec,
                        "mcp headless video tap could not open initial decoder"
                    );
                    return;
                };
                let mut pool = DecoderPool::new(
                    initial_decoder,
                    codec,
                    None,
                    1920,
                    1080,
                    30,
                    preference,
                    bytes::Bytes::new(),
                );
                worker_pli();
                let mut waiting_keyframe = true;
                let mut next_token: i64 = 1;

                while !worker_stop.is_cancelled() {
                    let frame = match frames_rx.try_recv() {
                        Ok(f) => f,
                        Err(mpsc::error::TryRecvError::Empty) => {
                            std::thread::park_timeout(Duration::from_millis(50));
                            continue;
                        }
                        Err(mpsc::error::TryRecvError::Disconnected) => break,
                    };
                    if worker_stop.is_cancelled() {
                        break;
                    }
                    if waiting_keyframe && !frame.keyframe {
                        frame
                            .completion
                            .complete(crate::media::decoder_result::VideoDecodeResult::Decoded);
                        continue;
                    }
                    let format = frame
                        .parameter_format
                        .or_else(|| parse_stream_format(frame.codec, &frame.data));
                    let transition = pool.prepare(
                        frame.codec,
                        format,
                        frame.keyframe,
                        if frame.keyframe {
                            frame.data.clone()
                        } else {
                            bytes::Bytes::new()
                        },
                    );
                    if transition.replaced {
                        waiting_keyframe = !frame.keyframe;
                    }
                    if matches!(
                        transition.result,
                        Some(crate::media::decoder_result::VideoDecodeResult::RequestKeyframe)
                    ) {
                        waiting_keyframe = true;
                        frame.completion.complete(
                            crate::media::decoder_result::VideoDecodeResult::RequestKeyframe,
                        );
                        worker_pli();
                        continue;
                    }
                    let Some(decoder) = pool.decoder() else {
                        frame.completion.complete(
                            crate::media::decoder_result::VideoDecodeResult::RequestKeyframe,
                        );
                        worker_pli();
                        continue;
                    };
                    let color = frame
                        .color_space
                        .map(|cs| cs.rendering())
                        .unwrap_or_default();
                    let keyframe = frame.keyframe;
                    let completion = frame.completion.clone();
                    let token = next_token;
                    next_token = next_token.wrapping_add(1);
                    let batch = decoder.push(frame, token);
                    if let Some(err) = batch.input_error {
                        tracing::debug!(%err, "mcp headless decode error; requesting keyframe");
                        let _ = pool.complete(
                            crate::media::decoder_result::VideoDecodeResult::RequestKeyframe,
                            keyframe,
                            format,
                        );
                        waiting_keyframe = true;
                        completion.complete(
                            crate::media::decoder_result::VideoDecodeResult::RequestKeyframe,
                        );
                        worker_pli();
                    } else {
                        waiting_keyframe = false;
                        let _ = pool.complete(
                            crate::media::decoder_result::VideoDecodeResult::Decoded,
                            keyframe,
                            format,
                        );
                        completion
                            .complete(crate::media::decoder_result::VideoDecodeResult::Decoded);
                        // Keep the decoder reference state warm on every frame, but only
                        // pay for GPU staging readback + YUV->RGBA8 conversion when a
                        // capture caller is actually waiting for a frame.
                        if worker_waiters.load(Ordering::Acquire) > 0
                            && let Some(decoded) = batch.frames.into_iter().last()
                            && let Ok(surface) =
                                decoded
                                    .surface
                                    .prepare(decoded.width, decoded.height, color)
                            && let Ok(rgba) = render_surface_to_rgba8(
                                &surface,
                                decoded.width,
                                decoded.height,
                                color,
                            )
                        {
                            *worker_latest.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(CapturedFrame {
                                    width: decoded.width,
                                    height: decoded.height,
                                    rgba,
                                    captured_at: Instant::now(),
                                    source: "headless_tap",
                                });
                            worker_notify.notify_waiters();
                        }
                    }
                }
            })
            .context("启动 MCP 无头视频解码线程失败")?;

        let sink = VideoFrameSink::Unbounded {
            sender: frames_tx,
            wake: thread.thread().clone(),
        };

        Ok(Self {
            latest,
            capture_waiters,
            frame_notify,
            request_keyframe_cb,
            stop,
            thread: Some(thread),
            sink,
        })
    }

    pub(crate) fn video_sink(&self) -> VideoFrameSink {
        self.sink.clone()
    }

    pub fn request_keyframe(&self) {
        (self.request_keyframe_cb)();
    }

    pub async fn capture_frame(
        &self,
        min_timestamp: Option<Instant>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<CapturedFrame> {
        let now = Instant::now();
        // Reuse a freshly materialized frame if it already satisfies min_timestamp
        // (and for unconstrained captures, was materialized within the last 100 ms).
        let required_since = min_timestamp.unwrap_or_else(|| now - Duration::from_millis(100));
        let check = || {
            let guard = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .filter(|f| f.captured_at >= required_since)
                .cloned()
        };

        if let Some(frame) = check() {
            return Ok(frame);
        }

        self.capture_waiters.fetch_add(1, Ordering::AcqRel);
        let _waiter_guard = CaptureWaiterGuard(&self.capture_waiters);

        // Actively request a fresh IDR frame when the caller needs a post-action frame
        // or when no frame arrives promptly (e.g., static desktop).
        let mut requested_pli = false;
        if min_timestamp.is_some()
            || self
                .latest
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
        {
            self.request_keyframe();
            requested_pli = true;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let pli_deadline = tokio::time::Instant::now() + Duration::from_millis(80);

        loop {
            let notified = self.frame_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(frame) = check() {
                return Ok(frame);
            }
            tokio::select! {
                _ = cancel.cancelled() => bail!("截屏已取消"),
                _ = tokio::time::sleep_until(pli_deadline), if !requested_pli => {
                    self.request_keyframe();
                    requested_pli = true;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    // If we have *any* frame at all (e.g. completely static desktop),
                    // return the latest known frame rather than hard-failing.
                    if let Some(fallback) = self.latest.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                        return Ok(fallback);
                    }
                    bail!("等待远端视频首帧超时（{:.1}s）", timeout.as_secs_f64());
                }
                _ = notified => {}
            }
        }
    }

    pub fn stop(mut self) {
        self.stop.cancel();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for HeadlessVideoTap {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

// ============================================================================
// Surface -> RGBA8 conversion (CPU + offscreen D3D11 staging readback)
// ============================================================================

pub(crate) fn render_surface_to_rgba8(
    surface: &RenderSurface,
    width: u32,
    height: u32,
    color: RenderColor,
) -> Result<Vec<u8>> {
    match surface {
        RenderSurface::CpuRgba8(pixels) => {
            let bytes: &[u8] = bytemuck::cast_slice(pixels);
            let expected = (width as usize) * (height as usize) * 4;
            ensure!(
                bytes.len() >= expected,
                "CPU RGBA 帧大小不足：{} < {}",
                bytes.len(),
                expected
            );
            Ok(bytes[..expected].to_vec())
        }
        #[cfg(not(windows))]
        RenderSurface::CpuNv12 {
            data,
            color: nv12_color,
        } => {
            let w = width as usize;
            let h = height as usize;
            let y_len = w * h;
            let uv_len = w * h.div_ceil(2);
            ensure!(
                data.len() >= y_len + uv_len,
                "CPU NV12 帧大小不足：{} < {}",
                data.len(),
                y_len + uv_len
            );
            let y_plane = &data[..y_len];
            let uv_plane = &data[y_len..y_len + uv_len];
            let mut out = vec![0u8; w * h * 4];
            let coeff = YuvToRgbCoeff::new(nv12_color.full_range, nv12_color.matrix);
            for y in 0..h {
                let y_row = &y_plane[y * w..];
                let uv_row = &uv_plane[(y / 2) * w..];
                let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    let uv_idx = (x & !1).min(w.saturating_sub(2));
                    let u = uv_row[uv_idx] as i32 - 128;
                    let v = uv_row[uv_idx + 1] as i32 - 128;
                    let [r, g, b] = coeff.convert(y_row[x] as i32, u, v);
                    let off = x * 4;
                    dst_row[off] = r;
                    dst_row[off + 1] = g;
                    dst_row[off + 2] = b;
                    dst_row[off + 3] = 255;
                }
            }
            Ok(out)
        }
        #[cfg(not(windows))]
        RenderSurface::Dmabuf { .. } => {
            bail!("Linux DMA-BUF 硬件解码帧暂不支持直接 MCP 读回，请使用无头模式或软件解码")
        }
        RenderSurface::D3D11(d3d) => readback_d3d11_surface_rgba8(d3d, width, height, color),
    }
}

#[cfg(not(windows))]
fn readback_d3d11_surface_rgba8(
    surface: &D3D11Surface,
    _width: u32,
    _height: u32,
    _color: RenderColor,
) -> Result<Vec<u8>> {
    match *surface {}
}

#[cfg(windows)]
fn readback_d3d11_surface_rgba8(
    surface: &D3D11Surface,
    width: u32,
    height: u32,
    color: RenderColor,
) -> Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    let device = surface.device();
    let context = surface.context();
    let src_tex = surface.texture();
    let (coded_w, coded_h) = surface.coded_size();
    let (orig_x, orig_y) = surface.visible_origin();
    let format = surface.format();

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: coded_w,
        Height: coded_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .context("创建 D3D11 读回 staging 纹理失败")?;
    }
    let staging = staging.context("staging 纹理为空")?;

    let sync = crate::platform::surface::acquire_owned_texture_sync(src_tex, 250)?;
    unsafe {
        context.CopySubresourceRegion(&staging, 0, 0, 0, 0, src_tex, surface.subresource(), None);
        if let Some(mutex) = sync {
            let _ = mutex.ReleaseSync(0);
        }
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context("映射 D3D11 staging 纹理失败")?;
    }
    let pitch = mapped.RowPitch as usize;
    let ptr = mapped.pData as *const u8;

    let converted = (|| -> Result<Vec<u8>> {
        let w = width as usize;
        let h = height as usize;
        let ox = orig_x as usize;
        let oy = orig_y as usize;
        ensure!(
            ox + w <= coded_w as usize && oy + h <= coded_h as usize,
            "纹理裁剪区域越界"
        );

        match format {
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8X8_UNORM => {
                let mut out = vec![0u8; w * h * 4];
                for y in 0..h {
                    let row = unsafe {
                        std::slice::from_raw_parts(ptr.add((oy + y) * pitch + ox * 4), w * 4)
                    };
                    let dst = &mut out[y * w * 4..(y + 1) * w * 4];
                    for x in 0..w {
                        dst[x * 4] = row[x * 4 + 2];
                        dst[x * 4 + 1] = row[x * 4 + 1];
                        dst[x * 4 + 2] = row[x * 4];
                        dst[x * 4 + 3] = 255;
                    }
                }
                Ok(out)
            }
            DXGI_FORMAT_R8G8B8A8_UNORM => {
                let mut out = vec![0u8; w * h * 4];
                for y in 0..h {
                    let row = unsafe {
                        std::slice::from_raw_parts(ptr.add((oy + y) * pitch + ox * 4), w * 4)
                    };
                    out[y * w * 4..(y + 1) * w * 4].copy_from_slice(row);
                }
                Ok(out)
            }
            DXGI_FORMAT_NV12 => {
                let total_y_bytes = pitch * coded_h as usize;
                let y_plane = unsafe { std::slice::from_raw_parts(ptr, total_y_bytes) };
                let uv_plane = unsafe {
                    std::slice::from_raw_parts(
                        ptr.add(total_y_bytes),
                        pitch * (coded_h as usize / 2),
                    )
                };
                let mut out = vec![0u8; w * h * 4];
                let coeff = YuvToRgbCoeff::new(color.full_range, color.matrix);
                for y in 0..h {
                    let sy = oy + y;
                    let y_row = &y_plane[sy * pitch..];
                    let uv_row = &uv_plane[(sy / 2) * pitch..];
                    let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
                    let mut x = 0usize;
                    // Fast pair path when ox is even (standard 4:2:0 aligned origin).
                    if ox.is_multiple_of(2) {
                        while x + 1 < w {
                            let sx = ox + x;
                            let u = uv_row[sx] as i32 - 128;
                            let v = uv_row[sx + 1] as i32 - 128;
                            let cr = coeff.crv * v;
                            let cg = coeff.cgu * u + coeff.cgv * v;
                            let cb = coeff.cbu * u;
                            let [r0, g0, b0] = coeff.apply_y(y_row[sx] as i32, cr, cg, cb);
                            let [r1, g1, b1] = coeff.apply_y(y_row[sx + 1] as i32, cr, cg, cb);
                            let off = x * 4;
                            dst_row[off] = r0;
                            dst_row[off + 1] = g0;
                            dst_row[off + 2] = b0;
                            dst_row[off + 3] = 255;
                            dst_row[off + 4] = r1;
                            dst_row[off + 5] = g1;
                            dst_row[off + 6] = b1;
                            dst_row[off + 7] = 255;
                            x += 2;
                        }
                    }
                    while x < w {
                        let sx = ox + x;
                        let uv_idx = sx & !1;
                        let u = uv_row[uv_idx] as i32 - 128;
                        let v = uv_row[uv_idx + 1] as i32 - 128;
                        let [r, g, b] = coeff.convert(y_row[sx] as i32, u, v);
                        let off = x * 4;
                        dst_row[off] = r;
                        dst_row[off + 1] = g;
                        dst_row[off + 2] = b;
                        dst_row[off + 3] = 255;
                        x += 1;
                    }
                }
                Ok(out)
            }
            DXGI_FORMAT_P010 => {
                let total_y_bytes = pitch * coded_h as usize;
                let y_plane = unsafe { std::slice::from_raw_parts(ptr, total_y_bytes) };
                let uv_plane = unsafe {
                    std::slice::from_raw_parts(
                        ptr.add(total_y_bytes),
                        pitch * (coded_h as usize / 2),
                    )
                };
                let mut out = vec![0u8; w * h * 4];
                let coeff = YuvToRgbCoeff::new(color.full_range, color.matrix);
                for y in 0..h {
                    let sy = oy + y;
                    let y_row = &y_plane[sy * pitch..];
                    let uv_row = &uv_plane[(sy / 2) * pitch..];
                    let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
                    for x in 0..w {
                        let sx = ox + x;
                        let y16 = u16::from_le_bytes([y_row[sx * 2], y_row[sx * 2 + 1]]);
                        let uv_off = (sx & !1) * 2;
                        let u16v = u16::from_le_bytes([uv_row[uv_off], uv_row[uv_off + 1]]);
                        let v16v = u16::from_le_bytes([uv_row[uv_off + 2], uv_row[uv_off + 3]]);
                        // P010 stores 10-bit values in MSB; shift right by 8 to 8-bit domain.
                        let [r, g, b] = coeff.convert(
                            (y16 >> 8) as i32,
                            (u16v >> 8) as i32 - 128,
                            (v16v >> 8) as i32 - 128,
                        );
                        let off = x * 4;
                        dst_row[off] = r;
                        dst_row[off + 1] = g;
                        dst_row[off + 2] = b;
                        dst_row[off + 3] = 255;
                    }
                }
                Ok(out)
            }
            other => bail!("暂不支持直接读回 DXGI 格式 {:?}", other),
        }
    })();

    unsafe {
        context.Unmap(&staging, 0);
    }
    converted
}

#[derive(Clone, Copy)]
struct YuvToRgbCoeff {
    y_off: i32,
    cy: i32,
    crv: i32,
    cgu: i32,
    cgv: i32,
    cbu: i32,
}

impl YuvToRgbCoeff {
    fn new(full_range: bool, matrix: ColorMatrix) -> Self {
        let (kr, kb) = match matrix {
            ColorMatrix::Bt601 => (0.299_f64, 0.114_f64),
            ColorMatrix::Bt2020 => (0.2627_f64, 0.0593_f64),
            ColorMatrix::Bt709 => (0.2126_f64, 0.0722_f64),
        };
        let kg = 1.0 - kr - kb;
        let (y_off, y_scale, uv_scale) = if full_range {
            (0, 1.0, 1.0)
        } else {
            (16, 255.0 / 219.0, 255.0 / 224.0)
        };
        const SHIFT: f64 = 1024.0;
        let rv = (2.0 - 2.0 * kr) * uv_scale;
        let bu = (2.0 - 2.0 * kb) * uv_scale;
        let gu = -(kb * bu) / kg;
        let gv = -(kr * rv) / kg;
        Self {
            y_off,
            cy: (y_scale * SHIFT).round() as i32,
            crv: (rv * SHIFT).round() as i32,
            cgu: (gu * SHIFT).round() as i32,
            cgv: (gv * SHIFT).round() as i32,
            cbu: (bu * SHIFT).round() as i32,
        }
    }

    #[inline(always)]
    fn apply_y(self, y: i32, cr: i32, cg: i32, cb: i32) -> [u8; 3] {
        let y_term = ((y - self.y_off).max(0)) * self.cy + 512;
        [
            ((y_term + cr) >> 10).clamp(0, 255) as u8,
            ((y_term + cg) >> 10).clamp(0, 255) as u8,
            ((y_term + cb) >> 10).clamp(0, 255) as u8,
        ]
    }

    #[inline(always)]
    fn convert(self, y: i32, u_centered: i32, v_centered: i32) -> [u8; 3] {
        self.apply_y(
            y,
            self.crv * v_centered,
            self.cgu * u_centered + self.cgv * v_centered,
            self.cbu * u_centered,
        )
    }
}

// ============================================================================
// Image Encoding, Cropping, Scaling, Grid Overlay & Frame Diff
// ============================================================================

pub fn encode_captured_frame(
    frame: &CapturedFrame,
    options: &CaptureOptions,
) -> Result<EncodedSnapshot> {
    let view =
        ImageBuffer::<Rgba<u8>, &[u8]>::from_raw(frame.width, frame.height, frame.rgba.as_slice())
            .context("构造 RGBA 图像缓冲失败")?;

    let (crop_x, crop_y, crop_w, crop_h) = if let Some((rx, ry, rw, rh)) = options.region {
        let x = ((rx.clamp(0.0, 1.0)) * frame.width as f64).floor() as u32;
        let y = ((ry.clamp(0.0, 1.0)) * frame.height as f64).floor() as u32;
        let w = ((rw.clamp(0.0, 1.0)) * frame.width as f64).ceil().max(1.0) as u32;
        let h = ((rh.clamp(0.0, 1.0)) * frame.height as f64).ceil().max(1.0) as u32;
        let x = x.min(frame.width.saturating_sub(1));
        let y = y.min(frame.height.saturating_sub(1));
        let w = w.min(frame.width - x).max(1);
        let h = h.min(frame.height - y).max(1);
        (x, y, w, h)
    } else {
        (0, 0, frame.width, frame.height)
    };

    let cropped = !(crop_x == 0 && crop_y == 0 && crop_w == frame.width && crop_h == frame.height);
    let mut scale = 1.0_f64;
    if let Some(mw) = options.max_width
        && mw > 0
        && crop_w > mw
    {
        scale = scale.min(mw as f64 / crop_w as f64);
    }
    if let Some(mh) = options.max_height
        && mh > 0
        && crop_h > mh
    {
        scale = scale.min(mh as f64 / crop_h as f64);
    }

    // Avoid cloning the full 2K/4K RGBA buffer when we can resize/crop directly
    // from the borrowed view or encode it as-is.
    let owned_working: Option<RgbaImage> = if scale < 1.0 {
        let nw = ((crop_w as f64 * scale).round() as u32).max(1);
        let nh = ((crop_h as f64 * scale).round() as u32).max(1);
        let mut resized = if cropped {
            let sub = image::imageops::crop_imm(&view, crop_x, crop_y, crop_w, crop_h);
            image::imageops::resize(&*sub, nw, nh, image::imageops::FilterType::Triangle)
        } else {
            image::imageops::resize(&view, nw, nh, image::imageops::FilterType::Triangle)
        };
        if options.grid_overlay {
            draw_normalized_grid(&mut resized);
        }
        Some(resized)
    } else if cropped || options.grid_overlay {
        let mut img = if cropped {
            let src_stride = (frame.width as usize) * 4;
            let dst_stride = (crop_w as usize) * 4;
            let x_off = (crop_x as usize) * 4;
            let mut buf = vec![0u8; dst_stride * (crop_h as usize)];
            for row in 0..(crop_h as usize) {
                let s0 = (crop_y as usize + row) * src_stride + x_off;
                buf[row * dst_stride..(row + 1) * dst_stride]
                    .copy_from_slice(&frame.rgba[s0..s0 + dst_stride]);
            }
            ImageBuffer::from_raw(crop_w, crop_h, buf).context("构造裁剪 RGBA 缓冲失败")?
        } else {
            ImageBuffer::from_raw(frame.width, frame.height, frame.rgba.clone())
                .context("构造 RGBA 图像缓冲失败")?
        };
        if options.grid_overlay {
            draw_normalized_grid(&mut img);
        }
        Some(img)
    } else {
        None
    };

    let (raw_rgba, out_w, out_h): (&[u8], u32, u32) = match owned_working.as_ref() {
        Some(img) => (img.as_raw().as_slice(), img.width(), img.height()),
        None => (frame.rgba.as_slice(), frame.width, frame.height),
    };

    let encoded = match options.format {
        ImageFormatChoice::Png => crate::platform::image_codec::encode_png(raw_rgba, out_w, out_h)
            .context("编码 PNG 截图失败")?,
        ImageFormatChoice::Jpeg => {
            crate::platform::image_codec::encode_jpeg(raw_rgba, out_w, out_h, options.quality)
                .context("编码 JPEG 截图失败")?
        }
    };

    Ok(EncodedSnapshot {
        mime_type: options.format.mime_type(),
        base64_data: base64::engine::general_purpose::STANDARD.encode(&encoded),
        source_width: frame.width,
        source_height: frame.height,
        output_width: out_w,
        output_height: out_h,
        crop_origin: (crop_x, crop_y),
        crop_size: (crop_w, crop_h),
        source: frame.source,
    })
}

/// Draws a crisp 10x10 normalized coordinate grid (0.1 .. 0.9) to aid VLM pointing accuracy.
fn draw_normalized_grid(img: &mut RgbaImage) {
    let (w, h) = (img.width(), img.height());
    if w < 40 || h < 40 {
        return;
    }
    let blend = |p: &mut Rgba<u8>, color: [u8; 3], alpha: f32| {
        for i in 0..3 {
            p[i] = ((p[i] as f32) * (1.0 - alpha) + (color[i] as f32) * alpha) as u8;
        }
    };
    for i in 1..10 {
        let gx = (w * i / 10).min(w - 1);
        let gy = (h * i / 10).min(h - 1);
        let major = i == 5;
        let color = if major { [255, 80, 80] } else { [0, 210, 255] };
        let alpha = if major { 0.55 } else { 0.35 };
        for y in 0..h {
            blend(img.get_pixel_mut(gx, y), color, alpha);
        }
        for x in 0..w {
            blend(img.get_pixel_mut(x, gy), color, alpha);
        }
        // Small high-contrast tick notches on top/left edges for easy reading
        for d in 0..6 {
            if d < h {
                *img.get_pixel_mut(gx, d) = Rgba([255, 255, 0, 255]);
            }
            if d < w {
                *img.get_pixel_mut(d, gy) = Rgba([255, 255, 0, 255]);
            }
        }
    }
}

/// Mean absolute pixel difference (0.0..=1.0) sampled on a coarse stride for `screen_wait_change`.
pub fn frame_diff_ratio(
    a: &CapturedFrame,
    b: &CapturedFrame,
    region: Option<(f64, f64, f64, f64)>,
) -> f64 {
    if a.width != b.width || a.height != b.height || a.rgba.len() != b.rgba.len() {
        return 1.0;
    }
    let (w, h) = (a.width as usize, a.height as usize);
    if w == 0 || h == 0 {
        return 0.0;
    }
    let (x0, y0, x1, y1) = if let Some((rx, ry, rw, rh)) = region {
        let x0 = ((rx.clamp(0.0, 1.0)) * w as f64) as usize;
        let y0 = ((ry.clamp(0.0, 1.0)) * h as f64) as usize;
        let x1 = (((rx + rw).clamp(0.0, 1.0)) * w as f64).ceil() as usize;
        let y1 = (((ry + rh).clamp(0.0, 1.0)) * h as f64).ceil() as usize;
        (
            x0.min(w - 1),
            y0.min(h - 1),
            x1.clamp(x0 + 1, w),
            y1.clamp(y0 + 1, h),
        )
    } else {
        (0, 0, w, h)
    };
    let stride_x = ((x1 - x0) / 160).max(1);
    let stride_y = ((y1 - y0) / 90).max(1);
    let mut sum: u64 = 0;
    let mut samples: u64 = 0;
    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            let idx = (y * w + x) * 4;
            let dr = a.rgba[idx].abs_diff(b.rgba[idx]) as u64;
            let dg = a.rgba[idx + 1].abs_diff(b.rgba[idx + 1]) as u64;
            let db = a.rgba[idx + 2].abs_diff(b.rgba[idx + 2]) as u64;
            sum += dr + dg + db;
            samples += 3;
            x += stride_x;
        }
        y += stride_y;
    }
    if samples == 0 {
        0.0
    } else {
        sum as f64 / (samples as f64 * 255.0)
    }
}
