//! Linux controller playback: the shared receive/decode loop and an egui presenter.
#[path = "../../../../desktop/viewer/decode_pipeline.rs"]
mod decode_pipeline;
#[path = "../../../../desktop/viewer/frames.rs"]
mod frames;
#[path = "../../../../desktop/viewer/present_queue.rs"]
mod present_queue;

use crate::diagnostics::performance::{PerformanceMonitor, RenderedFrameTiming};
use crate::features::stream_control::{RemoteScreen, StreamControlHandle};
use crate::i18n::t;
use crate::media::{ConnectionMediaProfile, VideoCodec};
use crate::transport::rtc::{EncodedVideoFrame, VideoFrameSink};
use crate::ui::{branding, theme};
use anyhow::{Context, Result, anyhow, ensure};
use decode_pipeline::{DecodeActivity, DecoderConfig, decoder_manager};
use farwing_client_core::session::controller::{screens::Decoder, viewing::VideoPlayer};
use egui::{ColorImage, Key, Rect, TextureHandle};
use frames::*;
use present_queue::PresentQueue;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

#[path = "linux_view.rs"]
mod linux_view;
pub(crate) use linux_view::{Playback, ViewerWindow, viewport_builder};
#[path = "linux_screens.rs"]
mod linux_screens;
pub(crate) use linux_screens::LinuxVideo;
use linux_screens::ScreenStreams;
#[path = "../../../../desktop/viewer/annotation.rs"]
mod annotation;
#[path = "../../../../desktop/viewer/audio_view.rs"]
mod audio_view;
#[path = "../../../../desktop/viewer/hud.rs"]
mod hud;
#[path = "../../../../desktop/viewer/participants.rs"]
mod participants;
#[path = "../../../../desktop/viewer/performance_alerts.rs"]
mod performance_alerts;
#[path = "../../../../desktop/viewer/performance_panel.rs"]
mod performance_panel;
#[path = "../../../../desktop/viewer/stream_menu.rs"]
mod stream_menu;
#[path = "stream_options.rs"]
mod stream_options;

#[derive(Clone)]
struct FrameWake {
    context: egui::Context,
    viewport: Arc<Mutex<Option<egui::ViewportId>>>,
}

impl FrameWake {
    fn accepts_frames(&self) -> bool {
        // The first image can arrive before the viewport is attached.
        true
    }

    fn notify(&self) {
        let viewport = *mutex_lock(&self.viewport);
        if let Some(viewport) = viewport {
            self.context.request_repaint_of(viewport);
        }
    }
}

struct LinuxDecoder {
    track: i32,
    binding: AtomicU64,
    frames: FrameQueue,
    wake: FrameWake,
    performance: PerformanceMonitor,
    error: Arc<Mutex<Option<String>>>,
    sender: mpsc::UnboundedSender<EncodedVideoFrame>,
    shutdown: Arc<AtomicBool>,
    decoder: Option<std::thread::JoinHandle<()>>,
    startup: Option<oneshot::Receiver<Result<(), String>>>,
    activity: DecodeActivity,
}

impl LinuxDecoder {
    fn start(
        ctx: egui::Context,
        profile: ConnectionMediaProfile,
        track: i32,
        codec: VideoCodec,
        performance: PerformanceMonitor,
        (width, height): (u32, u32),
    ) -> Result<Self> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (startup_sender, startup) = oneshot::channel();
        let frames = Arc::new(Mutex::new(present_queue::new()));
        let wake = FrameWake {
            context: ctx,
            viewport: Arc::new(Mutex::new(None)),
        };
        let (decode_idle, idle) = tokio::sync::watch::channel(0);
        let activity = DecodeActivity {
            software: Arc::new(AtomicBool::new(true)),
            enabled: Arc::new(AtomicBool::new(true)),
            pause_epoch: Arc::new(AtomicU64::new(0)),
            idle,
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let config = DecoderConfig {
            codec,
            width,
            height,
            frame_rate: profile.stream_fps,
            decoder: profile.decoder,
            software_decode: activity.software.clone(),
            decode_enabled: activity.enabled.clone(),
            decode_idle,
            pause_epoch: activity.pause_epoch.clone(),
            target: Default::default(),
            observer: None,
        };
        let decoder = {
            let frames = frames.clone();
            let error = error.clone();
            let shutdown = shutdown.clone();
            let performance = performance.clone();
            let wake = wake.clone();
            std::thread::Builder::new()
                .name("farwing-video-decoder".into())
                .spawn(move || {
                    decoder_manager(
                        config,
                        receiver,
                        frames,
                        wake.clone(),
                        performance,
                        shutdown,
                        error,
                        Some(startup_sender),
                    );
                    wake.notify();
                })?
        };
        Ok(Self {
            track,
            binding: AtomicU64::new(0),
            wake,
            startup: Some(startup),
            activity,
            frames,
            performance,
            error,
            sender,
            shutdown,
            decoder: Some(decoder),
        })
    }

    fn worker(&self) -> &std::thread::JoinHandle<()> {
        self.decoder.as_ref().expect("active decoder")
    }
}

