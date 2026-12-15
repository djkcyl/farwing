//! Render-thread ownership, commands, frame delivery and shutdown.
#[cfg(feature = "plugins")]
use super::plugin_video;
use super::renderer::D3D11Presenter;
use super::swapchain::is_device_lost;
use crate::application::viewer::{
    DecodedVideoFrame, NativeViewerSession, mutex_lock, take_next_frame,
};
use crate::diagnostics::performance::{PerformanceMonitor, RenderedFrameTiming};
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use winit::dpi::PhysicalSize;

pub(in crate::application::viewer) enum RenderCommand {
    DisplayAspect(Option<(u32, u32)>),
    /// Turn the picture (mirror, rotation) for display.
    Orientation(crate::media::geometry::Orientation),
    Resize(PhysicalSize<u32>),
    Occluded(bool),
    /// Redraw the current frame and return a copy of it.
    Snapshot(std_mpsc::Sender<Option<egui::ColorImage>>),
    Stop,
}

pub(in crate::application::viewer) struct RenderWorker {
    #[cfg(feature = "plugins")]
    pub(in crate::application::viewer) plugins: crate::plugins::Controller,
    pub(in crate::application::viewer) frame_wake: crate::application::viewer::FrameWake,
    pub(in crate::application::viewer) commands: std_mpsc::Sender<RenderCommand>,
    pub(in crate::application::viewer) wake: std::thread::Thread,
    pub(in crate::application::viewer) thread: Option<std::thread::JoinHandle<()>>,
    pub(in crate::application::viewer) current_video_size: Arc<Mutex<Option<(u32, u32)>>>,
    pub(in crate::application::viewer) first_presented: Arc<AtomicBool>,
}

// A software decoder keeps this device alive across tab switches. Flush
// after dropping the old views and swap chain, before reusing the HWND.
fn retire_presenter(slot: &mut Option<D3D11Presenter>) {
    if let Some(presenter) = slot.take() {
        let context = presenter.context.clone();
        drop(presenter);
        unsafe { context.Flush() };
    }
}

