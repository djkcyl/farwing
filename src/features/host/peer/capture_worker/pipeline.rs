//! 把 GPU 纹理交付和 NVENC 放到独立线程，采集线程只负责等帧和共享纹理复制。
//! 只有“NVENC 在独立 D3D11 设备上”这条路径才启用；其它后端保持原来的
//! 串行路径，避免把未经验证的设备共享语义扩散到所有编码器。
use crate::features::host::format::{Color, Format, Rate};
use crate::features::host::{capture, encoder};
use anyhow::Result;
use std::sync::{Arc, atomic::AtomicBool};
#[cfg(windows)]
use std::sync::{
    Mutex,
    atomic::{AtomicU32, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Stats {
    pub encoded: u64,
    pub encoded_bytes: u64,
    pub keyframes: u64,
    pub forced_keyframes: u64,
    pub unrequested_keyframes: u64,
    pub unknown_keyframes: u64,
    pub keyframe_bytes: u64,
    pub encode_count: u64,
    pub encode_total: Duration,
    pub encode_max: Duration,
    pub send_drops: u64,
    pub busy: u64,
    pub coalesced: u64,
}

#[cfg(windows)]
mod real {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
    use std::thread::JoinHandle;
    use windows::Win32::Graphics::Direct3D11::ID3D11Device;

    // Number of follow-up P-frames allowed on a static desktop after an IDR
    // so high-QP low-delay keyframes (startup, PLI, format switch) refine to
    // crisp text without keeping static desktops running at 30 fps forever.
    const POST_IDR_REFINEMENT_FRAMES: u32 = 5;

    struct Shared {
        // The last desktop revision admitted to this encoder. Zero requests the latest
        // snapshot again. An older failed job must not invalidate a newer submission.
        submitted: AtomicU64,
        refine_pending: AtomicU32,
        encoded: AtomicU64,
        encoded_bytes: AtomicU64,
        keyframes: AtomicU64,
        forced_keyframes: AtomicU64,
        unrequested_keyframes: AtomicU64,
        unknown_keyframes: AtomicU64,
        keyframe_bytes: AtomicU64,
        encode_count: AtomicU64,
        encode_ns: AtomicU64,
        encode_max_ns: AtomicU64,
        send_drops: AtomicU64,
        busy: AtomicU64,
        coalesced: AtomicU64,
    }
    impl Shared {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                submitted: AtomicU64::new(0),
                refine_pending: AtomicU32::new(0),
                encoded: AtomicU64::new(0),
                encoded_bytes: AtomicU64::new(0),
                keyframes: AtomicU64::new(0),
                forced_keyframes: AtomicU64::new(0),
                unrequested_keyframes: AtomicU64::new(0),
                unknown_keyframes: AtomicU64::new(0),
                keyframe_bytes: AtomicU64::new(0),
                encode_count: AtomicU64::new(0),
                encode_ns: AtomicU64::new(0),
                encode_max_ns: AtomicU64::new(0),
                send_drops: AtomicU64::new(0),
                busy: AtomicU64::new(0),
                coalesced: AtomicU64::new(0),
            })
        }
        fn retry(&self, revision: u64) {
            let _ =
                self.submitted
                    .compare_exchange(revision, 0, Ordering::AcqRel, Ordering::Acquire);
        }
    }

    struct Ready {
        maximum_size: (u32, u32),
        implementation: i32,
    }

    struct Job {
        capture: capture::RawCapture,
        rate: Rate,
    }

    pub(crate) struct Pipeline {
        ring: crate::platform::transfer::pipeline::Sender,
        output: tokio::sync::mpsc::Sender<encoder::Encoded>,
        keyframe: Arc<AtomicBool>,
        tx: Option<SyncSender<Job>>,
        thread: Option<JoinHandle<()>>,
        stats: Arc<Shared>,
        error: Arc<Mutex<Option<String>>>,
        blacklist_candidate: Arc<AtomicBool>,
        reconfigure_required: Arc<AtomicBool>,
        maximum_size: (u32, u32),
        implementation: i32,
    }

    impl Pipeline {
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn new(
            source: &ID3D11Device,
            destination: ID3D11Device,
            desc: (u32, u32, u32),
            size: (u32, u32),
            format: Format,
            rate: Rate,
            color: Color,
            av1_visible_size: bool,
            sender: tokio::sync::mpsc::Sender<encoder::Encoded>,
            keyframe: Arc<AtomicBool>,
            cancel: Arc<AtomicBool>,
            started: Instant,
        ) -> Result<Self> {
            let desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC {
                Width: desc.0,
                Height: desc.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(desc.2 as i32),
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let ring =
                crate::platform::transfer::pipeline::Sender::new(source, &destination, desc)?;
            let (tx, rx) = sync_channel(2);
            let (ready_tx, ready_rx) = sync_channel(1);
            let stats = Shared::new();
            let error = Arc::new(Mutex::new(None));
            let blacklist_candidate = Arc::new(AtomicBool::new(false));
            let reconfigure_required = Arc::new(AtomicBool::new(false));
            let thread_stats = stats.clone();
            let thread_error = error.clone();
            let thread_blacklist = blacklist_candidate.clone();
            let thread_reconfigure = reconfigure_required.clone();
            let output = sender.clone();
            let keyframe_request = keyframe.clone();
            let thread = std::thread::Builder::new()
                .name("host-encode".into())
                .spawn(move || {
                    let result = run(
                        destination,
                        rx,
                        ready_tx,
                        sender,
                        keyframe,
                        cancel,
                        started,
                        thread_stats.clone(),
                        thread_blacklist.clone(),
                        size,
                        format,
                        rate,
                        color,
                        av1_visible_size,
                    );
                    if let Err(error) = result {
                        thread_stats.submitted.store(0, Ordering::Release);
                        if error.is::<encoder::ReconfigureRequired>() {
                            thread_reconfigure.store(true, Ordering::Release);
                        } else if error.is::<encoder::SwitchCandidate>() {
                            thread_blacklist.store(true, Ordering::Release);
                        }
                        tracing::warn!(%error, "host encode pipeline thread stopped");
                        let mut slot = thread_error
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner());
                        if slot.is_none() {
                            *slot = Some(format!("{error:#}"));
                        }
                    }
                })?;
            match ready_rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Ok(ready)) => Ok(Self {
                    ring,
                    output,
                    keyframe: keyframe_request,
                    tx: Some(tx),
                    thread: Some(thread),
                    stats,
                    error,
                    blacklist_candidate,
                    reconfigure_required,
                    maximum_size: ready.maximum_size,
                    implementation: ready.implementation,
                }),
                Ok(Err(error)) => {
                    drop(tx);
                    let _ = thread.join();
                    anyhow::bail!(error);
                }
                Err(_) => {
                    // 超时时编码线程可能还在初始化。必须先把任务通道的发送端
                    // 丢掉，否则它初始化成功后会在 `rx.recv()` 上等任务，而这里
                    // 正等着它退出——采集线程会永久卡在 join 上。
                    drop(tx);
                    let _ = thread.join();
                    anyhow::bail!("编码线程未能启动");
                }
            }
        }

        pub(crate) fn needs_refinement(&self) -> bool {
            self.stats.refine_pending.load(Ordering::Acquire) > 0
        }

        #[allow(clippy::too_many_arguments)]
        pub(crate) fn next_raw(
            &mut self,
            desktop: &mut capture::Desktop,
            timeout: u32,
            pending_revision: Option<u64>,
            quality: i32,
            cursor_capture: bool,
            refine_due: bool,
            hdr: bool,
            maximum: (u32, u32),
            mask_policy: Option<&crate::features::host::assist::WindowProtection>,
        ) -> Result<Option<capture::RawCapture>> {
            anyhow::ensure!(!self.output.is_closed(), "画面发送队列已关闭");
            let submitted = (self.output.capacity() > 0).then(|| {
                if let Some(revision) = pending_revision {
                    revision
                } else if self.keyframe.load(Ordering::Acquire) || refine_due {
                    0
                } else {
                    self.stats.submitted.load(Ordering::Acquire)
                }
            });
            desktop.next_raw(
                timeout,
                crate::platform::windows::preprocess::Request {
                    quality,
                    hdr,
                    maximum,
                },
                cursor_capture,
                submitted,
                &mut self.ring,
                mask_policy,
            )
        }

        pub(crate) fn submit_raw(
            &mut self,
            capture: capture::RawCapture,
            rate: Rate,
        ) -> Result<bool> {
            let revision = capture.revision;
            self.stats.submitted.store(revision, Ordering::Release);
            let job = Job { capture, rate };
            match self.tx.as_ref().expect("tx until drop").try_send(job) {
                Ok(()) => Ok(true),
                Err(std::sync::mpsc::TrySendError::Full(job)) => {
                    self.stats.retry(job.capture.revision);
                    drop(job);
                    self.stats.busy.fetch_add(1, Ordering::Relaxed);
                    Ok(false)
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    anyhow::bail!("编码线程已退出")
                }
            }
        }

        pub(crate) fn stats(&mut self) -> Stats {
            let ns = self.stats.encode_ns.swap(0, Ordering::AcqRel);
            let count = self.stats.encode_count.swap(0, Ordering::AcqRel);
            Stats {
                encoded: self.stats.encoded.swap(0, Ordering::AcqRel),
                encoded_bytes: self.stats.encoded_bytes.swap(0, Ordering::AcqRel),
                keyframes: self.stats.keyframes.swap(0, Ordering::AcqRel),
                forced_keyframes: self.stats.forced_keyframes.swap(0, Ordering::AcqRel),
                unrequested_keyframes: self.stats.unrequested_keyframes.swap(0, Ordering::AcqRel),
                unknown_keyframes: self.stats.unknown_keyframes.swap(0, Ordering::AcqRel),
                keyframe_bytes: self.stats.keyframe_bytes.swap(0, Ordering::AcqRel),
                encode_count: count,
                encode_total: Duration::from_nanos(ns),
                encode_max: Duration::from_nanos(
                    self.stats.encode_max_ns.swap(0, Ordering::AcqRel),
                ),
                send_drops: self.stats.send_drops.swap(0, Ordering::AcqRel),
                busy: self.stats.busy.swap(0, Ordering::AcqRel),
                coalesced: self.stats.coalesced.swap(0, Ordering::AcqRel),
            }
        }

        /// Join the encode thread before reading exit status so `error`,
        /// `should_blacklist`, and `reconfigure_required` never race `rx` drop.
        pub(crate) fn finish(mut self) -> (Option<String>, bool, bool) {
            self.tx.take();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            let detail = self
                .error
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone();
            (
                detail,
                self.blacklist_candidate.load(Ordering::Acquire),
                self.reconfigure_required.load(Ordering::Acquire),
            )
        }

        pub(crate) fn maximum_size(&self) -> (u32, u32) {
            self.maximum_size
        }

        pub(crate) fn implementation(&self) -> i32 {
            self.implementation
        }
    }

    impl Drop for Pipeline {
        fn drop(&mut self) {
            self.tx.take();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        device: ID3D11Device,
        rx: Receiver<Job>,
        ready: SyncSender<Result<Ready, String>>,
        sender: tokio::sync::mpsc::Sender<encoder::Encoded>,
        keyframe: Arc<AtomicBool>,
        cancel: Arc<AtomicBool>,
        started: Instant,
        stats: Arc<Shared>,
        blacklist: Arc<AtomicBool>,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: Color,
        av1_visible_size: bool,
    ) -> Result<()> {
        let _encode_priority = match crate::platform::windows::mmcss::CapturePriority::enter() {
            Ok(priority) => Some(priority),
            Err(error) => {
                tracing::debug!(%error, "host encode MMCSS registration unavailable");
                None
            }
        };
        let mut encoder =
            // The pipeline is only built for NVENC (see `pipeline_target`).
            match encoder::Encoder::hardware_format(
                &device,
                crate::features::host::format::Backend::Nvidia,
                size,
                format,
                rate,
                color,
            ) {
                Ok(encoder) => encoder,
                Err(error) => {
                    let _ = ready.send(Err(format!("{error:#}")));
                    return Err(error);
                }
            };
        let _ = ready.send(Ok(Ready {
            maximum_size: encoder.maximum_size(),
            implementation: encoder.implementation(),
        }));
        tracing::info!(
            size = ?size,
            format = ?format,
            "host encode pipeline ready"
        );
        let context = unsafe { device.GetImmediateContext()? };
        let mut converter = crate::platform::windows::preprocess::Converter::new(&device)?;
        let mut cursor_cache = crate::platform::windows::cursor::OverlayCache::default();
        let mut metadata = BTreeMap::new();
        let mut consecutive_errors = 0u32;
        while let Ok(mut job) = rx.recv() {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            // 发送队列满时在编码前就把这一帧丢掉，而不是编完了再丢：编完再丢会
            // 丢掉下游正在引用的参考帧，而主控那边没有 RTP 丢包、不会请求关键帧。
            // 队列只有这个线程往里放，编码期间容量只增不减，所以放行后不会再满。
            anyhow::ensure!(!sender.is_closed(), "画面发送队列已关闭");
            if sender.capacity() == 0 {
                stats.send_drops.fetch_add(1, Ordering::Relaxed);
                stats.retry(job.capture.revision);
                continue;
            }
            // Only unencoded inputs may be superseded. Release old leases
            // before entering the encoder; never discard encoded references.
            for _ in 0..2 {
                let Ok(newest) = rx.try_recv() else {
                    break;
                };
                stats.coalesced.fetch_add(1, Ordering::Relaxed);
                job = newest;
            }
            if cancel.load(Ordering::Acquire) {
                break;
            }
            job.capture.lease.wait()?;
            let reconfigured = match encoder.configure_rate(job.rate, &cancel) {
                Ok(reconfigured) => reconfigured,
                Err(error) => {
                    keyframe.store(true, Ordering::Release);
                    stats.retry(job.capture.revision);
                    if error.is::<encoder::ReconfigureRequired>() {
                        // Clean encoder rebuild without blacklisting this HW candidate.
                        return Err(error);
                    }
                    consecutive_errors += 1;
                    if error.is::<encoder::SwitchCandidate>()
                        || consecutive_errors >= 10
                        || unsafe { device.GetDeviceRemovedReason() }.is_err()
                    {
                        blacklist.store(true, Ordering::Release);
                        return Err(error);
                    }
                    tracing::warn!(%error, consecutive = consecutive_errors, "host encode pipeline rate update failed; retrying next frame");
                    continue;
                }
            };
            if reconfigured {
                keyframe.store(true, Ordering::Release);
            }
            let force = keyframe.swap(false, Ordering::AcqRel);
            let mut desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
            unsafe {
                job.capture.lease.texture().GetDesc(&mut desc);
            }
            let pointer = cursor_cache.resolve(&device, job.capture.pointer.as_ref())?;
            let converted = converter.convert_borrowed(
                &device,
                &context,
                job.capture.lease.texture(),
                desc,
                job.capture.rotation,
                job.capture.white,
                job.capture.source_hdr,
                job.capture.request,
                pointer,
                job.capture.mask.as_ref(),
            )?;
            let timestamp_100ns =
                (job.capture.captured.duration_since(started).as_nanos() / 100) as i64;
            let encode_started = Instant::now();
            metadata.insert(
                timestamp_100ns,
                (
                    job.capture.captured,
                    encode_started,
                    job.capture.is_new,
                    job.capture.hdr_metadata,
                    force,
                ),
            );
            while metadata.len() > 2048 {
                metadata.pop_first();
            }
            let encoded = encoder.encode_cancellable(&converted, timestamp_100ns, force, &cancel);
            let elapsed = encode_started.elapsed();
            stats.encode_count.fetch_add(1, Ordering::Relaxed);
            stats
                .encode_ns
                .fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
            stats
                .encode_max_ns
                .fetch_max(elapsed.as_nanos() as u64, Ordering::Relaxed);
            let encoded = match encoded {
                Ok(encoded) => {
                    consecutive_errors = 0;
                    encoded
                }
                Err(error) => {
                    keyframe.store(true, Ordering::Release);
                    stats.retry(job.capture.revision);
                    consecutive_errors += 1;
                    if error.is::<encoder::SwitchCandidate>()
                        || consecutive_errors >= 10
                        || unsafe { device.GetDeviceRemovedReason() }.is_err()
                    {
                        blacklist.store(true, Ordering::Release);
                        return Err(error);
                    }
                    tracing::warn!(%error, consecutive = consecutive_errors, "host encode pipeline frame failed; retrying next frame");
                    continue;
                }
            };
            for output in &encoded {
                if !output.keyframe {
                    continue;
                }
                if let Some(actual) = crate::media::video_format::parse_stream_format(
                    output.format.codec.media(),
                    &output.data,
                ) {
                    if actual.chroma_format_idc != output.format.chroma
                        || actual.bit_depth_luma != output.format.depth
                        || actual.bit_depth_chroma != output.format.depth
                        || (actual.visible_width, actual.visible_height) != size
                    {
                        blacklist.store(true, Ordering::Release);
                        return Err(
                            encoder::SwitchCandidate("编码器实际输出偏离协商格式".into()).into(),
                        );
                    }
                    if output.format.codec == crate::features::host::format::Codec::Av1
                        && !av1_visible_size
                        && (actual.coded_width, actual.coded_height) != size
                    {
                        blacklist.store(true, Ordering::Release);
                        return Err(encoder::SwitchCandidate(format!(
                            "对端不支持裁剪 AV1 对齐补边（编码 {}×{}，画面 {}×{}）",
                            actual.coded_width, actual.coded_height, size.0, size.1
                        ))
                        .into());
                    }
                }
            }
            stats
                .encoded
                .fetch_add(encoded.len() as u64, Ordering::Relaxed);
            if !encoded
                .iter()
                .any(|frame| frame.timestamp_100ns == timestamp_100ns)
            {
                stats.retry(job.capture.revision);
            }
            if force && !encoded.iter().any(|frame| frame.keyframe) {
                keyframe.store(true, Ordering::Release);
            }
            let encode_finished = Instant::now();
            for mut frame in encoded {
                let input = metadata.remove(&frame.timestamp_100ns);
                let requested_keyframe = input.as_ref().map(|(_, _, _, _, force)| *force);
                stats
                    .encoded_bytes
                    .fetch_add(frame.data.len() as u64, Ordering::Relaxed);
                if frame.keyframe {
                    stats
                        .refine_pending
                        .store(POST_IDR_REFINEMENT_FRAMES, Ordering::Release);
                    stats.keyframes.fetch_add(1, Ordering::Relaxed);
                    stats
                        .keyframe_bytes
                        .fetch_add(frame.data.len() as u64, Ordering::Relaxed);
                    match requested_keyframe {
                        Some(true) => {
                            stats.forced_keyframes.fetch_add(1, Ordering::Relaxed);
                        }
                        Some(false) => {
                            stats.unrequested_keyframes.fetch_add(1, Ordering::Relaxed);
                        }
                        None => {
                            stats.unknown_keyframes.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    tracing::debug!(
                        bytes = frame.data.len(),
                        forced = requested_keyframe == Some(true),
                        request_known = requested_keyframe.is_some(),
                        target_bps = job.rate.target,
                        "host keyframe encoded"
                    );
                } else {
                    let _ = stats.refine_pending.try_update(
                        Ordering::AcqRel,
                        Ordering::Acquire,
                        |remaining| remaining.checked_sub(1),
                    );
                }
                if let Some((captured, input_started, is_new, hdr, _)) = input {
                    frame.is_new = is_new;
                    frame.color.hdr_metadata = if frame.color.transfer == 16 {
                        hdr
                    } else {
                        None
                    };
                    frame.timing = Some(encoder::FrameTiming {
                        captured,
                        encode_started: input_started,
                        encode_finished,
                    });
                }
                while metadata
                    .first_key_value()
                    .is_some_and(|(&timestamp, _)| timestamp < frame.timestamp_100ns)
                {
                    metadata.pop_first();
                }
                // 前面已经按 capacity 过了闸，这里不该再满；真满了就说明丢掉的是
                // 别人正在引用的帧，必须马上补关键帧。
                match sender.try_send(frame) {
                    Ok(()) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(frame)) => {
                        stats.send_drops.fetch_add(1, Ordering::Relaxed);
                        stats.retry(job.capture.revision);
                        keyframe.store(true, Ordering::Release);
                        drop(frame);
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        anyhow::bail!("画面发送队列已关闭");
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) use real::Pipeline;

/// Linux encodes every frame on the capture thread: there is no shared
/// texture ring to hand frames to an encode thread, so this pipeline cannot
/// exist. `capture::Desktop::raw_desc` is always `None` there, and the loop
/// never asks for one.
#[cfg(not(windows))]
pub(crate) enum Pipeline {}

#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
impl Pipeline {
    pub(crate) fn new(
        _source: &capture::Device,
        _destination: capture::Device,
        _desc: (u32, u32, u32),
        _size: (u32, u32),
        _format: Format,
        _rate: Rate,
        _color: Color,
        _av1_visible_size: bool,
        _sender: tokio::sync::mpsc::Sender<encoder::Encoded>,
        _keyframe: Arc<AtomicBool>,
        _cancel: Arc<AtomicBool>,
        _started: Instant,
    ) -> Result<Self> {
        anyhow::bail!("这个平台没有独立线程的编码流水线")
    }

    pub(crate) fn needs_refinement(&self) -> bool {
        match *self {}
    }

    pub(crate) fn next_raw(
        &mut self,
        _desktop: &mut capture::Desktop,
        _timeout: u32,
        _pending_revision: Option<u64>,
        _quality: i32,
        _cursor_capture: bool,
        _refine_due: bool,
        _hdr: bool,
        _maximum: (u32, u32),
        _mask_policy: Option<&crate::features::host::assist::WindowProtection>,
    ) -> Result<Option<capture::RawCapture>> {
        match *self {}
    }

    pub(crate) fn submit_raw(
        &mut self,
        _capture: capture::RawCapture,
        _rate: Rate,
    ) -> Result<bool> {
        match *self {}
    }

    pub(crate) fn stats(&mut self) -> Stats {
        match *self {}
    }

    pub(crate) fn error(&self) -> Option<String> {
        match *self {}
    }

    pub(crate) fn maximum_size(&self) -> (u32, u32) {
        match *self {}
    }

    pub(crate) fn implementation(&self) -> i32 {
        match *self {}
    }

    pub(crate) fn finish(self) -> (Option<String>, bool, bool) {
        match self {}
    }
}
