//! Port forwarding v2 frames (`docs/protocol/v2-design.md` §9): `PORT` on the
//! tunnel channel carries stream control and TCP data, `PORT_DGRAM` on the
//! unordered, unreliable dgram channel carries UDP datagrams, and `FLOW`
//! grants per-stream credit for TCP data.

use crate::i18n::t;
use crate::protocol::peer::{self, FrameType};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use prost::Message as _;

/// Largest TCP payload of one `PORT` data message.
pub const DATA_LIMIT: usize = 64 * 1024 - 64;
/// Largest UDP payload (IPv4 maximum).
pub const DATAGRAM_LIMIT: usize = 65_507;
const HOST_LIMIT: usize = 253;

pub mod proto {
    pub const TCP: i32 = 1;
    pub const UDP: i32 = 2;
}

/// Outcome of an `Open` and reason of a `Reset`.
pub mod code {
    pub const OK: i32 = 0;
    pub const REFUSED: i32 = 1;
    pub const UNREACHABLE: i32 = 2;
    pub const FORBIDDEN: i32 = 3;
    pub const TIMEOUT: i32 = 4;
    pub const DNS_FAILED: i32 = 5;
    /// Too many streams, or a protocol violation.
    pub const LIMIT: i32 = 6;
    pub const PROTOCOL: i32 = 7;
    /// The forwarding ended normally on one side (closed, cancelled).
    pub const CLOSED: i32 = 8;
    /// The target resolves only to addresses that are never connected to
    /// (unspecified, multicast, broadcast).
    pub const NOT_UNICAST: i32 = 9;
    /// The host's owner turned port forwarding off.
    pub const TURNED_OFF: i32 = 10;
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PortMessage {
    #[prost(oneof = "Body", tags = "1, 2, 3, 4, 5")]
    pub body: Option<Body>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Body {
    /// Controller → host: connect to `host:port`. The controller allocates
    /// the stream number; the host resolves names itself.
    #[prost(message, tag = "1")]
    Open(Open),
    #[prost(message, tag = "2")]
    OpenResult(OpenResult),
    #[prost(message, tag = "3")]
    Data(Data),
    /// This side will send no more data on the stream (TCP half-close).
    #[prost(uint32, tag = "4")]
    ShutdownWrite(u32),
    #[prost(message, tag = "5")]
    Reset(Reset),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Open {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    /// One of [`proto`].
    #[prost(int32, tag = "2")]
    pub proto: i32,
    #[prost(string, tag = "3")]
    pub host: String,
    #[prost(uint32, tag = "4")]
    pub port: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct OpenResult {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    /// One of [`code`]; the receiver words it.
    #[prost(int32, tag = "2")]
    pub code: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Data {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(bytes = "bytes", tag = "2")]
    pub data: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Reset {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    /// One of [`code`]; the receiver words it.
    #[prost(int32, tag = "2")]
    pub code: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Datagram {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(bytes = "bytes", tag = "2")]
    pub data: Bytes,
}

impl Body {
    pub fn stream(&self) -> u32 {
        match self {
            Self::Open(open) => open.stream,
            Self::OpenResult(result) => result.stream,
            Self::Data(data) => data.stream,
            Self::ShutdownWrite(stream) => *stream,
            Self::Reset(reset) => reset.stream,
        }
    }
}

impl Open {
    /// Check the request before anything is resolved or connected.
    pub fn validate(&self) -> Result<()> {
        ensure!(self.stream != 0, "{}", t().features.mapping_invalid_stream);
        ensure!(
            matches!(self.proto, proto::TCP | proto::UDP),
            "{}",
            t().features.mapping_unsupported_protocol
        );
        ensure!(
            (1..=65535).contains(&self.port),
            "{}",
            t().features.mapping_invalid_target_port
        );
        let host = self.host.trim();
        ensure!(
            !host.is_empty()
                && host.len() <= HOST_LIMIT
                && host.bytes().all(|b| b.is_ascii_alphanumeric()
                    || matches!(b, b'.' | b'-' | b':' | b'_' | b'[' | b']')),
            "{}",
            t().features.mapping_invalid_target_address
        );
        Ok(())
    }
}

pub fn encode(body: Body) -> Vec<u8> {
    peer::message(FrameType::Port, &PortMessage { body: Some(body) })
}

/// The body of a `PORT` frame, or `None` for other frames.
pub fn decode(bytes: &[u8]) -> Result<Option<Body>> {
    let Some(body) = peer::body_of(FrameType::Port, bytes) else {
        return Ok(None);
    };
    ensure!(
        body.len() <= DATA_LIMIT + 256,
        "{}",
        t().features.mapping_message_too_large
    );
    let message = PortMessage::decode(body).context(t().features.mapping_invalid_message)?;
    let body = message.body.context(t().features.mapping_empty_message)?;
    if let Body::Data(data) = &body {
        ensure!(
            data.data.len() <= DATA_LIMIT,
            "{}",
            t().features.mapping_data_too_large
        );
    }
    Ok(Some(body))
}

pub fn encode_datagram(stream: u32, data: Bytes) -> Vec<u8> {
    peer::message(FrameType::PortDatagram, &Datagram { stream, data })
}

pub fn decode_datagram(bytes: &[u8]) -> Result<Option<Datagram>> {
    let Some(body) = peer::body_of(FrameType::PortDatagram, bytes) else {
        return Ok(None);
    };
    let datagram = Datagram::decode(body).context(t().features.mapping_invalid_datagram)?;
    ensure!(
        datagram.stream != 0 && datagram.data.len() <= DATAGRAM_LIMIT,
        "{}",
        t().features.mapping_invalid_datagram
    );
    Ok(Some(datagram))
}

pub fn encode_flow(stream: u32, credit: u64) -> Vec<u8> {
    peer::message(
        FrameType::Flow,
        &crate::transport::transfer::Flow {
            channel: crate::transport::transfer::channel::TUNNEL,
            stream,
            credit,
            kind: 0,
        },
    )
}

/// A tunnel `FLOW` frame, or `None` for other frames.
pub fn decode_flow(bytes: &[u8]) -> Result<Option<crate::transport::transfer::Flow>> {
    let Some(body) = peer::body_of(FrameType::Flow, bytes) else {
        return Ok(None);
    };
    let flow = crate::transport::transfer::Flow::decode(body)
        .context(t().features.mapping_invalid_flow)?;
    Ok((flow.channel == crate::transport::transfer::channel::TUNNEL).then_some(flow))
}

/// Human-readable outcome of an `Open`, or reason of a `Reset`.
pub fn describe(code: i32) -> String {
    let text = &t().features;
    match code {
        code::OK => text.mapping_succeeded,
        code::REFUSED => text.mapping_target_refused,
        code::UNREACHABLE => text.mapping_target_unreachable,
        code::FORBIDDEN => text.mapping_host_forbidden,
        code::TIMEOUT => text.mapping_target_timeout,
        code::DNS_FAILED => text.mapping_target_unresolved,
        code::LIMIT => text.mapping_host_limit,
        code::PROTOCOL => text.mapping_protocol_error,
        code::CLOSED => text.mapping_closed,
        code::NOT_UNICAST => text.mapping_target_not_unicast,
        code::TURNED_OFF => text.mapping_host_turned_off,
        _ => text.mapping_target_failed,
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_round_trip_and_validation() {
        let open = Open {
            stream: 7,
            proto: proto::TCP,
            host: "nas.local".into(),
            port: 445,
        };
        open.validate().unwrap();
        let bytes = encode(Body::Open(open.clone()));
        assert_eq!(decode(&bytes).unwrap(), Some(Body::Open(open.clone())));
        assert!(
            Open {
                port: 0,
                ..open.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            Open {
                host: "a b".into(),
                ..open.clone()
            }
            .validate()
            .is_err()
        );
        assert!(Open { proto: 9, ..open }.validate().is_err());
    }

    #[test]
    fn datagrams_and_flow_round_trip() {
        let bytes = encode_datagram(3, Bytes::from_static(b"ping"));
        let datagram = decode_datagram(&bytes).unwrap().unwrap();
        assert_eq!((datagram.stream, &datagram.data[..]), (3, &b"ping"[..]));
        let flow = decode_flow(&encode_flow(3, 1 << 20)).unwrap().unwrap();
        assert_eq!((flow.stream, flow.credit), (3, 1 << 20));
        assert!(decode(&bytes).unwrap().is_none());
    }
}
