use crate::i18n::t;
use anyhow::{Context, Result, ensure};

/// A host address typed by the user: `name-or-ip[:port]`, IPv6 in brackets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
}

impl Target {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(!text.is_empty(), "{}", t().session.address_required);
        ensure!(
            !text.contains("://") && !text.contains('/'),
            "{}",
            t().session.address_format
        );
        let default = farwing_protocol::direct::DEFAULT_PORT;
        if let Some(rest) = text.strip_prefix('[') {
            let (host, tail) = rest
                .split_once(']')
                .context(t().session.ipv6_missing_bracket)?;
            host.parse::<std::net::Ipv6Addr>()
                .context(t().session.ipv6_invalid)?;
            let port = match tail.strip_prefix(':') {
                Some(port) => port.parse().context(t().session.port_invalid)?,
                None if tail.is_empty() => default,
                None => anyhow::bail!("{}", t().session.ipv6_address_format),
            };
            ensure!(port != 0, "{}", t().session.port_invalid);
            return Ok(Self {
                host: host.to_owned(),
                port,
            });
        }
        if text.parse::<std::net::Ipv6Addr>().is_ok() {
            return Ok(Self {
                host: text.to_owned(),
                port: default,
            });
        }
        let (host, port) = match text.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().context(t().session.port_invalid)?),
            None => (text, default),
        };
        ensure!(port != 0, "{}", t().session.port_invalid);
        ensure!(
            !host.is_empty()
                && host.len() <= 253
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_'),
            "{}",
            t().session.host_name_invalid
        );
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse() {
        let port = farwing_protocol::direct::DEFAULT_PORT;
        assert_eq!(
            Target::parse("192.168.1.5").unwrap(),
            Target {
                host: "192.168.1.5".into(),
                port
            }
        );
        assert_eq!(
            Target::parse("pc.example.com:3000").unwrap(),
            Target {
                host: "pc.example.com".into(),
                port: 3000
            }
        );
        assert_eq!(
            Target::parse("[fe80::1]:40000").unwrap(),
            Target {
                host: "fe80::1".into(),
                port: 40000
            }
        );
        assert_eq!(Target::parse("::1").unwrap().port, port);
        assert_eq!(
            Target::parse("[::1]").unwrap().to_string(),
            format!("[::1]:{port}")
        );
        assert!(Target::parse("http://x").is_err());
        assert!(Target::parse("a b").is_err());
        assert!(Target::parse("host:0").is_err());
        assert!(Target::parse("[::1]:0").is_err());
    }
}
