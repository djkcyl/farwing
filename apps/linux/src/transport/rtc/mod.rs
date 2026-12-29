//! The connection of a session is shared (`farwing_client_core`); this
//! application's devices ride along with it here.

#[path = "../../../../desktop/transport/peer.rs"]
mod peer;

pub(crate) use farwing_net::rtc::{EncodedVideoFrame, FrameSenderTiming, VideoFrameSink};
pub use farwing_protocol::realtime::IceServer;
pub use peer::NativePeer;
