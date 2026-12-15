use std::net::IpAddr;
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;

pub fn connection_route(
    local_type: RTCIceCandidateType,
    local_address: &str,
    remote_type: RTCIceCandidateType,
    remote_address: &str,
) -> &'static str {
    if local_type == RTCIceCandidateType::Relay || remote_type == RTCIceCandidateType::Relay {
        "relay"
    } else if (private_route_address(local_address) && private_route_address(remote_address))
        || (local_type == RTCIceCandidateType::Host
            && remote_type == RTCIceCandidateType::Host
            && same_global_ipv6_prefix(local_address, remote_address))
    {
        "LAN"
    } else {
        // Public host/host IPv6 requires the same global /64.
        // Candidate origin alone never establishes LAN.
        "P2P"
    }
}

fn same_global_ipv6_prefix(local: &str, remote: &str) -> bool {
    let (Ok(local), Ok(remote)) = (
        local.parse::<std::net::Ipv6Addr>(),
        remote.parse::<std::net::Ipv6Addr>(),
    ) else {
        return false;
    };
    let local = local.octets();
    let remote = remote.octets();
    local[0] & 0xe0 == 0x20 && remote[0] & 0xe0 == 0x20 && local[..8] == remote[..8]
}

fn private_route_address(address: &str) -> bool {
    let Ok(address) = address.parse::<IpAddr>() else {
        return false;
    };
    match address {
        IpAddr::V4(address) => {
            address.is_private()
                || address.is_link_local()
                || address.is_loopback()
                || address.octets()[0] == 0
                || address.octets()[0] >= 224
        }
        IpAddr::V6(address) => {
            address.is_loopback()
                || address.is_unspecified()
                || address.is_multicast()
                || address.is_unicast_link_local()
                || address.segments()[0] & 0xfe00 == 0xfc00
                || address
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_private() || v4.is_link_local() || v4.is_loopback())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RTCIceCandidateType::{Host, Relay, Srflx};

    #[test]
    fn relayed_candidates_take_precedence_over_private_addresses() {
        assert_eq!(
            connection_route(Host, "192.168.1.1", Host, "10.0.0.1"),
            "LAN"
        );
        assert_eq!(
            connection_route(Relay, "192.168.1.1", Host, "10.0.0.1"),
            "relay"
        );
        assert_eq!(
            connection_route(Host, "192.168.1.1", Relay, "10.0.0.1"),
            "relay"
        );
    }

    #[test]
    fn global_ipv6_is_local_only_for_host_candidates_in_the_same_prefix() {
        let local = "2001:db8:1:2::1";
        let remote = "2001:db8:1:2::2";
        assert_eq!(connection_route(Host, local, Host, remote), "LAN");
        assert_eq!(connection_route(Host, local, Srflx, remote), "P2P");
        assert_eq!(
            connection_route(Host, local, Host, "2001:db8:1:3::1"),
            "P2P"
        );
    }
}
