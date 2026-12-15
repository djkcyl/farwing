use super::{group, send};
use crate::transport::direct::LocalDevice;
use anyhow::{Context, Result};
use farwing_protocol::direct::{self as wire, lan};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;

/// How often the responder joins adapters that came up. It never announces
/// itself unasked: it only answers queries from local networks.
const ADAPTER_INTERVAL: Duration = Duration::from_secs(30);

/// What a host announces, if it currently accepts connections.
pub(crate) trait Announcer: Send + Sync {
    fn announcement(&self) -> Option<(LocalDevice, u16, Vec<String>)>;
}

/// Queries are answered only from private, link-local and loopback
/// addresses: discovery is for the local network.
fn local_network(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

fn announce(local: &LocalDevice, port: u16, methods: Vec<String>, nonce: &str) -> lan::Announce {
    let mut announce = lan::Announce {
        t: lan::ANNOUNCE.into(),
        v: farwing_protocol::PROTOCOL_VERSION,
        device_id: local.identity.device_id.clone(),
        name: local.name.clone(),
        platform: crate::product::PLATFORM,
        version: String::new(),
        public_key: local.identity.public_key(),
        port,
        udp_port: port,
        methods,
        ts: chrono::Utc::now().timestamp(),
        nonce: nonce.to_owned(),
        sig: String::new(),
    };
    announce.sig = local.identity.sign(&announce.signed_bytes());
    announce
}

/// A host's discovery socket and its announcements.
pub(crate) struct Responder {
    cancel: CancellationToken,
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Responder {
    pub(crate) fn start(
        source: Arc<dyn Announcer>,
        cancel: CancellationToken,
    ) -> Option<Self> {
        let socket = match responder_socket() {
            Ok(socket) => socket,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "LAN discovery unavailable");
                return None;
            }
        };
        let task_cancel = cancel.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(ADAPTER_INTERVAL);
            let mut buffer = vec![0u8; 2048];
            let mut joined = Vec::new();
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    _ = tick.tick() => join_lan_adapters(&socket, &mut joined),
                    received = socket.recv_from(&mut buffer) => {
                        let Ok((length, from)) = received else { continue };
                        if !local_network(from.ip()) {
                            continue;
                        }
                        let Ok(query) = serde_json::from_slice::<lan::Query>(&buffer[..length]) else { continue };
                        if query.t != lan::QUERY || query.nonce.len() > 64 {
                            continue;
                        }
                        if let Some((local, port, methods)) = source.announcement() {
                            send(&socket, &announce(&local, port, methods, &query.nonce), from).await;
                        }
                    }
                }
            }
        });
        tracing::info!(port = wire::DISCOVERY_PORT, "LAN discovery responder started");
        Some(Self { cancel })
    }
}

/// The group joined only on the default interface is not received on the
/// LAN when a VPN or proxy adapter holds the default route. Adapters that
/// come up later are joined on the next announcement.
fn join_lan_adapters(socket: &UdpSocket, joined: &mut Vec<Ipv4Addr>) {
    let socket = socket2::SockRef::from(socket);
    for address in crate::platform::network::lan_ipv4_addresses() {
        if joined.contains(&address) {
            continue;
        }
        match socket.join_multicast_v4(&group(), &address) {
            Ok(()) => joined.push(address),
            Err(error) => tracing::debug!(%error, %address, "LAN discovery group not joined"),
        }
    }
}

fn responder_socket() -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Several profiles on one machine share the discovery port.
    socket.set_reuse_address(true)?;
    socket.bind(&SockAddr::from(SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        wire::DISCOVERY_PORT,
    )))
    .with_context(|| (crate::i18n::t().session.lan_discovery_port_failed)(wire::DISCOVERY_PORT))?;
    socket.join_multicast_v4(&group(), &Ipv4Addr::UNSPECIFIED)?;
    socket.set_multicast_loop_v4(true)?;
    socket.set_multicast_ttl_v4(1)?;
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(socket.into())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcements_are_signed() {
        let key = farwing_protocol::crypto::DeviceKey::generate();
        let local = LocalDevice::from_identity(
            crate::account::api::ClientIdentity::new("c", "", &key.seed()).unwrap(),
            "PC".into(),
        )
        .unwrap();
        let message = announce(&local, 28890, vec!["paired".into()], "n");
        assert_eq!(message.platform, crate::product::PLATFORM);
        assert!(message.version.is_empty());
        assert!(serde_json::to_vec(&message).unwrap().len() <= wire::MAX_DISCOVERY_BYTES);
        farwing_protocol::crypto::verify(&message.public_key, &message.signed_bytes(), &message.sig)
            .unwrap();
        let mut forged = message.clone();
        forged.port = 1;
        assert!(
            farwing_protocol::crypto::verify(&forged.public_key, &forged.signed_bytes(), &forged.sig)
                .is_err()
        );
    }
}
