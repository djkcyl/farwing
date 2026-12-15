//! Default routes, LAN addresses and network change notifications on Windows.
#[cfg(feature = "controller")]
use super::host_lifecycle::{RESUMED, watch_resume};
use anyhow::Result;
use farwing_net::nat::Network;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use windows::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, HANDLE},
    NetworkManagement::IpHelper::*,
    Networking::WinSock::AF_INET,
};

/// The current default route, from the system's best route towards a public
/// address. Nothing is sent.
pub(crate) fn current() -> Option<Network> {
    use windows::Win32::Networking::WinSock::SOCKADDR_INET;
    unsafe {
        let mut destination: SOCKADDR_INET = std::mem::zeroed();
        destination.Ipv4.sin_family = AF_INET;
        destination.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes([8, 8, 8, 8]);
        let mut route: MIB_IPFORWARD_ROW2 = std::mem::zeroed();
        let mut source: SOCKADDR_INET = std::mem::zeroed();
        GetBestRoute2(None, 0, None, &destination, 0, &mut route, &mut source)
            .ok()
            .ok()?;
        if source.si_family != AF_INET {
            return None;
        }
        let local = Ipv4Addr::from(source.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes());
        let gateway = (route.NextHop.si_family == AF_INET)
            .then(|| Ipv4Addr::from(route.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()))
            .filter(|ip| !ip.is_unspecified());
        (!local.is_unspecified() && !local.is_loopback()).then_some(Network { local, gateway })
    }
}

/// Source address of the best IPv6 route towards a public address.
fn ipv6_source() -> Option<Ipv6Addr> {
    use windows::Win32::Networking::WinSock::{AF_INET6, SOCKADDR_INET};
    unsafe {
        let mut destination: SOCKADDR_INET = std::mem::zeroed();
        destination.Ipv6.sin6_family = AF_INET6;
        destination.Ipv6.sin6_addr.u.Byte =
            "2001:4860:4860::8888".parse::<Ipv6Addr>().ok()?.octets();
        let mut route: MIB_IPFORWARD_ROW2 = std::mem::zeroed();
        let mut source: SOCKADDR_INET = std::mem::zeroed();
        GetBestRoute2(None, 0, None, &destination, 0, &mut route, &mut source)
            .ok()
            .ok()?;
        if source.si_family != AF_INET6 {
            return None;
        }
        let local = Ipv6Addr::from(source.Ipv6.sin6_addr.u.Byte);
        (!local.is_unspecified() && !local.is_loopback()).then_some(local)
    }
}

/// The paths a session can use: the IPv4 default route and the IPv6 source
/// address. Interface, route and address notifications are frequent (VPN and
/// virtual adapters, address lifetimes); only a change here moves sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    ipv4: Option<Network>,
    ipv6: Option<Ipv6Addr>,
}

pub(crate) fn fingerprint() -> Fingerprint {
    Fingerprint {
        ipv4: current(),
        ipv6: ipv6_source(),
    }
}

/// This machine's IPv4 addresses on its LAN: Ethernet and Wi-Fi adapters
/// that are up and have a gateway (virtual and tunnel adapters are left
/// out), to tell a direct peer where to connect.
pub(crate) fn lan_ipv4_addresses() -> Vec<Ipv4Addr> {
    use windows::Win32::Networking::WinSock::SOCKADDR_IN;
    let mut size = 16 * 1024u32;
    for _ in 0..3 {
        let mut storage = vec![0u64; (size as usize).div_ceil(8)];
        let start = storage.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let code = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_INET.0),
                GAA_FLAG_INCLUDE_GATEWAYS,
                None,
                Some(start),
                &mut size,
            )
        };
        if code == ERROR_BUFFER_OVERFLOW.0 && size <= 1024 * 1024 {
            continue;
        }
        if code != 0 {
            return Vec::new();
        }
        let mut addresses = Vec::new();
        let mut next = start;
        while !next.is_null() {
            let adapter = unsafe { &*next };
            next = adapter.Next;
            if !matches!(adapter.IfType, 6 | 71)
                || adapter.OperStatus != windows::Win32::NetworkManagement::Ndis::IfOperStatusUp
                || adapter.FirstGatewayAddress.is_null()
            {
                continue;
            }
            let mut unicast = adapter.FirstUnicastAddress;
            while !unicast.is_null() {
                let entry = unsafe { &*unicast };
                unicast = entry.Next;
                let socket = entry.Address.lpSockaddr;
                if socket.is_null() || unsafe { (*socket).sa_family } != AF_INET {
                    continue;
                }
                let v4 = unsafe { &*socket.cast::<SOCKADDR_IN>() };
                let ip = Ipv4Addr::from(u32::from_be(unsafe { v4.sin_addr.S_un.S_addr }));
                if !ip.is_loopback() && !ip.is_link_local() && !addresses.contains(&ip) {
                    addresses.push(ip);
                }
            }
        }
        return addresses;
    }
    Vec::new()
}

