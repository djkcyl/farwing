//! LAN discovery (`docs/protocol/v2-design.md` §12.4): hosts announce
//! themselves on an IPv4 multicast group and answer queries; controllers
//! query by multicast and broadcast and collect signed announcements.
use farwing_protocol::direct as wire;
use std::net::{Ipv4Addr, SocketAddr};
use tokio::net::UdpSocket;

#[cfg(feature = "controller")]
mod query;
#[cfg(feature = "controller")]
pub(crate) use query::discover;
#[cfg(feature = "desktop")]
pub(crate) use query::Found;
#[cfg(all(windows, feature = "host"))]
mod responder;
#[cfg(all(windows, feature = "host"))]
pub(crate) use responder::{Announcer, Responder};

fn group() -> Ipv4Addr {
    let [a, b, c, d] = wire::DISCOVERY_GROUP;
    Ipv4Addr::new(a, b, c, d)
}

async fn send(socket: &UdpSocket, message: &impl serde::Serialize, to: SocketAddr) {
    let Ok(bytes) = serde_json::to_vec(message) else { return };
    if bytes.len() > wire::MAX_DISCOVERY_BYTES {
        tracing::warn!(bytes = bytes.len(), "LAN discovery message too large");
        return;
    }
    if let Err(error) = socket.send_to(&bytes, to).await {
        tracing::debug!(%error, %to, "LAN discovery send failed");
    }
}