impl VideoPlayer for LinuxDecoder {
    fn video_sink(&self) -> VideoFrameSink {
        VideoFrameSink::Unbounded {
            sender: self.sender.clone(),
            wake: self.worker().thread().clone(),
        }
    }

    fn ensure_running(&self) -> Result<()> {
        if let Some(error) = mutex_lock(&self.error).as_ref() {
            anyhow::bail!("{error}");
        }
        ensure!(!self.worker().is_finished(), "Linux decoder stopped unexpectedly");
        Ok(())
    }

    async fn startup(&mut self) -> Result<()> {
        self.startup.take().context("decoder startup already awaited")?
            .await.context("decoder startup ended")?
            .map_err(|error| anyhow!(error))
    }
}

impl Decoder for LinuxDecoder {
    fn track_index(&self) -> i32 {
        self.track
    }

    fn screen_id(&self) -> i32 {
        self.binding.load(Ordering::Acquire) as i32
    }

    fn bind_screen(&self, screen: &RemoteScreen) -> bool {
        let binding = screen.binding();
        let changed = self.binding.swap(binding, Ordering::AcqRel) != binding;
        if changed {
            mutex_lock(&self.frames).clear();
            self.worker().thread().unpark();
        }
        changed
    }

    fn is_software(&self) -> bool {
        self.activity.software.load(Ordering::Acquire)
    }

    fn decode_paused(&self) -> bool {
        !self.activity.enabled.load(Ordering::Acquire)
    }

    async fn pause_software(&self) -> Result<()> {
        if self.is_software() {
            let mut idle = self.activity.idle.clone();
            let epoch = self.activity.pause_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            self.activity.enabled.store(false, Ordering::Release);
            self.worker().thread().unpark();
            idle.wait_for(|idle| *idle >= epoch)
                .await
                .context(t().viewer.software_decoder_not_stopped)?;
        }
        Ok(())
    }

    fn resume_decode(&self) -> bool {
        let paused = !self.activity.enabled.swap(true, Ordering::AcqRel);
        if paused {
            self.worker().thread().unpark();
        }
        paused
    }

    fn close(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.worker().thread().unpark();
    }
}

struct VideoPicture {
    decoder: Arc<LinuxDecoder>,
    binding: u64,
    viewport: egui::ViewportId,
    texture: Option<TextureHandle>,
    pending: Option<(std::time::Instant, RenderedFrameTiming)>,
}

impl VideoPicture {
    fn new(decoder: Arc<LinuxDecoder>, viewport: egui::ViewportId) -> Self {
        *mutex_lock(&decoder.wake.viewport) = Some(viewport);
        Self {
            binding: decoder.binding.load(Ordering::Acquire),
            decoder,
            viewport,
            texture: None,
            pending: None,
        }
    }

    fn paint(
        &mut self,
        ui: &mut egui::Ui,
        control: &StreamControlHandle,
        screen: i32,
    ) -> Result<Option<Rect>> {
        self.decoder.ensure_running()?;
        let frame = take_next_frame(&mut mutex_lock(&self.decoder.frames), &self.decoder.performance);
        if let Some(frame) = frame {
            let image = image(&frame)?;
            self.pending = Some((
                frame.received_at,
                RenderedFrameTiming {
                    is_new_picture: frame.is_new_picture,
                    width: frame.width,
                    height: frame.height,
                    local: Duration::ZERO,
                    surface_transfer: Duration::ZERO,
                    present_wait: Duration::ZERO,
                    render_queue: Duration::ZERO,
                    decoded_at: frame.decoded_at,
                    assembly: frame.assembly_delay,
                    input_queue: frame.input_queue_delay,
                    decode_pipeline: frame.decode_pipeline_delay,
                    sender_capture_at: frame.sender_timing.capture_at,
                    sender_capture: frame.sender_timing.capture_delay,
                    sender_encode: frame.sender_timing.encode_delay,
                    sender_pacer: frame.sender_timing.pacer_delay,
                    sender_total: frame.sender_timing.sending_delay,
                    transport: frame.sender_timing.transport_delay,
                },
            ));
            if let Some(texture) = &mut self.texture {
                texture.set(image, egui::TextureOptions::LINEAR);
            } else {
                self.texture = Some(ui.ctx().load_texture(
                    "Farwing video",
                    image,
                    egui::TextureOptions::LINEAR,
                ));
                ui.ctx().request_repaint();
            }
        }
        let Some(texture) = &self.texture else {
            waiting(ui, t().session.progress_waiting_picture);
            return Ok(None);
        };
        let available = ui.available_rect_before_wrap();
        if !available.is_positive() {
            return Ok(None);
        }
        let orientation = control.orientation(self.decoder.track);
        let [width, height] = texture.size().map(|size| size as u32);
        let (width, height) =
            control.presentation_size(self.decoder.track, orientation.turned((width, height)));
        let size = egui::vec2(width as f32, height as f32);
        let fitted = size * (available.width() / size.x).min(available.height() / size.y);
        let rect = Rect::from_center_size(available.center(), fitted);
        let uv = [
            egui::pos2(0.0, 0.0),
            egui::pos2(1.0, 0.0),
            egui::pos2(1.0, 1.0),
            egui::pos2(0.0, 1.0),
        ];
        let corners = [
            rect.left_top(),
            rect.right_top(),
            rect.right_bottom(),
            rect.left_bottom(),
        ];
        let mut mesh = egui::Mesh::with_texture(texture.id());
        for (pos, source) in corners.into_iter().zip(orientation.source_corners()) {
            mesh.vertices.push(egui::epaint::Vertex {
                pos,
                uv: uv[source],
                color: egui::Color32::WHITE,
            });
        }
        mesh.indices.extend([0, 1, 2, 0, 2, 3]);
        ui.painter().add(egui::Shape::mesh(mesh));
        if let Some((received_at, timing)) = self.pending.take() {
            let performance = self.decoder.performance.clone();
            let control = control.clone();
            ui.painter().add(egui::PaintCallback {
                rect,
                callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |_, _| {
                    performance.record_rendered_frame(RenderedFrameTiming {
                        local: received_at.elapsed(),
                        render_queue: timing.decoded_at.elapsed(),
                        ..timing
                    });
                    control.topology_frame_presented(screen, received_at);
                })),
            });
        }
        Ok(Some(rect))
    }

    pub(super) fn native_size(&self, control: &StreamControlHandle) -> Option<(u32, u32)> {
        let [w, h] = self.texture.as_ref()?.size().map(|s| s as u32);
        Some(control.orientation(self.decoder.track).turned((w, h)))
    }
}

