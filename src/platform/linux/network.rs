//! Linux route selection, LAN discovery and network change notifications.
use farwing_net::nat::Network;
use std::io;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
#[cfg(feature = "controller")]
use std::net::Ipv6Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use tokio::io::unix::AsyncFd;

/// Let the kernel select the source address without sending a packet.
fn source(bind: &str, destination: &str) -> Option<IpAddr> {
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect(destination).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

pub(crate) fn current() -> Option<Network> {
    let IpAddr::V4(local) = source("0.0.0.0:0", "8.8.8.8:9")? else {
        return None;
    };
    let routes = std::fs::read_to_string("/proc/net/route").ok();
    let gateway = routes.as_deref().and_then(|routes| {
        routes
            .lines()
            .skip(1)
            .filter_map(|line| {
                let mut fields = line.split_ascii_whitespace();
                let destination = fields.nth(1)?;
                let gateway = u32::from_str_radix(fields.next()?, 16).ok()?;
                let flags = u32::from_str_radix(fields.next()?, 16).ok()?;
                let metric = fields.nth(2)?.parse::<u32>().ok()?;
                (destination == "00000000" && gateway != 0 && flags & 3 == 3)
                    .then_some((metric, Ipv4Addr::from(gateway.to_ne_bytes())))
            })
            .min_by_key(|(metric, _)| *metric)
            .map(|(_, gateway)| gateway)
    });
    Some(Network { local, gateway })
}

/// Query each active LAN, even if a VPN owns the default route.
pub(crate) fn lan_ipv4_addresses() -> Vec<Ipv4Addr> {
    let mut addresses = Vec::new();
    let mut first = std::ptr::null_mut();
    // getifaddrs owns the linked list and its socket addresses until freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut first) != 0 {
            return addresses;
        }
        let mut next = first;
        while let Some(interface) = next.as_ref() {
            next = interface.ifa_next;
            let required = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST) as u32;
            if interface.ifa_flags & required != required
                || interface.ifa_addr.is_null()
                || (*interface.ifa_addr).sa_family != libc::AF_INET as libc::sa_family_t
            {
                continue;
            }
            let addr = &*interface.ifa_addr.cast::<libc::sockaddr_in>();
            let ip = Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes());
            if !ip.is_loopback() && !ip.is_link_local() && !addresses.contains(&ip) {
                addresses.push(ip);
            }
        }
        libc::freeifaddrs(first);
    }
    addresses
}

#[derive(Default)]
pub(crate) struct Changes {
    pub(crate) notify: tokio::sync::Notify,
}

pub(crate) struct Watcher(tokio::task::JoinHandle<()>);

impl Watcher {
    pub(crate) fn new(changes: Arc<Changes>) -> io::Result<Self> {
        // Subscribe to kernel notifications only. No route messages are sent.
        let socket = unsafe {
            let fd = libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_ROUTE,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let socket = OwnedFd::from_raw_fd(fd);
            let mut addr: libc::sockaddr_nl = std::mem::zeroed();
            addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            addr.nl_groups = (libc::RTMGRP_LINK
                | libc::RTMGRP_IPV4_IFADDR
                | libc::RTMGRP_IPV6_IFADDR
                | libc::RTMGRP_IPV4_ROUTE
                | libc::RTMGRP_IPV6_ROUTE) as u32;
            if libc::bind(fd, (&raw const addr).cast(), std::mem::size_of_val(&addr) as _) < 0 {
                return Err(io::Error::last_os_error());
            }
            AsyncFd::new(socket)?
        };
        Ok(Self(tokio::spawn(async move {
            while let Ok(mut ready) = socket.readable().await {
                let result = ready.try_io(|fd| {
                    // A change only invalidates the snapshot. Discard the datagram body.
                    let read = unsafe {
                        libc::recv(fd.as_raw_fd(), std::ptr::null_mut(), 0, libc::MSG_TRUNC)
                    };
                    if read < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
                match result {
                    Ok(Ok(())) => changes.notify.notify_one(),
                    Ok(Err(error)) if error.raw_os_error() == Some(libc::ENOBUFS) => {
                        changes.notify.notify_one()
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "network notifications stopped");
                        break;
                    }
                    Err(_) => continue,
                }
            }
        })))
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(feature = "controller")]
pub(crate) type Fingerprint = (Option<Network>, Option<Ipv6Addr>);

#[cfg(feature = "controller")]
pub(crate) struct ConnectionEvents {
    changes: Arc<Changes>,
    watcher: Option<Watcher>,
}

#[cfg(feature = "controller")]
impl ConnectionEvents {
    pub(crate) fn new() -> Self {
        let changes = Arc::new(Changes::default());
        let watcher = Watcher::new(changes.clone())
            .map_err(|error| tracing::debug!(%error, "session without network notifications"))
            .ok();
        Self { changes, watcher }
    }

    pub(crate) fn path(&self) -> Option<Fingerprint> {
        self.watcher.as_ref()?;
        let ipv6 = match source("[::]:0", "[2001:4860:4860::8888]:9") {
            Some(IpAddr::V6(ip)) => Some(ip),
            _ => None,
        };
        Some((current(), ipv6))
    }

    pub(crate) async fn next(&mut self) -> farwing_client_core::session::signal::ice::NetworkEvent {
        self.changes.notify.notified().await;
        farwing_client_core::session::signal::ice::NetworkEvent::Route
    }
}
