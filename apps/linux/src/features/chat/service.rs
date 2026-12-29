//! Desktop presentation, protected caching and local voice devices for chat.
use crate::account::client::AuthenticatedClient;
use crate::features::voice::{
    capture::Capture,
    engine::{Engine, ReceiverStats},
    session::Windows,
    settings::{self, VoiceSettings},
    sounds::{self, Sound},
    uplink::{self, Shown},
};
use farwing_client_core::features::{
    chat::{
        cache::Cache,
        service::{self, Frontend},
        voice_link::{VoiceFrontend, VoiceLink},
    },
    voice::session::AudioEngine as _,
};
pub(crate) use service::ImageKey;
#[cfg(feature = "desktop")]
pub(crate) use service::{GroupList, Search, SearchScope, invite_code, invite_link};
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::features::chat::voice_link::VoiceModeration;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The microphone test records this long, then plays it back.
const TEST: Duration = Duration::from_secs(5);
/// The settings' meter keeps the microphone open this long after it was
/// last shown.
const PREVIEW_KEEP: Duration = Duration::from_millis(1500);

/// The microphone outside a voice session: the settings' meter and the
/// microphone test.
struct Preview {
    capture: Capture,
    polled: Instant,
    /// Started at, and what it recorded.
    recording: Option<(Instant, Vec<f32>)>,
    /// Playing back until.
    playing: Option<Instant>,
}

/// Where the microphone test is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MicTest {
    Idle,
    /// Seconds left.
    Recording(u64),
    Playing,
}

/// What to share in a voice channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShareTarget {
    /// A screen by ID (the primary if unset).
    Screen(Option<i32>),
    /// A window selected from this platform's shareable sources.
    Window(crate::platform::window_capture::WindowId),
}

pub(crate) struct Desktop {
    ctx: egui::Context,
    voice: VoiceLink<Windows>,
    preview: Mutex<Option<Preview>>,
}

type Shared = service::ChatService<Desktop>;

#[derive(Clone)]
pub(crate) struct ChatService(Shared);

impl std::ops::Deref for ChatService {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.0
    }
}

impl Frontend for Desktop {
    type Client = AuthenticatedClient;
    type Image = egui::TextureHandle;

    fn repaint(&self) {
        self.ctx.request_repaint()
    }

    fn cache(&self, server: &str, user: &str) -> Option<Cache> {
        let dir = crate::product::local_data_dir().ok()?;
        Some(Cache::new(&dir, server, user, super::cache::protect))
    }

    fn destination(&self, name: &str) -> PathBuf {
        unique(&downloads_dir(), name)
    }

    async fn image(&self, key: &ImageKey, bytes: Vec<u8>) -> Option<Self::Image> {
        let decoded = tokio::task::spawn_blocking(move || {
            image::load_from_memory(&bytes).ok().map(|i| i.to_rgba8())
        })
        .await
        .ok()??;
        let size = [decoded.width() as usize, decoded.height() as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, decoded.as_raw());
        Some(
            self.ctx
                .load_texture(format!("chat-{key:?}"), image, egui::TextureOptions::LINEAR),
        )
    }

    fn voice_push(&self, chat: &Shared, kind: &str, data: &serde_json::Value) {
        chat.handle_voice_push(kind, data);
    }

    fn stopped(&self, chat: &Shared) {
        chat.stop_voice();
    }
}

impl VoiceFrontend for Desktop {
    type Media = Windows;
    type ShareTarget = ShareTarget;

    fn voice(&self) -> &VoiceLink<Windows> {
        &self.voice
    }

    fn save_voice_settings(&self, settings: &VoiceSettings) -> anyhow::Result<()> {
        lock(&self.preview).take();
        settings::save(settings)
    }

    fn play(&self, sound: Sound, output: Option<String>, level: f32) {
        sounds::play(sound, output, level);
    }

    fn camera(&self, device: Option<&str>) -> anyhow::Result<crate::media::camera::Spec> {
        uplink::camera_spec(device)
    }

    fn share_source(&self, target: ShareTarget) -> Option<Shown> {
        match target {
            ShareTarget::Screen(id) => {
                let screens = crate::platform::capture::screens().ok()?;
                screens
                    .iter()
                    .find(|s| Some(s.id) == id)
                    .or_else(|| screens.iter().find(|s| s.primary))
                    .or(screens.first())
                    .cloned()
                    .map(Shown::Screen)
            }
            ShareTarget::Window(id) => Some(Shown::Window(id)),
        }
    }
}

