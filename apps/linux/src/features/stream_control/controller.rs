//! Linux session devices. File exchange uses the clipboard and file service;
//! native desktop drag and drop and HDR are not advertised.
use farwing_client_core::features::clipboard::Clipboard;
use farwing_client_core::features::stream_control::controller::handle::endpoints::NoDevice;
use farwing_client_core::session::controller::channels::ChannelFeatures;
use std::sync::Arc;

pub use crate::desktop::controller::stream_control::*;

#[derive(Clone)]
pub(crate) struct NativeEndpoints {
    pub(crate) clipboard: Clipboard,
    pub(crate) drag_drop: Arc<NoDevice>,
}

impl NativeEndpoints {
    pub(crate) fn native() -> Self {
        Self {
            clipboard: crate::features::clipboard::desktop(),
            drag_drop: Arc::new(NoDevice),
        }
    }

    pub(crate) fn channel_features(&self) -> Arc<dyn ChannelFeatures> {
        Arc::new(())
    }
}

pub(crate) fn any_hdr() -> bool {
    false
}
