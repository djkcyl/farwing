//! The connection of a session is shared (`farwing_client_core`); this
//! application's devices ride along with it here.

pub use crate::desktop::transport::rtc::{IceServer, NativePeer};
pub(crate) use crate::desktop::transport::rtc::{EncodedVideoFrame, FrameSenderTiming, VideoFrameSink};
pub use farwing_client_core::session::controller::tracks::{
    ForwardedTrack, MediaKind, RtpForwardConfig, RtpForwarder,
};
pub(crate) use farwing_net::rtc::{impair, recovery};
pub use farwing_protocol::peer::channel::ALL as DATA_CHANNEL_LABELS;
