//! The connection of a session is shared (`farwing_client_core`); this
//! application's devices ride along with it here.

#[path = "../../../apps/desktop/transport/peer.rs"]
mod peer;

pub use farwing_client_core::session::controller::tracks::{
    ForwardedTrack, MediaKind, RtpForwardConfig, RtpForwarder,
};
pub(crate) use farwing_net::rtc::{EncodedVideoFrame, FrameSenderTiming, VideoFrameSink};
pub(crate) use farwing_net::rtc::{impair, recovery};
pub use farwing_protocol::peer::channel::ALL as DATA_CHANNEL_LABELS;
pub use farwing_protocol::realtime::IceServer;
pub use peer::NativePeer;
