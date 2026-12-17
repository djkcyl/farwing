use super::*;
use util::vnet::{net::NetConfig, router::Nic};

#[tokio::test]
async fn test_loopback_only_networks_use_any_addresses() {
    let net = Arc::new(Net::new(Some(NetConfig::default())));
    let mut catalog = NetworkCatalog::default();
    let update = catalog
        .update(
            &net,
            &None,
            &None,
            &[NetworkType::Udp4, NetworkType::Udp6],
            false,
        )
        .await
        .unwrap();

    assert_eq!(update.interfaces.len(), 2);
    assert_eq!(update.interfaces[0].ip, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    assert_eq!(update.interfaces[1].ip, IpAddr::V6(Ipv6Addr::UNSPECIFIED));
    for interface in update.interfaces.iter() {
        assert_eq!(interface.name, "any");
        assert_eq!(interface.adapter_type, 32);
        assert_eq!(interface.network_id, 0);
        assert_eq!(interface.network_preference, 0);
    }
}

#[tokio::test]
async fn test_fallback_respects_requested_address_family() {
    let catalog = catalog_with_addresses(&["192.0.2.2/24"]).await;
    let interfaces = catalog.select(&None, &None, &[NetworkType::Udp6], false, None, None);
    assert_eq!(interfaces.len(), 1);
    assert_eq!(interfaces[0].ip, IpAddr::V6(Ipv6Addr::UNSPECIFIED));
    assert!(catalog
        .select(&None, &None, &[], false, None, None)
        .is_empty());
}

#[tokio::test]
async fn test_fallback_respects_explicit_filters() {
    let catalog = catalog_with_addresses(&[]).await;
    let types = [NetworkType::Udp4, NetworkType::Udp6];
    let interface_filter: Option<InterfaceFilterFn> = Some(Box::new(|name| name != "any"));
    assert!(catalog
        .select(&interface_filter, &None, &types, false, None, None)
        .is_empty());

    let ip_filter: Option<IpFilterFn> = Some(Box::new(|ip| !ip.is_unspecified()));
    assert!(catalog
        .select(&None, &ip_filter, &types, false, None, None)
        .is_empty());

    let ipv6_only: Option<IpFilterFn> = Some(Box::new(|ip| ip.is_ipv6()));
    let interfaces = catalog.select(&None, &ipv6_only, &types, false, None, None);
    assert_eq!(interfaces.len(), 1);
    assert_eq!(interfaces[0].ip, IpAddr::V6(Ipv6Addr::UNSPECIFIED));
}

#[tokio::test]
async fn test_usable_networks_do_not_use_any_addresses() {
    let catalog = catalog_with_addresses(&["192.0.2.2/24"]).await;
    let interfaces = catalog.select(&None, &None, &[NetworkType::Udp4], false, None, None);
    assert_eq!(interfaces.len(), 1);
    assert_eq!(interfaces[0].name, "eth0");
    assert_eq!(interfaces[0].ip, "192.0.2.2".parse::<IpAddr>().unwrap());
    assert_ne!(interfaces[0].network_id, 0);
}

#[tokio::test]
async fn test_explicit_filters_do_not_replace_numbered_networks_with_any() {
    let catalog = catalog_with_addresses(&["192.0.2.2/24"]).await;
    let interface_filter: Option<InterfaceFilterFn> = Some(Box::new(|name| name != "eth0"));
    assert!(catalog
        .select(
            &interface_filter,
            &None,
            &[NetworkType::Udp4],
            false,
            None,
            None
        )
        .is_empty());
    let excluded_ip = "192.0.2.2".parse::<IpAddr>().unwrap();
    let ip_filter: Option<IpFilterFn> = Some(Box::new(move |ip| ip != excluded_ip));
    assert!(catalog
        .select(&None, &ip_filter, &[NetworkType::Udp4], false, None, None)
        .is_empty());
}

#[tokio::test]
async fn test_explicitly_enabled_loopback_does_not_use_any_addresses() {
    let catalog = catalog_with_addresses(&[]).await;
    let interfaces = catalog.select(&None, &None, &[NetworkType::Udp4], true, None, None);
    assert_eq!(interfaces.len(), 1);
    assert_eq!(interfaces[0].name, "lo0");
    assert_eq!(interfaces[0].ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
}

async fn catalog_with_addresses(addresses: &[&str]) -> NetworkCatalog {
    let net = Arc::new(Net::new(Some(NetConfig::default())));
    let Net::VNet(vnet) = net.as_ref() else {
        unreachable!();
    };
    vnet.lock()
        .await
        .add_addrs_to_interface(
            "eth0",
            &addresses
                .iter()
                .map(|address| address.parse().unwrap())
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    let mut catalog = NetworkCatalog::default();
    catalog
        .update(
            &net,
            &None,
            &None,
            &[NetworkType::Udp4, NetworkType::Udp6],
            false,
        )
        .await
        .unwrap();
    catalog
}
