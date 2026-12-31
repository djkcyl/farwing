//! Local delivery for an account-authorized Wake-on-LAN receipt.
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_client_core::features::wol::{LanInfo, Sent, Target, valid_ip};
use farwing_protocol::api::WolTarget;
use nix::sys::socket::{setsockopt, sockopt::BindToDevice};
use std::{
    ffi::OsString,
    io,
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    path::Path,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

struct Adapter {
    name: OsString,
    ip: Ipv4Addr,
    prefix: u8,
    metric: u32,
}

fn inventory() -> io::Result<Vec<Adapter>> {
    let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let mut adapters = Vec::new();
    for (interface, ip) in super::lan_interfaces()? {
        let Some(mask) = interface
            .netmask
            .and_then(|addr| addr.as_sockaddr_in().map(|v| v.ip()))
        else {
            continue;
        };
        let bits = u32::from(mask);
        let prefix = bits.leading_ones();
        let name = interface.interface_name;
        // Virtual links may also support broadcast, but have no backing device in sysfs.
        if !valid_ip(ip)
            || !(1..=30).contains(&prefix)
            || prefix != bits.count_ones()
            || !Path::new("/sys/class/net")
                .join(&name)
                .join("device")
                .exists()
        {
            continue;
        }
        let metric = super::default_routes(&routes)
            .filter(|(iface, _, _)| *iface == name)
            .map(|(_, metric, _)| metric)
            .min()
            .unwrap_or(u32::MAX);
        adapters.push(Adapter {
            name: name.into(),
            ip,
            prefix: prefix as u8,
            metric,
        });
    }
    adapters.sort_by_key(|adapter| adapter.metric);
    Ok(adapters)
}

/// The server checks the requesting device's last registered LAN before
/// including the target in a wake receipt. A controller has no host reporter.
pub(crate) async fn registration() -> Result<LanInfo> {
    tokio::task::spawn_blocking(|| {
        let adapter = inventory()?
            .into_iter()
            .next()
            .context(t().features.wol_no_default_network)?;
        let mac = nix::ifaddrs::getifaddrs()?
            .filter(|interface| interface.interface_name.as_str() == adapter.name)
            .find_map(|interface| {
                let address = interface.address?;
                let link = address.as_link_addr()?;
                if link.halen() == 6 { link.addr() } else { None }
            })
            .context(t().system.wol_adapter_mac_invalid)?;
        Ok(LanInfo::new(mac, adapter.ip, adapter.prefix))
    })
    .await
    .context(t().features.wol_network_read_interrupted)?
}

pub(crate) async fn wake_locally(target: &WolTarget, ended: CancellationToken) -> Result<u32> {
    let target = Target::from_wire(target)?;
    ensure!(!ended.is_cancelled(), "{}", t().system.wol_request_expired);
    let adapters = tokio::task::spawn_blocking(inventory)
        .await
        .context(t().features.wol_network_read_interrupted)??;
    let result = target
        .send(
            adapters,
            |adapter| (adapter.ip, adapter.prefix),
            move |adapter, packet, destinations| {
                let socket =
                    UdpSocket::bind((adapter.ip, 0)).context(t().system.wol_bind_failed)?;
                // Binding the source IP alone does not constrain the limited broadcast route.
                setsockopt(&socket, BindToDevice, &adapter.name)
                    .context(t().system.wol_bind_failed)?;
                socket.set_broadcast(true)?;
                socket.set_write_timeout(Some(Duration::from_millis(500)))?;
                broadcast(packet, destinations, &ended, |data, addr| {
                    socket.send_to(data, addr)
                })
            },
        )
        .await?;
    Ok(result.sent)
}

fn broadcast(
    packet: &[u8; 102],
    destinations: &[SocketAddrV4],
    ended: &CancellationToken,
    mut send: impl FnMut(&[u8], SocketAddrV4) -> io::Result<usize>,
) -> Result<Sent> {
    let mut result = Sent::default();
    for &destination in destinations {
        ensure!(
            !ended.is_cancelled(),
            "{}",
            t().system.wol_request_cancelled
        );
        result.attempted += 1;
        match send(packet, destination) {
            Ok(n) if n == packet.len() => result.sent += 1,
            Ok(_) => tracing::warn!(port = destination.port(), "WoL UDP write was incomplete"),
            Err(error) => tracing::debug!(
                port = destination.port(),
                code = error.raw_os_error(),
                "WoL UDP send failed"
            ),
        }
    }
    ensure!(result.sent > 0, "{}", t().system.wol_send_failed);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_only_complete_writes_and_continue_after_port_errors() {
        let destinations = [0, 7, 9].map(|port| SocketAddrV4::new(Ipv4Addr::BROADCAST, port));
        let result = broadcast(
            &[0; 102],
            &destinations,
            &CancellationToken::new(),
            |packet, addr| match addr.port() {
                0 => Err(io::ErrorKind::InvalidInput.into()),
                7 => Ok(1),
                _ => Ok(packet.len()),
            },
        )
        .unwrap();
        assert_eq!((result.attempted, result.sent), (3, 1));
    }

    #[test]
    fn login_end_stops_remaining_broadcasts() {
        let ended = CancellationToken::new();
        let destinations = [7, 9].map(|port| SocketAddrV4::new(Ipv4Addr::BROADCAST, port));
        let mut writes = Vec::new();
        let result = broadcast(&[0; 102], &destinations, &ended, |packet, addr| {
            writes.push(addr.port());
            ended.cancel();
            Ok(packet.len())
        });
        assert!(result.is_err());
        assert_eq!(writes, [7]);
    }
}
