use crate::features::stream_control::StreamControlHandle;
use farwing_client_core::session::controller::peer::SessionPeer;

/// The shared connection of a session together with this application's
/// devices on it.
pub struct NativePeer {
    peer: SessionPeer,
    stream_control: StreamControlHandle,
}

impl std::ops::Deref for NativePeer {
    type Target = SessionPeer;
    fn deref(&self) -> &Self::Target {
        &self.peer
    }
}

impl NativePeer {
    /// `stream_control` wraps the stream controls `peer` was bound with.
    pub(crate) fn assemble(peer: SessionPeer, stream_control: StreamControlHandle) -> Self {
        Self {
            peer,
            stream_control,
        }
    }

    pub(crate) fn stream_control_handle(&self) -> StreamControlHandle {
        self.stream_control.clone()
    }
}
