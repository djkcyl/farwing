//! Wake-on-LAN network information and local delivery shared by controllers and relays.
use crate::i18n::t;
use crate::platform::wol as network;
use anyhow::{Result, ensure};
use farwing_protocol::api::WolInfoRequest;
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddrV4};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Target {
    pub mac: [u8; 6],
    pub ip: Ipv4Addr,
    pub prefix: u8,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LanInfo {
    pub mac: String,
    pub inner_ip: String,
    pub subnet_mask: String,
}

impl From<LanInfo> for WolInfoRequest {
    fn from(info: LanInfo) -> Self {
        Self {
            mac: info.mac,
            inner_ip: info.inner_ip,
            subnet_mask: info.subnet_mask,
        }
    }
}

pub(crate) fn mac(value: &str) -> Result<[u8; 6]> {
    ensure!(value.len() <= 17, "MAC长度无效");
    let text = value.replace([':', '-'], "");
    ensure!(
        text.len() == 12 && text.bytes().all(|c| c.is_ascii_hexdigit()),
        "MAC格式无效"
    );
    let mut result = [0; 6];
    for (i, part) in result.iter_mut().enumerate() {
        *part = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)?;
    }
    ensure!(result != [0; 6] && result[0] & 1 == 0, "目标必须是单播MAC");
    Ok(result)
}
pub(crate) fn mask(prefix: u8) -> Ipv4Addr {
    Ipv4Addr::from(u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0))
}
pub(crate) fn valid_ip(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_link_local()
}
impl Target {
    pub fn parse(push: &farwing_protocol::realtime::Envelope) -> Result<Option<Self>> {
        if push.kind != farwing_protocol::realtime::types::WOL_WAKE {
            return Ok(None);
        }
        let target = push
            .data
            .get("target")
            .filter(|v| v.is_object())
            .ok_or_else(|| anyhow::anyhow!("唤醒请求缺少目标"))?;
        let target: farwing_protocol::api::WolTarget = serde_json::from_value(target.clone())
            .map_err(|_| anyhow::anyhow!("唤醒请求网络字段无效"))?;
        Self::from_wire(&target).map(Some)
    }
    /// A target reported by the server (`wol.wake` or a power receipt).
    pub fn from_wire(target: &farwing_protocol::api::WolTarget) -> Result<Self> {
        let field = |value: &str| -> Result<String> {
            ensure!(value.len() <= 64, "唤醒请求网络字段无效");
            Ok(value.to_owned())
        };
        let ip: Ipv4Addr = field(&target.inner_ip)?.parse()?;
        let mask_value: Ipv4Addr = field(&target.subnet_mask)?.parse()?;
        let bits = u32::from(mask_value);
        let prefix = bits.leading_ones() as u8;
        ensure!(
            (1..=30).contains(&prefix) && mask(prefix) == mask_value && valid_ip(ip),
            "唤醒请求IP或子网掩码无效"
        );
        let host = u32::from(ip) & !bits;
        ensure!(host != 0 && host != !bits, "目标不是子网主机地址");
        Ok(Self {
            mac: mac(&field(&target.mac)?)?,
            ip,
            prefix,
        })
    }
    pub fn matches(&self, ip: Ipv4Addr, prefix: u8) -> bool {
        prefix == self.prefix
            && (u32::from(ip) & u32::from(mask(prefix)))
                == (u32::from(self.ip) & u32::from(mask(prefix)))
    }
    pub fn packet(&self) -> [u8; 102] {
        let mut data = [0xff; 102];
        for part in data[6..].chunks_exact_mut(6) {
            part.copy_from_slice(&self.mac);
        }
        data
    }
    pub fn destinations(&self) -> [SocketAddrV4; 6] {
        let broadcast = Ipv4Addr::from(u32::from(self.ip) | !u32::from(mask(self.prefix)));
        [
            SocketAddrV4::new(Ipv4Addr::BROADCAST, 0),
            SocketAddrV4::new(Ipv4Addr::BROADCAST, 7),
            SocketAddrV4::new(Ipv4Addr::BROADCAST, 9),
            SocketAddrV4::new(broadcast, 0),
            SocketAddrV4::new(broadcast, 7),
            SocketAddrV4::new(broadcast, 9),
        ]
    }
}

/// Broadcast a magic packet from this device to a target on one of its own
/// networks (the server found the requester on the target's LAN).
pub(crate) async fn wake_locally(target: &farwing_protocol::api::WolTarget) -> Result<u32> {
    let target = Target::from_wire(target)?;
    let interface = inventory()
        .await?
        .into_iter()
        .find(|i| target.matches(i.ip, i.prefix))
        .ok_or_else(|| anyhow::anyhow!("目标网段与本机网络不匹配"))?;
    let packet = target.packet();
    let destinations = target.destinations();
    let sent = tokio::task::spawn_blocking(move || {
        network::send(&interface, &packet, &destinations, || true)
    })
    .await
    .map_err(|_| anyhow::anyhow!(t().features.wol_send_interrupted))??;
    Ok(sent.sent)
}
pub(crate) async fn inventory() -> Result<Vec<network::Interface>> {
    tokio::task::spawn_blocking(network::inventory)
        .await
        .map_err(|_| anyhow::anyhow!(t().features.wol_network_read_interrupted))?
}

#[cfg(test)]
#[test]
fn registration_and_wake_use_the_same_lan_address() {
    let info = LanInfo {
        mac: "02:00:00:00:00:42".into(),
        inner_ip: "192.0.2.42".into(),
        subnet_mask: "255.255.255.128".into(),
    };
    let request = serde_json::to_value(WolInfoRequest::from(info)).unwrap();
    let wire = serde_json::from_value(request.clone()).unwrap();
    let target = Target::from_wire(&wire).unwrap();
    assert_eq!(target.mac, [2, 0, 0, 0, 0, 0x42]);
    assert!(target.matches(Ipv4Addr::new(192, 0, 2, 1), 25));
    assert!(!target.matches(Ipv4Addr::new(192, 0, 2, 129), 25));
    let push = farwing_protocol::realtime::Envelope::new(
        farwing_protocol::realtime::types::WOL_WAKE,
        serde_json::json!({ "target": request }),
    );
    assert_eq!(Target::parse(&push).unwrap(), Some(target));
}
