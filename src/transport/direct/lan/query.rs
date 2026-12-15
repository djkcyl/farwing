use super::{group, send};
use crate::transport::direct::{Target, sanitize_name};
use anyhow::Result;
use farwing_protocol::direct::{self as wire, lan};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;

/// A host found on the LAN.
#[derive(Clone, Debug)]
pub(crate) struct Found {
    pub announce: lan::Announce,
    /// The address the announcement came from, with the endpoint's port.
    pub address: SocketAddr,
}

impl Found {
    pub(crate) fn target(&self) -> Target {
        Target {
            host: self.address.ip().to_string(),
            port: self.address.port(),
        }
    }
}

fn query_socket(local: Ipv4Addr) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_broadcast(true)?;
    socket.set_multicast_ttl_v4(1)?;
    socket.set_multicast_loop_v4(true)?;
    if !local.is_unspecified() {
        socket.set_multicast_if_v4(&local)?;
    }
    socket.bind(&SockAddr::from(SocketAddrV4::new(local, 0)))?;
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(socket.into())?)
}

/// Query the LAN and collect answers for `wait`. Besides the default route,
/// the query also leaves each LAN adapter from that adapter's address: when
/// a VPN or proxy adapter holds the default route, the query and its answer
/// would otherwise pass through it, and a host would be listed under the
/// adapter's address instead of its LAN address.
pub(crate) async fn discover(wait: Duration) -> Result<Vec<Found>> {
    let mut sockets = vec![(Arc::new(query_socket(Ipv4Addr::UNSPECIFIED)?), false)];
    for address in crate::platform::network::lan_ipv4_addresses() {
        match query_socket(address) {
            Ok(socket) => sockets.push((Arc::new(socket), true)),
            Err(error) => tracing::debug!(%error, %address, "LAN discovery adapter unavailable"),
        }
    }
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let query = lan::Query {
        t: lan::QUERY.into(),
        v: farwing_protocol::PROTOCOL_VERSION,
        nonce: nonce.clone(),
    };
    let send_query = async |sockets: &[(Arc<UdpSocket>, bool)]| {
        for (socket, _) in sockets {
            for destination in [group(), Ipv4Addr::BROADCAST] {
                send(
                    socket,
                    &query,
                    SocketAddr::V4(SocketAddrV4::new(destination, wire::DISCOVERY_PORT)),
                )
                .await;
            }
        }
    };
    send_query(&sockets).await;
    let (answers, mut received) = tokio::sync::mpsc::channel::<(Vec<u8>, SocketAddr, bool)>(64);
    let mut readers = tokio::task::JoinSet::new();
    for (socket, lan) in &sockets {
        let (socket, lan, answers) = (socket.clone(), *lan, answers.clone());
        readers.spawn(async move {
            let mut buffer = vec![0u8; 2048];
            loop {
                let Ok((length, from)) = socket.recv_from(&mut buffer).await else { continue };
                if answers.send((buffer[..length].to_vec(), from, lan)).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(answers);
    // Per host: what it answered, and whether that came over a LAN adapter.
    let mut found = HashMap::<String, (Found, bool)>::new();
    let deadline = tokio::time::Instant::now() + wait;
    let mut resent = false;
    loop {
        let (bytes, from, lan) = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            // A lost query is sent once more halfway.
            _ = tokio::time::sleep(wait / 2), if !resent => {
                resent = true;
                send_query(&sockets).await;
                continue;
            }
            answer = received.recv() => match answer {
                Some(answer) => answer,
                None => break,
            },
        };
        let Ok(announce) = serde_json::from_slice::<lan::Announce>(&bytes) else {
            continue;
        };
        if announce.t != lan::ANNOUNCE
            || announce.nonce != nonce
            || !farwing_protocol::ids::is_device_id(&announce.device_id)
            // The ID is the key's (`docs/access-model.md` §2.1).
            || farwing_protocol::crypto::local_device_id(&announce.public_key).as_deref()
                != Some(announce.device_id.as_str())
            || announce.port == 0
            || farwing_protocol::crypto::verify(&announce.public_key, &announce.signed_bytes(), &announce.sig)
                .is_err()
        {
            continue;
        }
        let mut announce = announce;
        announce.name = sanitize_name(&announce.name);
        let address = SocketAddr::new(from.ip(), announce.port);
        let key = announce.public_key.clone();
        let answer = (Found { announce, address }, lan);
        match found.get(&key) {
            Some((_, true)) => {}
            Some(_) if !lan => {}
            _ => {
                found.insert(key, answer);
            }
        }
    }
    readers.abort_all();
    let mut found: Vec<_> = found.into_values().map(|(found, _)| found).collect();
    found.sort_by(|a, b| a.announce.name.cmp(&b.announce.name));
    Ok(found)
}