pub(super) fn waiting(ui: &mut egui::Ui, stage: &str) {
    let bounds = ui.available_rect_before_wrap();
    let logo = branding::logo_size(theme::LOGO_LOADING);
    let font = egui::FontId::proportional(theme::BODY);
    let line_height = ui.fonts_mut(|fonts| fonts.row_height(&font));
    let spinner_size = theme::SECTION;
    let gap = 10.0;
    let height = logo.y + spinner_size + line_height + 2.0 * gap;
    let rect = Rect::from_center_size(
        bounds.center(),
        egui::vec2(bounds.width().min(theme::CONNECTION_CONTENT_WIDTH), height),
    );
    let mut content = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Center)),
    );
    content.spacing_mut().item_spacing.y = gap;
    let (logo_rect, _) = content.allocate_exact_size(logo, egui::Sense::hover());
    branding::paint_logo(
        content.painter(),
        logo_rect.left(),
        logo_rect.center().y,
        theme::LOGO_LOADING,
        theme::TEXT,
    );
    content.add(egui::Spinner::new().size(spinner_size).color(theme::ACCENT));
    content.label(egui::RichText::new(stage).font(font).color(theme::MUTED));
}

impl Drop for VideoPicture {
    fn drop(&mut self) {
        let mut viewport = mutex_lock(&self.decoder.wake.viewport);
        if *viewport == Some(self.viewport) {
            *viewport = None;
        }
    }
}

impl Drop for LinuxDecoder {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(decoder) = self.decoder.take() {
            decoder.thread().unpark();
            let _ = decoder.join();
        }
    }
}

fn image(frame: &DecodedVideoFrame) -> Result<ColorImage> {
    let (width, height) = frame.surface.size();
    let pixels = frame.surface.rgba(frame.color)?;
    Ok(ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        &pixels,
    ))
}

fn key_usage(key: Key) -> Option<u32> {
    use Key::*;
    let usage = match key {
        _ if (A as u32..=Z as u32).contains(&(key as u32)) => key as u32 - A as u32 + 0x04,
        _ if (Num1 as u32..=Num9 as u32).contains(&(key as u32)) => key as u32 - Num1 as u32 + 0x1e,
        Num0 => 0x27,
        _ if (F1 as u32..=F12 as u32).contains(&(key as u32)) => key as u32 - F1 as u32 + 0x3a,
        _ if (F13 as u32..=F24 as u32).contains(&(key as u32)) => key as u32 - F13 as u32 + 0x68,
        Enter => 0x28,
        Escape => 0x29,
        Backspace => 0x2a,
        Tab => 0x2b,
        Space => 0x2c,
        Minus => 0x2d,
        Equals => 0x2e,
        OpenBracket => 0x2f,
        CloseBracket => 0x30,
        Backslash => 0x31,
        Semicolon => 0x33,
        Quote => 0x34,
        Backtick => 0x35,
        Comma => 0x36,
        Period => 0x37,
        Slash => 0x38,
        Insert => 0x49,
        Home => 0x4a,
        PageUp => 0x4b,
        Delete => 0x4c,
        End => 0x4d,
        PageDown => 0x4e,
        ArrowRight => 0x4f,
        ArrowLeft => 0x50,
        ArrowDown => 0x51,
        ArrowUp => 0x52,
        SuperLeft => 0xe3,
        SuperRight => 0xe7,
        _ => return None,
    };
    Some(crate::protocol::keyboard::KEYBOARD | usage)
}
