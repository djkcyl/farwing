//! Wire this profile's credentials, sockets and native endpoints into core.
use super::{SESSIONS, channels};
use crate::account::api::RealtimeTicket;
use crate::account::client::AuthenticatedClient;
use crate::media::{ConnectionMediaProfile, LocalDisplayInfo, TransportChoice};
use crate::platform::network::ConnectionEvents;
use crate::transport::rtc::NativePeer;
use crate::transport::signal::PROFILE;
use anyhow::Result;
use farwing_client_core::session::controller::{
    connection::{ConnectionPeer, Connections, MediaSupport, ServiceClient},
    peer::SessionPeer,
};
use farwing_client_core::session::signal::{SignalRole, SignalSession, driver::NetworkEvents};
use farwing_client_core::transport::nat::NetworkProfile;
use farwing_protocol::realtime::IceServer;
use tokio_util::sync::CancellationToken;

impl ServiceClient for AuthenticatedClient {
    type Peer = NativePeer;
}

impl AsRef<SessionPeer> for NativePeer {
    fn as_ref(&self) -> &SessionPeer {
        self
    }
}

impl ConnectionPeer for NativePeer {
    fn sessions() -> &'static Connections<Self> {
        &SESSIONS
    }

    fn network() -> &'static NetworkProfile {
        &crate::transport::NETWORK
    }

    fn local_display() -> Result<LocalDisplayInfo> {
        crate::media::detect_local_display()
    }

    fn network_events() -> impl NetworkEvents<Path: Sync> + 'static {
        ConnectionEvents::new()
    }

    async fn connect_signal(
        room: RealtimeTicket,
        cancel: &CancellationToken,
    ) -> Result<SignalSession> {
        PROFILE.connect(room, SignalRole::Controller, cancel, None).await
    }

    async fn create(
        servers: Vec<IceServer>,
        transport: TransportChoice,
        profile: ConnectionMediaProfile,
    ) -> Result<Self> {
        channels::connect(servers, transport, profile).await
    }

    fn media_support(profile: ConnectionMediaProfile, hdr_requested: bool) -> Result<MediaSupport> {
        Ok(MediaSupport {
            decoders: crate::media::decoder::detect_native_decoder_support(profile)?,
            display_hdr: hdr_requested && crate::features::stream_control::any_hdr(),
        })
    }
}