impl RenderWorker {
    pub(in crate::application::viewer) fn spawn(
        hwnd: isize,
        mut size: PhysicalSize<u32>,
        session: &NativeViewerSession,
        context: &egui::Context,
    ) -> Result<Self> {
        let started = Instant::now();
        let screen_id = session.screen_id();
        let stream_control = session.stream_control.clone();
        let initial_display_aspect = stream_control.display_aspect(session.track_index);
        #[cfg(feature = "plugins")]
        let plugins = crate::plugins::Controller::new(context.clone());
        #[cfg(feature = "plugins")]
        let plugin_state = plugins.shared.clone();
        let frame_queue = Arc::clone(&session.frame_queue);
        let performance = session.performance.clone();
        let worker_shutdown = Arc::clone(&session.shutdown);
        let (commands, command_receiver) = std_mpsc::channel();
        let current_video_size = Arc::new(Mutex::new(None));
        let worker_video_size = Arc::clone(&current_video_size);
        let first_presented = Arc::new(AtomicBool::new(false));
        let worker_first_presented = Arc::clone(&first_presented);
        let first_frame_repaint = context.clone();
        let presentation_writer = session.display.surface_writer.clone();
        let presentation_device = session.display.renderer_device.clone();
        let thread = std::thread::Builder::new()
            .name("Video Render".to_owned())
            .spawn(move || {
                if let Err(error) =
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
                {
                    tracing::warn!(%error, "set video render thread priority");
                }
                let mut first_present = true;
                let mut presenter = None::<D3D11Presenter>;
                // Built on the decoder's adapter while the first picture
                // decodes; used if that picture is a surface it can show.
                let usable = presentation_writer.is_some() && size.width != 0 && size.height != 0;
                // Taken in any case: a swap chain prepared for this window but
                // not used must be gone before another one is made for it.
                let prepared_video = mutex_lock(&presentation_device)
                    .take()
                    .filter(|video| unsafe { video.device.GetDeviceRemovedReason() }.is_ok())
                    .map(|mut video| {
                        if (!usable || video.swap_chain.as_ref().is_some_and(|chain| chain.hwnd != hwnd))
                            && video.swap_chain.take().is_some()
                        {
                            unsafe { video.context.Flush() };
                        }
                        video
                    });
                let mut prepared = presentation_writer
                    .filter(|_| size.width != 0 && size.height != 0)
                    .and_then(|writer| {
                        let (device, context, swap_chain) = match prepared_video {
                            Some(video) => (
                                video.device,
                                video.context,
                                video
                                    .swap_chain
                                    .filter(|swap_chain| swap_chain.hwnd == hwnd)
                                    .map(|swap_chain| (swap_chain.creation, swap_chain.size)),
                            ),
                            None => {
                                let (device, context) = writer
                                    .create_renderer_device()
                                    .inspect_err(|error| tracing::debug!(%error, "video presenter not prepared"))
                                    .ok()?;
                                (device, context, None)
                            }
                        };
                        D3D11Presenter::from_device_with_swap_chain(
                            windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void),
                            size,
                            device,
                            context,
                            swap_chain,
                        )
                        .inspect_err(|error| tracing::debug!(%error, "video presenter not prepared"))
                        .ok()
                    });
                let mut current_frame = None::<DecodedVideoFrame>;
                let mut redraw = false;
                let mut occluded = false;
                let mut display_aspect = initial_display_aspect;
                let mut orientation = crate::media::geometry::Orientation::default();
                let mut snapshot_reply = None::<std_mpsc::Sender<Option<egui::ColorImage>>>;
                // The playback mode and the window's display (it can move)
                // are looked at again now and then.
                let mut mode_checked = None::<Instant>;
                let mut refresh_checked = None::<Instant>;
                // Diagnostics of long gaps between shown pictures.
                let mut last_shown = None::<(Instant, u64)>;
                let mut not_ready = 0u32;
                'render: loop {
                    // Catch-up follows the playback mode (off in cinema mode)
                    // and needs the refresh rate of the window's display.
                    if mode_checked.is_none_or(|at| at.elapsed() >= Duration::from_millis(500)) {
                        mode_checked = Some(Instant::now());
                        let catch_up = super::super::catch_up_override()
                            .unwrap_or_else(|| !stream_control.cinema_playout());
                        let refresh = (catch_up
                            && refresh_checked.is_none_or(|at| at.elapsed() >= Duration::from_secs(2)))
                        .then(|| {
                            let started = Instant::now();
                            let hz = window_refresh_hz(hwnd);
                            let took = started.elapsed();
                            if took >= Duration::from_millis(2) {
                                tracing::debug!(took_us = took.as_micros() as u64, "display refresh query was slow");
                            }
                            refresh_checked = Some(Instant::now());
                            hz
                        });
                        let mut queue = mutex_lock(&frame_queue);
                        queue.set_catch_up(catch_up);
                        if let Some(hz) = refresh {
                            queue.set_refresh(hz);
                        }
                    }
                    while let Ok(command) = command_receiver.try_recv() {
                        match command {
                            RenderCommand::DisplayAspect(value) => {
                                display_aspect = value;
                                redraw = true;
                            }
                            RenderCommand::Orientation(value) => {
                                orientation = value;
                                redraw = true;
                            }
                            RenderCommand::Resize(new_size) => {
                                size = new_size;
                                redraw = true;
                            }
                            RenderCommand::Occluded(value) => {
                                occluded = value;
                                redraw = !value;
                                performance.pause_presentation();
                            }
                            RenderCommand::Snapshot(reply) => {
                                match presenter.as_mut().filter(|_| current_frame.is_some()) {
                                    Some(p) => {
                                        p.snapshot_requested = true;
                                        snapshot_reply = Some(reply);
                                        redraw = true;
                                    }
                                    None => {
                                        tracing::debug!(
                                            presenter = presenter.is_some(),
                                            frame = current_frame.is_some(),
                                            "reconnect backdrop: no picture to copy"
                                        );
                                        let _ = reply.send(None);
                                    }
                                }
                            }
                            RenderCommand::Stop => break 'render,
                        }
                    }
                    if worker_shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    if occluded || size.width == 0 || size.height == 0 {
                        current_frame = None;
                        #[cfg(feature = "plugins")]
                        if let Some(p) = presenter.as_mut() {
                            if let Some(effects) = p.plugin.effects.as_mut() {
                                effects.clear_history();
                            }
                            p.plugin.captures = plugin_video::Captures::default();
                        }
                        let dropped = {
                            let mut queue = mutex_lock(&frame_queue);
                            let count = queue.clear();
                            performance.set_presentation_queue_frames(0);
                            count
                        };
                        for _ in 0..dropped {
                            performance.record_dropped_present_frame();
                        }
                        // Continue draining on decoded-frame notifications while minimized.
                        std::thread::park();
                        continue;
                    }
                    #[cfg(feature = "plugins")]
                    let chain_changed = presenter.as_ref().is_some_and(|p| {
                        p.plugin.revision != plugin_state.revision.load(Ordering::Acquire)
                    });
                    #[cfg(feature = "plugins")]
                    {
                        redraw |= chain_changed;
                    }
                    if let Some(p) = presenter.as_mut() {
                        match p.resize(size).and_then(|()| p.ready()) {
                            Ok(true) => {},
                            Ok(false) => {
                                // Leave the newest-frame mailbox replaceable while
                                // waiting, and service Stop/resize on every turn.
                                not_ready += 1;
                                continue;
                            }
                            Err(error) => {
                                tracing::warn!(%error, "video presentation readiness failed");
                                retire_presenter(&mut presenter);
                                current_frame = None;
                            }
                        }
                    }
                    let replacement = take_next_frame(&mut mutex_lock(&frame_queue), &performance);
                    let is_new_submission = replacement.is_some();
                    if (redraw || is_new_submission)
                        && let Some(frame) = replacement.as_ref().or(current_frame.as_ref())
                    {
                        // Shared handles cross devices on one GPU, not arbitrary GPUs.
                        // Follow the decoder adapter; adopt non-shared resources directly.
                        // Release the old swap chain before constructing its replacement.
                        let changed = presenter
                            .as_ref()
                            .is_some_and(|p| !p.can_render_surface(&frame.surface));
                        if changed {
                            retire_presenter(&mut presenter);
                        }
                        if presenter.is_none() {
                            if prepared.as_ref().is_some_and(|p| !p.can_render_surface(&frame.surface)) {
                                retire_presenter(&mut prepared);
                            }
                            let created = match prepared.take() {
                                Some(ready) => Ok(ready),
                                None => D3D11Presenter::for_frame(hwnd, size, frame),
                            };
                            match created {
                                Ok(p) => {
                                    presenter = Some(p);
                                    if let Some(frame) = replacement {
                                        let mut queue = mutex_lock(&frame_queue);
                                        if queue.restore(frame).is_some() {
                                            performance.record_dropped_present_frame();
                                        }
                                        performance.set_presentation_queue_frames(queue.len());
                                    }
                                    redraw = true;
                                    // First creation also crosses the readiness gate
                                    // before choosing the latest available picture.
                                    continue;
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "initialize native video presentation pipeline");
                                    if is_new_submission { performance.record_dropped_present_frame(); }
                                    current_frame = None;
                                    std::thread::park_timeout(Duration::from_millis(10));
                                    continue;
                                }
                            }
                        }
                        let result = (|| {
                            let p = presenter.as_mut().expect("presenter initialized");
                            #[cfg(feature = "plugins")]
                            {
                                p.plugin.shared = Some(plugin_state.clone());
                                if p.plugin.revision != plugin_state.revision.load(Ordering::Acquire) {
                                    let fps = performance.snapshot().receive_fps;
                                    p.plugin.nominal_fps = if fps >= 15.0 { fps } else { 60.0 };
                                }
                                p.plugin.analysis_at = frame.received_at;
                                p.plugin.analysis_new = is_new_submission || chain_changed;
                            }
                            p.video_renderer.set_display_aspect(display_aspect);
                            p.video_renderer.set_orientation(orientation);
                            p.resize(size).map_err(VideoRenderError::prepare)?;
                            render_thread_frame(p, frame, &performance, is_new_submission)
                        })();
                        match result {
                            Ok(()) => {
                                if is_new_submission && presenter.as_ref().is_some_and(|p| p.drew) {
                                    stream_control
                                        .topology_frame_presented(screen_id, frame.received_at);
                                }
                                if first_present && presenter.as_ref().is_some_and(|p| p.drew) {
                                    first_present = false;
                                    worker_first_presented.store(true, Ordering::Release);
                                    first_frame_repaint.request_repaint();
                                    tracing::debug!(
                                        screen_id,
                                        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
                                        "screen renderer first frame presented"
                                    );
                                }
                                if let Some(frame) = replacement {
                                    if presenter.as_ref().is_some_and(|p| p.drew) {
                                        let now = Instant::now();
                                        let mut queue = mutex_lock(&frame_queue);
                                        queue.shown(frame.rtp_timestamp);
                                        if last_shown.is_none() {
                                            tracing::info!("first picture presented");
                                        }
                                        if let Some((at, pushed)) = last_shown {
                                            let gap = now.saturating_duration_since(at);
                                            if gap >= Duration::from_millis(150) {
                                                tracing::debug!(
                                                    gap_ms = gap.as_millis() as u64,
                                                    decoded_meanwhile = queue.pushed.saturating_sub(pushed + 1),
                                                    waiting = queue.len(),
                                                    catching_up = queue.catching_up(now),
                                                    not_ready,
                                                    display_busy = crate::platform::windows::decoder::display_busy_drops(),
                                                    "long gap between shown pictures"
                                                );
                                            }
                                        }
                                        last_shown = Some((now, queue.pushed));
                                        not_ready = 0;
                                    }
                                    *mutex_lock(&worker_video_size) =
                                        Some(orientation.turned((frame.width, frame.height)));
                                    current_frame = Some(frame);
                                }
                            }
                            Err(VideoRenderError {
                                error,
                                release_resources,
                            }) => {
                                tracing::warn!(error = %format!("{error:#}"), release_resources,
                                "D3D11 video frame was not presented");
                                if is_new_submission {
                                    performance.record_dropped_present_frame();
                                }
                                if release_resources {
                                    // Errors release the output/allocator, then return.
                                    // The next frame reinitializes; no same-frame retry or session abort.
                                    retire_presenter(&mut presenter);
                                    current_frame = None;
                                }
                            }
                        }
                    }
                    redraw = false;
                    if let Some(reply) = snapshot_reply.take() {
                        let image = presenter.as_mut().and_then(|p| {
                            std::mem::take(&mut p.snapshot_requested);
                            p.snapshot.take()
                        });
                        tracing::debug!(captured = image.is_some(), "reconnect backdrop answered");
                        let _ = reply.send(image);
                    }
                    if mutex_lock(&frame_queue).is_empty() {
                        #[cfg(feature = "plugins")]
                        if let Some(due) = presenter
                            .as_ref()
                            .and_then(|p| p.plugin.effects.as_ref())
                            .and_then(|e| e.next_due())
                        {
                            std::thread::park_timeout(
                                due.saturating_duration_since(Instant::now()),
                            );
                            redraw = true;
                            continue;
                        }
                        std::thread::park();
                    }
                }
                // GPU resources and retained samples go away before the child HWND.
                retire_presenter(&mut presenter);
                retire_presenter(&mut prepared);
                drop(current_frame);
                mutex_lock(&frame_queue).clear();
                performance.set_presentation_queue_frames(0);
            })
            .context("create Video Render thread")?;
        let wake = thread.thread().clone();
        #[cfg(feature = "plugins")]
        {
            *mutex_lock(&plugins.shared.wake) = Some(wake.clone());
        }
        session.frame_wake.install_render_thread(wake.clone());
        wake.unpark();
        Ok(Self {
            #[cfg(feature = "plugins")]
            plugins,
            frame_wake: session.frame_wake.clone(),
            commands,
            wake,
            thread: Some(thread),
            current_video_size,
            first_presented,
        })
    }

    pub(in crate::application::viewer) fn send(&self, command: RenderCommand) {
        if self.commands.send(command).is_ok() {
            self.wake.unpark();
        }
    }

    /// The picture on screen now, for the reconnect backdrop.
    pub(in crate::application::viewer) fn snapshot(&self) -> Option<egui::ColorImage> {
        let (reply, receiver) = std_mpsc::channel();
        self.send(RenderCommand::Snapshot(reply));
        receiver
            .recv_timeout(Duration::from_millis(300))
            .map_err(|error| tracing::debug!(%error, "reconnect backdrop not answered"))
            .ok()
            .flatten()
    }
}

