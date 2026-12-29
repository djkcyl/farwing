//! Windows OLE adapters for the shared drag session.
use crate::features::clipboard::{Clipboard, FileOffer};
use crate::platform::windows::{desktop_state, drag_drop as native};
use crate::protocol::drag_drop::DragImage;
use anyhow::Result;
use farwing_client_core::features::drag_drop::{
    self as shared, Event, FileSummary, Guard, Identity, Notify, PortalEvent, Position,
};
use std::path::PathBuf;
use tokio::sync::mpsc;

#[cfg(feature = "controller")]
pub(crate) use shared::Stage;
#[cfg(feature = "controller")]
pub(crate) type Ticket = shared::Ticket<Windows>;
#[cfg(feature = "controller")]
pub(crate) mod controller {
    pub(crate) type Controller =
        farwing_client_core::features::drag_drop::controller::Controller<super::Windows>;
}

#[derive(Clone, Copy)]
pub(crate) struct Windows;

impl shared::Backend for Windows {
    type Files = Clipboard;
    type Offer = FileOffer;
    type Session = native::Session;
    type Portal = native::portal::Portal;
    type Original = native::original::Original;

    fn desktop_available(&self) -> bool {
        desktop_state::desktop_available()
    }

    fn left_held(&self) -> bool {
        native::left_held()
    }

    fn wake_viewer(&self, owner: u64) {
        native::wake_viewer(owner);
    }

    fn isolated_files(&self, guard: Guard) -> (Self::Files, mpsc::Receiver<Self::Offer>) {
        Clipboard::isolated_files(guard)
    }

    async fn publish_files(&self, files: Self::Files, paths: Vec<PathBuf>) -> Result<FileSummary> {
        files.publish_files(paths).await
    }

    fn selection(&self, paths: &[PathBuf]) -> Result<DragImage> {
        native::appearance::selection(paths)
    }

    fn start(
        &self,
        position: Option<Position>,
        offer: Self::Offer,
        identity: Option<Identity>,
        image: Option<DragImage>,
        guard: Guard,
        notify: Notify<Event>,
    ) -> Result<Self::Session> {
        // Build the COM object on the OLE thread that owns the gesture.
        let object = move || {
            let object = offer.object()?;
            if let Some(identity) = identity {
                native::appearance::identify(&object, identity)?;
            }
            if let Some(image) = image {
                if let Err(error) = native::appearance::decorate(&object, &image) {
                    tracing::debug!(%error, "native drag image unavailable");
                }
            }
            Ok(object)
        };
        match position {
            Some(point) => native::Session::start(point, guard, object, notify),
            None => native::Session::physical(guard, object, notify),
        }
    }

    fn portal(
        &self,
        position: Position,
        preserve: bool,
        guard: Guard,
        notify: Notify<PortalEvent<Self::Original>>,
    ) -> Result<Self::Portal> {
        native::portal::Portal::start(position, preserve, guard, notify)
    }
}

impl shared::OriginalDrag for native::original::Original {
    fn live(&self) -> bool {
        native::original::Original::live(self)
    }

    fn cancel(&self) -> Result<()> {
        native::original::Original::cancel(self)
    }
}