impl ChatService {
    pub(crate) fn start(
        client: Arc<AuthenticatedClient>,
        runtime: tokio::runtime::Handle,
        ctx: egui::Context,
    ) -> Self {
        let frontend = Desktop {
            ctx,
            voice: VoiceLink::new(Windows, settings::load()),
            preview: Mutex::default(),
        };
        Self(Shared::start(client, runtime, frontend))
    }

    pub(crate) fn voice_stats(&self) -> Vec<ReceiverStats> {
        self.voice_engine().map(|v| v.stats()).unwrap_or_default()
    }

    pub(crate) fn input_meter(&self) -> f32 {
        let gain = self.input_gain();
        if let Some(engine) = self.voice_engine() {
            return (engine.input_level() * gain).min(1.0);
        }
        let mut preview = self.preview();
        let Some(p) = preview.as_mut() else {
            return 0.0;
        };
        p.polled = Instant::now();
        (p.capture.peak() * gain).min(1.0)
    }

    /// The microphone for the settings, opened when needed.
    fn preview(&self) -> std::sync::MutexGuard<'_, Option<Preview>> {
        let mut preview = lock(&self.frontend().preview);
        if preview.is_none() {
            let settings = self.voice_settings();
            *preview = Some(Preview {
                capture: Capture::start(Engine::capture_config(&settings)),
                polled: Instant::now(),
                recording: None,
                playing: None,
            });
            self.runtime().spawn(preview_loop(self.clone()));
        }
        preview
    }

    /// Records five seconds of the microphone and plays them back (not
    /// while in voice: the session has the microphone).
    pub(crate) fn mic_test(&self) {
        if self.voice_engine().is_some() {
            return;
        }
        if let Some(p) = self.preview().as_mut()
            && p.recording.is_none()
        {
            p.recording = Some((Instant::now(), Vec::new()));
            p.polled = Instant::now();
        }
    }

    pub(crate) fn mic_test_state(&self) -> MicTest {
        let preview = lock(&self.frontend().preview);
        match preview.as_ref() {
            Some(Preview {
                recording: Some((at, _)),
                ..
            }) => MicTest::Recording(TEST.saturating_sub(at.elapsed()).as_secs() + 1),
            Some(Preview {
                playing: Some(until),
                ..
            }) if Instant::now() < *until => MicTest::Playing,
            _ => MicTest::Idle,
        }
    }
}
/// Keeps the settings' microphone: drained, recording the test, closed
/// when no longer shown.
async fn preview_loop(chat: ChatService) {
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    loop {
        tick.tick().await;
        let mut slot = lock(&chat.frontend().preview);
        let Some(p) = slot.as_mut() else { return };
        let gain = chat.input_gain();
        let mut done = None;
        if let Some((at, buffer)) = p.recording.as_mut() {
            while let Some(block) = p.capture.blocks.pop() {
                buffer.extend(block.iter().map(|s| (s * gain).clamp(-1.0, 1.0)));
            }
            if at.elapsed() >= TEST {
                done = Some(std::mem::take(buffer));
            }
        } else {
            while p.capture.blocks.pop().is_some() {}
        }
        if let Some(samples) = done {
            p.recording = None;
            p.playing = Some(
                Instant::now()
                    + Duration::from_millis(samples.len() as u64 / 48)
                    + Duration::from_millis(200),
            );
            p.polled = Instant::now();
            let settings = chat.voice_settings();
            sounds::play_recording(
                samples,
                settings.output.clone(),
                f32::from(settings.volume) / 100.0,
            );
        }
        let busy = p.recording.is_some() || p.playing.is_some_and(|t| Instant::now() < t);
        if !busy && p.polled.elapsed() > PREVIEW_KEEP || chat.is_stopped() {
            *slot = None;
            return;
        }
    }
}

#[cfg(windows)]
fn downloads_dir() -> std::path::PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|p| std::path::PathBuf::from(p).join("Downloads"))
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(target_os = "linux")]
fn downloads_dir() -> std::path::PathBuf {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return std::env::temp_dir();
    };
    let downloads = home.join("Downloads");
    if downloads.is_dir() { downloads } else { home }
}

fn unique(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_owned(), format!(".{e}")),
        None => (name.to_owned(), String::new()),
    };
    (2..1000)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}
