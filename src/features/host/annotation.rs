//! The session worker paints on the current user's interactive desktop.
use crate::platform::windows::{
    annotation::Overlay,
    host_service::{activity, process},
};
pub(crate) use annotation::{Context, Receiver};
use anyhow::Result;
use farwing_client_core::features::host::annotation::{self, Model, Outcome, Refusal};
use tokio_util::sync::CancellationToken;

pub(super) fn start(
    viewing: bool,
    context: impl Fn() -> Context + Send + 'static,
    cancel: CancellationToken,
) -> (Receiver, tokio::task::JoinHandle<()>) {
    Receiver::start::<Overlay>(viewing, context, cancel, activity::Work::new())
}

impl annotation::Overlay for Overlay {
    type Session = u32;

    fn session() -> Result<Option<u32>> {
        // Keep UIAccess on the interactive resident. Never paint on Session 0.
        let session = process::session(std::process::id())?;
        Ok((session != 0 && session == process::active_session()).then_some(session))
    }

    fn open(session: u32) -> Result<Option<Self>> {
        process::logged_on(session).then(Self::new).transpose()
    }

    fn desktop(&self) -> Outcome {
        if !process::logged_on(process::active_session()) {
            Err(Refusal::SignedOut)
        } else if !crate::platform::desktop_state::desktop_available() {
            Err(Refusal::Locked)
        } else {
            Ok(())
        }
    }

    fn pump(&self) {
        Overlay::pump(self)
    }
    fn hide(&self) {
        Overlay::hide(self)
    }
    fn needs_refresh(&self) -> bool {
        Overlay::needs_refresh(self)
    }
    fn maintain_visibility(&mut self) -> Result<()> {
        Overlay::maintain_visibility(self)
    }

    fn render(&mut self, context: &Context, model: &Model, selected: Option<i32>) -> Result<()> {
        Overlay::render(self, &context.screens, model, selected)
    }
}
