//! This application's end of the stream controls: the shared state machine
//! (`farwing_client_core`) drives the Windows devices through its endpoint
//! interfaces; the interface code reaches the devices themselves here.
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::remote_input::RemoteInput;
use crate::media::ConnectionMediaProfile;
use crate::media::audio::AudioPlayback;
use crate::media::microphone::Microphone;
use anyhow::Result;
use farwing_client_core::features::clipboard::Clipboard as ClipboardExchange;
use farwing_client_core::features::stream_control::controller::handle as shared;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub use shared::*;

/// This application's devices of a session.
#[derive(Clone)]
pub(crate) struct NativeEndpoints {
    pub microphone: Microphone,
    pub clipboard: crate::features::clipboard::Clipboard,
    pub drag_drop: crate::features::drag_drop::controller::Controller,
    pub files: Arc<crate::features::file_transfer::Transport>,
    pub mouse: RemoteInput,
    pub audio: AudioPlayback,
}

/// The shared stream controls together with this application's devices.
#[derive(Clone)]
pub struct StreamControlHandle {
    shared: shared::StreamControlHandle,
    endpoints: NativeEndpoints,
}

impl std::ops::Deref for StreamControlHandle {
    type Target = shared::StreamControlHandle;
    fn deref(&self) -> &Self::Target {
        &self.shared
    }
}

impl StreamControlHandle {
    pub(crate) fn new(
        profile: ConnectionMediaProfile,
        performance: PerformanceMonitor,
        endpoints: NativeEndpoints,
        local_hello: crate::protocol::peer::Hello,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<OutgoingControlMessage>,
        mpsc::UnboundedReceiver<Vec<u8>>,
    ) {
        let (shared, outgoing, echo) = shared::StreamControlHandle::new(
            profile,
            performance,
            shared::ControlEndpoints {
                microphone: Arc::new(endpoints.microphone.clone()),
                clipboard: Arc::new(endpoints.clipboard.clone()),
                drag_drop: Arc::new(endpoints.drag_drop.clone()),
                files: endpoints.files.clone(),
                mouse: endpoints.mouse.clone(),
                audio: Arc::new(endpoints.audio.clone()),
                local: Arc::new(Local {
                    profile: Mutex::new(ProfileWatch::new()),
                }),
            },
            local_hello,
        );
        (Self { shared, endpoints }, outgoing, echo)
    }

    pub(crate) fn clipboard(&self) -> &crate::features::clipboard::Clipboard {
        &self.endpoints.clipboard
    }

    pub(crate) fn drag_drop(&self) -> &crate::features::drag_drop::controller::Controller {
        &self.endpoints.drag_drop
    }

    pub(crate) fn audio(&self) -> AudioPlayback {
        self.endpoints.audio.clone()
    }

    pub(crate) fn microphone(&self) -> &Microphone {
        &self.endpoints.microphone
    }
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|p| p.into_inner())
}

/// What the shared controls ask of this computer.
struct Local {
    profile: Mutex<ProfileWatch>,
}

impl shared::endpoints::Local for Local {
    fn any_hdr(&self) -> bool {
        crate::platform::display_hdr::any_hdr()
    }
    fn codec_preference(&self) -> crate::media::CodecPreference {
        crate::media::preferences::load()
            .map(|options| options.codec)
            .unwrap_or_default()
    }
    fn capability_label(&self, capability: &str) -> &'static str {
        crate::i18n::cap_label(capability)
    }
    fn pointer_color(&self) -> u32 {
        lock(&self.profile).color()
    }
}

// Each method names the device's own one, so that a missing one fails to
// compile here instead of calling itself.
impl shared::endpoints::Clipboard for crate::features::clipboard::Clipboard {
    fn exchange(&self) -> Option<ClipboardExchange> {
        // The headless CLI owns its in-memory exchange even when viewing is off.
        Some(crate::features::clipboard::dev_exchange().unwrap_or_else(|| (**self).clone()))
    }
    fn set_enabled(&self, enabled: bool) -> Result<()> {
        ClipboardExchange::set_enabled(self, enabled)
    }
    fn set_files(&self, enabled: bool) {
        ClipboardExchange::set_files(self, enabled)
    }
    fn policy(&self, ready: bool, auto: bool, files: bool) {
        ClipboardExchange::policy(self, ready, auto, files)
    }
    fn suspend(&self) {
        ClipboardExchange::suspend(self)
    }
    fn protocol_error(&self, error: String) {
        ClipboardExchange::protocol_error(self, error)
    }
}

/// The cursor colour setting during a session: a changed colour is sent as
/// another `HELLO` request with the profile (the host applies the profile
/// of any `HELLO`; 0 returns to the colour the host gave). The settings file
/// is read again only when it changed.
struct ProfileWatch {
    modified: Option<std::time::SystemTime>,
    color: u32,
}

impl ProfileWatch {
    fn new() -> Self {
        Self {
            modified: crate::media::preferences::modified(),
            color: crate::media::preferences::load()
                .map(|options| options.pointer_color & 0x00FF_FFFF)
                .unwrap_or(0),
        }
    }

    /// The colour set now; a file that cannot be read keeps the last one.
    fn color(&mut self) -> u32 {
        let modified = crate::media::preferences::modified();
        if modified != self.modified {
            self.modified = modified;
            if let Ok(options) = crate::media::preferences::load() {
                self.color = options.pointer_color & 0x00FF_FFFF;
            }
        }
        self.color
    }
}
