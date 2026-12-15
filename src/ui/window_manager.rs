//! Process-wide UI dispatcher. Window creation and destruction stay on one thread.
use std::time::Instant;
use winit::window::WindowId;

#[cfg(feature = "desktop")]
mod dispatch;
#[cfg(feature = "desktop")]
pub(crate) use dispatch::{Request, install, send, viewer};

pub(crate) struct Repaint {
    pub window: WindowId,
    pub generation: u64,
    pub pass: u64,
    pub when: Instant,
}
pub(crate) enum Event {
    Repaint(Repaint),
    #[cfg(feature = "desktop")]
    Request(Request),
}
