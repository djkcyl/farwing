//! Process-wide UI dispatcher. Window creation and destruction stay on one thread.
use winit::window::WindowId;

#[cfg(feature = "desktop")]
mod dispatch;
#[cfg(feature = "desktop")]
pub(crate) use dispatch::{Request, install, send, viewer};

pub(crate) type Repaint = farwing_ui::window::Repaint<WindowId>;
pub(crate) enum Event {
    Repaint(Repaint),
    #[cfg(feature = "desktop")]
    Request(Request),
}
