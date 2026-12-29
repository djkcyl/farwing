//! Linux session devices. File exchange uses the clipboard and file service;
//! native desktop drag and drop and HDR are not advertised.
use crate::features::remote_input::RemoteInput;
use crate::media::{audio::AudioPlayback, microphone::Microphone};
use farwing_client_core::features::clipboard::Clipboard;
use farwing_client_core::features::stream_control::controller::handle::endpoints::NoDevice;
use farwing_client_core::session::controller::channels::ChannelFeatures;
use std::sync::Arc;

#[path = "../../../../desktop/controller/stream_control.rs"]
mod controls;
pub use controls::*;

#[derive(Clone)]
pub(crate) struct NativeEndpoints {
    microphone: Microphone,
    clipboard: Clipboard,
    drag_drop: Arc<NoDevice>,
    files: Arc<crate::features::file_transfer::Transport>,
    mouse: RemoteInput,
    audio: AudioPlayback,
}

impl NativeEndpoints {
    pub(crate) fn native() -> Self {
        Self {
            microphone: Microphone::new(),
            clipboard: crate::features::clipboard::desktop(),
            drag_drop: Arc::new(NoDevice),
            files: Arc::default(),
            mouse: RemoteInput::default(),
            audio: AudioPlayback::new(),
        }
    }

    pub(crate) fn channel_features(&self) -> Arc<dyn ChannelFeatures> {
        Arc::new(())
    }
}

pub(crate) fn any_hdr() -> bool {
    false
}
