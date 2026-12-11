use super::*;
use winapi::shared::ifdef::{IfOperStatusDown, IF_OPER_STATUS};
use winapi::um::iptypes::IP_ADAPTER_UNICAST_ADDRESS_LH;

#[test]
fn test_collect_adapters_keeps_virtual_ethernet() {
    for description in [
        "Parallels VirtIO Ethernet Adapter",
        "VMware VMXNET3 Ethernet Adapter",
        "Microsoft Hyper-V Network Adapter",
        "VirtualBox Host-Only Ethernet Adapter",
        "VMnet Adapter",
        "QEMU VirtIO Ethernet Adapter",
        "Intel Ethernet Adapter",
    ] {
        let interfaces = collect_ipv4_adapter(description, IfOperStatusUp);
        assert_eq!(interfaces.len(), 1, "{description}");
        assert_eq!(interfaces[0].addr, Some("192.0.2.2:0".parse().unwrap()));
        assert_eq!(interfaces[0].mask, Some("255.255.255.0:0".parse().unwrap()));
        assert_eq!(interfaces[0].kind, Kind::Ipv4);
        assert_eq!(interfaces[0].adapter_type, 1);
    }
}

#[test]
fn test_collect_adapters_skips_down_adapters() {
    assert!(collect_ipv4_adapter("Parallels VirtIO Ethernet Adapter", IfOperStatusDown).is_empty());
}

fn collect_ipv4_adapter(description: &str, status: IF_OPER_STATUS) -> Vec<Interface> {
    let mut description = description
        .encode_utf16()
        .chain(Some(0))
        .collect::<Vec<_>>();
    unsafe {
        let mut address: SOCKADDR_IN = mem::zeroed();
        address.sin_family = AF_INET as u16;
        *address.sin_addr.S_un.S_addr_mut() = u32::from_ne_bytes([192, 0, 2, 2]);
        let mut unicast: IP_ADAPTER_UNICAST_ADDRESS_LH = mem::zeroed();
        unicast.Address = SOCKET_ADDRESS {
            lpSockaddr: (&mut address as *mut SOCKADDR_IN).cast(),
            iSockaddrLength: mem::size_of::<SOCKADDR_IN>() as i32,
        };
        let mut network: SOCKADDR_IN = mem::zeroed();
        network.sin_family = AF_INET as u16;
        *network.sin_addr.S_un.S_addr_mut() = u32::from_ne_bytes([192, 0, 2, 0]);
        let mut prefix: IP_ADAPTER_PREFIX_XP = mem::zeroed();
        prefix.Address = SOCKET_ADDRESS {
            lpSockaddr: (&mut network as *mut SOCKADDR_IN).cast(),
            iSockaddrLength: mem::size_of::<SOCKADDR_IN>() as i32,
        };
        prefix.PrefixLength = 24;
        let mut adapter: IP_ADAPTER_ADDRESSES_LH = mem::zeroed();
        adapter.OperStatus = status;
        adapter.IfType = 6;
        adapter.Description = description.as_mut_ptr();
        adapter.FirstUnicastAddress = &mut unicast;
        adapter.FirstPrefix = &mut prefix;
        collect_adapters(&adapter)
    }
}
