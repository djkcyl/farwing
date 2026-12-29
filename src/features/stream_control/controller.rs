//! Windows controller devices and drag channels.
use crate::features::remote_input::RemoteInput;
use crate::media::{audio::AudioPlayback, microphone::Microphone};
pub(crate) use crate::platform::display_hdr::any_hdr;
use anyhow::Result;
use farwing_client_core::features::clipboard::Clipboard as ClipboardExchange;
use farwing_client_core::features::stream_control::controller::handle as shared;
use farwing_client_core::session::controller::channels::ChannelFeatures;
use std::sync::Arc;

#[path = "../../../apps/desktop/controller/stream_control.rs"]
mod controls;
pub use controls::*;

/// This application's devices of a session.
#[derive(Clone)]
pub(crate) struct NativeEndpoints {
    pub microphone: Microphone,
    pub clipboard: crate::features::clipboard::Clipboard,
    drag_drop: Arc<crate::features::drag_drop::controller::Controller>,
    pub files: Arc<crate::features::file_transfer::Transport>,
    pub mouse: RemoteInput,
    pub audio: AudioPlayback,
}

impl NativeEndpoints {
    pub(crate) fn native() -> Self {
        crate::features::remote_input::use_platform_timer();
        Self {
            microphone: Microphone::new(),
            clipboard: crate::features::clipboard::Clipboard::new(),
            drag_drop: Arc::new(crate::features::drag_drop::controller::Controller::new(
                crate::features::drag_drop::Windows,
            )),
            files: Arc::default(),
            mouse: RemoteInput::default(),
            audio: AudioPlayback::new(),
        }
    }

    pub(crate) fn channel_features(&self) -> Arc<dyn ChannelFeatures> {
        self.drag_drop.clone()
    }
}

impl StreamControlHandle {
    pub(crate) fn drag_drop(&self) -> &crate::features::drag_drop::controller::Controller {
        &self.endpoints.drag_drop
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
