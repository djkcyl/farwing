//! Native endpoints attached to a session managed by client-core.
use crate::features::stream_control::StreamControlHandle;
pub(crate) use farwing_net::rtc::{EncodedVideoFrame, FrameSenderTiming, VideoFrameSink};
pub use farwing_protocol::realtime::IceServer;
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