/// The refresh rate of the display showing `hwnd`.
fn window_refresh_hz(hwnd: isize) -> Option<u32> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplaySettingsExW,
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
    };
    unsafe {
        let monitor = MonitorFromWindow(HWND(hwnd as *mut std::ffi::c_void), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>()).as_bool() {
            return None;
        }
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        (EnumDisplaySettingsExW(
            windows::core::PCWSTR(info.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
        .as_bool()
            && mode.dmDisplayFrequency > 1)
            .then_some(mode.dmDisplayFrequency)
    }
}

pub(in crate::application::viewer) struct VideoRenderError {
    pub(in crate::application::viewer) error: anyhow::Error,
    pub(in crate::application::viewer) release_resources: bool,
}

impl VideoRenderError {
    pub(in crate::application::viewer) fn prepare(error: anyhow::Error) -> Self {
        Self {
            error,
            release_resources: true,
        }
    }
}

impl RenderWorker {
    pub(in crate::application::viewer) fn stop(&mut self) {
        if self.thread.is_none() {
            return;
        }
        self.frame_wake.visible.store(false, Ordering::Release);
        *mutex_lock(&self.frame_wake.render_thread) = None;
        let _ = self.commands.send(RenderCommand::Stop);
        self.wake.unpark();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for RenderWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Copy)]
pub(super) struct Metadata {
    pub timing: RenderedFrameTiming,
    pub received_at: Instant,
}

pub(in crate::application::viewer) fn render_thread_frame(
    presenter: &mut D3D11Presenter,
    frame: &DecodedVideoFrame,
    performance: &PerformanceMonitor,
    is_new_submission: bool,
) -> std::result::Result<(), VideoRenderError> {
    presenter.submission_wait = Duration::ZERO;
    let wait = Duration::ZERO;
    let started = Instant::now();
    presenter.drew = false;
    let metadata = is_new_submission.then_some(Metadata {
        received_at: frame.received_at,
        timing: RenderedFrameTiming {
            is_new_picture: frame.is_new_picture,
            width: frame.width,
            height: frame.height,
            decoded_at: frame.decoded_at,
            local: Duration::ZERO,
            assembly: frame.assembly_delay,
            input_queue: frame.input_queue_delay,
            decode_pipeline: frame.decode_pipeline_delay,
            surface_transfer: Duration::ZERO,
            present_wait: wait,
            render_queue: frame.decoded_at.elapsed(),
            sender_capture_at: frame.sender_timing.capture_at,
            sender_capture: frame.sender_timing.capture_delay,
            sender_encode: frame.sender_timing.encode_delay,
            sender_pacer: frame.sender_timing.pacer_delay,
            sender_total: frame.sender_timing.sending_delay,
            transport: frame.sender_timing.transport_delay,
        },
    });
    #[cfg(feature = "plugins")]
    {
        presenter.plugin.output = None;
        presenter.plugin.generated = false;
        presenter.plugin.input = metadata;
    }
    presenter
        .draw_video(&frame.surface, frame.width, frame.height, frame.color)
        .map_err(VideoRenderError::prepare)?;
    if !presenter.drew {
        presenter.release_active_input_sync();
        return Ok(());
    }
    if std::mem::take(&mut presenter.snapshot_requested) {
        presenter.snapshot = presenter
            .capture_backbuffer()
            .map_err(|error| tracing::debug!(%error, "reconnect backdrop unavailable"))
            .ok();
    }
    let wait = presenter.submission_wait;
    let transfer = started.elapsed().saturating_sub(wait);
    presenter.present().map_err(|error| VideoRenderError {
        release_resources: is_device_lost(&error),
        error,
    })?;
    #[cfg(feature = "plugins")]
    let metadata = if presenter.plugin.generated {
        if let Some(state) = &presenter.plugin.shared {
            state.generated.fetch_add(1, Ordering::Relaxed);
        }
        None
    } else {
        presenter.plugin.output
    };
    if let Some(mut metadata) = metadata {
        metadata.timing.local = metadata.received_at.elapsed();
        metadata.timing.surface_transfer = transfer;
        metadata.timing.present_wait = wait;
        metadata.timing.render_queue =
            started.saturating_duration_since(metadata.timing.decoded_at);
        performance.record_rendered_frame(metadata.timing);
    }
    Ok(())
}
