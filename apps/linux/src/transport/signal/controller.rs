//! Windows network notifications for the shared signalling driver.
use crate::platform::network::{ConnectionEvents, Fingerprint};
use farwing_client_core::session::signal::{driver::NetworkEvents, ice::NetworkEvent};

impl NetworkEvents for ConnectionEvents {
    type Path = Option<Fingerprint>;

    fn path(&self) -> Self::Path {
        ConnectionEvents::path(self)
    }

    async fn next(&mut self) -> NetworkEvent {
        ConnectionEvents::next(self).await
    }
}