#[cfg(feature = "controller")]
pub(crate) struct ConnectionEvents {
    changes: Arc<Changes>,
    watcher: Option<Watcher>,
}

#[cfg(feature = "controller")]
impl ConnectionEvents {
    pub(crate) fn new() -> Self {
        watch_resume();
        let changes = Arc::new(Changes::default());
        let watcher = Watcher::new(changes.clone()).ok();
        Self { changes, watcher }
    }

    pub(crate) fn path(&self) -> Option<Fingerprint> {
        self.watcher.as_ref().map(|_| fingerprint())
    }

    pub(crate) async fn next(&mut self) -> farwing_client_core::session::signal::ice::NetworkEvent {
        use farwing_client_core::session::signal::ice::NetworkEvent;
        tokio::select! {
            _ = RESUMED.notified() => NetworkEvent::Resume,
            _ = self.changes.notify.notified(), if self.watcher.is_some() => NetworkEvent::Route,
        }
    }
}

#[derive(Default)]
pub(crate) struct Changes {
    pub revision: AtomicU64,
    pub notify: tokio::sync::Notify,
}
impl Changes {
    fn changed(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.notify.notify_one();
    }
}
pub(crate) struct Watcher {
    handles: Vec<HANDLE>,
    context: Option<Box<Arc<Changes>>>,
}
// MIB registrations can be cancelled on a different thread; callback context stays boxed.
unsafe impl Send for Watcher {}
impl Watcher {
    pub fn new(changes: Arc<Changes>) -> Result<Self> {
        let mut watcher = Self {
            handles: Vec::new(),
            context: Some(Box::new(changes)),
        };
        let context = (watcher.context.as_deref().unwrap() as *const Arc<Changes>).cast();
        unsafe {
            let mut h = HANDLE::default();
            NotifyIpInterfaceChange(
                AF_INET,
                Some(interface_changed),
                Some(context),
                false,
                &mut h,
            )
            .ok()?;
            watcher.handles.push(h);
            let mut h = HANDLE::default();
            NotifyUnicastIpAddressChange(
                AF_INET,
                Some(address_changed),
                Some(context),
                false,
                &mut h,
            )
            .ok()?;
            watcher.handles.push(h);
            let mut h = HANDLE::default();
            NotifyRouteChange2(AF_INET, Some(route_changed), context, false, &mut h).ok()?;
            watcher.handles.push(h);
        }
        Ok(watcher)
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        let mut failed = false;
        for h in self.handles.drain(..) {
            if unsafe { CancelMibChangeNotify2(h) }.ok().is_err() {
                failed = true;
            }
        }
        if failed {
            // Never free memory that an OS callback may still reference.
            if let Some(context) = self.context.take() {
                let _ = Box::leak(context);
            }
            tracing::warn!(
                "network notification cancellation failed; callback context retained until exit"
            );
        }
    }
}
unsafe fn changed(p: *const core::ffi::c_void) {
    if !p.is_null() {
        unsafe {
            (&*p.cast::<Arc<Changes>>()).changed();
        }
    }
}
unsafe extern "system" fn interface_changed(
    p: *const core::ffi::c_void,
    _: *const MIB_IPINTERFACE_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    unsafe {
        changed(p);
    }
}
unsafe extern "system" fn address_changed(
    p: *const core::ffi::c_void,
    _: *const MIB_UNICASTIPADDRESS_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    unsafe {
        changed(p);
    }
}
unsafe extern "system" fn route_changed(
    p: *const core::ffi::c_void,
    _: *const MIB_IPFORWARD_ROW2,
    _: MIB_NOTIFICATION_TYPE,
) {
    unsafe {
        changed(p);
    }
}
