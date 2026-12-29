//! The connection of a session is shared (`farwing_client_core`); this
//! application's devices ride along with it here.

mod peer;

pub(crate) use farwing_client_core::session::controller::tracks::VideoTrackSource;
pub(crate) use farwing_net::rtc::{EncodedVideoFrame, FrameSenderTiming, VideoFrameSink};
pub use farwing_protocol::realtime::IceServer;
pub use peer::NativePeer;
