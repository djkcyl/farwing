//! Port rules and status, independent of listeners and platform storage.
#[cfg(feature = "controller")]
use super::wire;
#[cfg(feature = "controller")]
use crate::i18n::t;
#[cfg(feature = "controller")]
use anyhow::{Context, Result, ensure};
#[cfg(feature = "controller")]
use std::net::IpAddr;

#[cfg(feature = "controller")]
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum Protocol {
    #[default]
    Tcp,
    Udp,
}
#[cfg(feature = "controller")]
impl Protocol {
    pub fn label(self) -> &'static str {
        if self == Self::Tcp { "TCP" } else { "UDP" }
    }
}
#[cfg(feature = "controller")]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Rule {
    pub id: u64,
    pub name: String,
    pub local_addr: IpAddr,
    pub local_port: u16,
    /// Host name or address, resolved on the host.
    pub target: String,
    pub remote_port: u16,
    pub enabled: bool,
    #[serde(default)]
    pub protocol: Protocol,
}
#[cfg(feature = "controller")]
impl Rule {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.id != 0, "{}", t().features.mapping_invalid_rule_id);
        ensure!(
            !self.name.trim().is_empty() && self.name.encode_utf16().count() <= 32,
            "{}",
            t().features.mapping_name_length
        );
        ensure!(
            self.local_port != 0 && self.remote_port != 0,
            "{}",
            t().features.mapping_port_range
        );
        wire::Open {
            stream: 1,
            proto: wire::proto::TCP,
            host: self.target.clone(),
            port: u32::from(self.remote_port),
        }
        .validate()
        .context(t().features.mapping_target_format)?;
        Ok(())
    }
}
#[derive(Clone, Default)]
pub enum ProbeStatus {
    #[default]
    Unknown,
    Reachable {
        millis: f64,
        http: bool,
    },
    Unreachable(String),
}
#[derive(Clone, Default)]
pub struct RuleStatus {
    pub listening: bool,
    pub connections: usize,
    pub sent: u64,
    pub received: u64,
    pub error: Option<String>,
    pub probing: bool,
    pub probe: ProbeStatus,
    pub total_sent: u64,
    pub total_received: u64,
    pub send_rate: f64,
    pub receive_rate: f64,
}

#[cfg(all(test, feature = "controller"))]
mod tests {
    use super::*;

    #[test]
    fn rule_targets_may_be_names_or_addresses() {
        let mut rule = Rule {
            id: 1,
            name: "nas".into(),
            local_addr: IpAddr::from([127, 0, 0, 1]),
            local_port: 8080,
            target: "nas.local".into(),
            remote_port: 80,
            enabled: true,
            protocol: Protocol::Tcp,
        };
        rule.validate().unwrap();
        rule.target = "192.168.1.10".into();
        rule.validate().unwrap();
        rule.target = "::1".into();
        rule.validate().unwrap();
        rule.target = "bad host".into();
        assert!(rule.validate().is_err());
    }

    #[test]
    fn stored_rules_with_ip_targets_still_load() {
        let json = r#"{"id":1,"name":"a","local_addr":"127.0.0.1","local_port":1,"target":"10.0.0.1","remote_port":2,"enabled":true}"#;
        let rule: Rule = serde_json::from_str(json).unwrap();
        assert_eq!(rule.target, "10.0.0.1");
    }
}
