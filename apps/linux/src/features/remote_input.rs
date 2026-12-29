//! Keyboard and mouse input for the remote desktop: the shared state
//! machine (`farwing_client_core`), paced by this platform's timer. Capture
//! is the viewer window's.
pub use farwing_client_core::features::remote_input::*;

/// Pace throttled mouse motion with the high-resolution timer.
pub(crate) fn use_platform_timer() {
    set_deadline_timer(|wake| {
        Ok(Box::new(crate::platform::deadline::Timer::new(wake)?) as Box<dyn DeadlineTimer>)
    });
}

impl DeadlineTimer for crate::platform::deadline::Timer {
    fn arm(&mut self, deadline: std::time::Instant) -> anyhow::Result<()> {
        crate::platform::deadline::Timer::arm(self, deadline)
    }
    fn disarm(&mut self) {
        crate::platform::deadline::Timer::disarm(self)
    }
}
