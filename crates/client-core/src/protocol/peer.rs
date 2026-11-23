//! Farwing Peer Protocol (FPP) glue: frame helpers and the
//! `HELLO` handshake shared by the controller and the host.
//!
//! Every data-channel message is a typed frame (`farwing_protocol::peer`).
//! Feature codecs produce complete frames; channel dispatchers route by frame
//! type, never by sniffing payload contents.

use anyhow::{Result, anyhow};
pub use farwing_protocol::peer::feature;
pub use farwing_protocol::peer::{FrameType, Header, Hello, channel, flags};
use prost::Message as _;

/// Encode a frame without a request ID.
pub fn frame(kind: FrameType, body: &[u8]) -> Vec<u8> {
    farwing_protocol::peer::encode(kind, 0, 0, body)
}

/// Encode a frame carrying a protobuf body.
pub fn message(kind: FrameType, body: &impl prost::Message) -> Vec<u8> {
    framed(kind, 0, 0, body)
}

/// Encode a frame with flags and a request ID carrying a protobuf body.
pub fn framed(kind: FrameType, flags: u8, request_id: u32, body: &impl prost::Message) -> Vec<u8> {
    let mut output = Vec::with_capacity(farwing_protocol::peer::HEADER_LEN + body.encoded_len());
    farwing_protocol::peer::write_header(&mut output, kind as u16, flags, request_id);
    body.encode(&mut output)
        .expect("Vec<u8> has unlimited capacity");
    output
}

/// Largest body of one fragment of a `MORE`-split message (§5.1): frames
/// stay within 64 KiB (§5.3).
pub const FRAGMENT: usize = 64 * 1024 - farwing_protocol::peer::HEADER_LEN;

/// Encode `body` as one frame, or as several with `MORE` set on all but the
/// last when it exceeds [`FRAGMENT`]. Only requests and responses (non-zero
/// `request_id`) may be split.
pub fn fragments(kind: FrameType, flags: u8, request_id: u32, body: &[u8]) -> Vec<Vec<u8>> {
    if body.len() <= FRAGMENT {
        return vec![farwing_protocol::peer::encode(
            kind, flags, request_id, body,
        )];
    }
    debug_assert_ne!(request_id, 0, "pushes are never fragmented");
    let count = body.len().div_ceil(FRAGMENT);
    body.chunks(FRAGMENT)
        .enumerate()
        .map(|(index, part)| {
            let more = if index + 1 < count { flags::MORE } else { 0 };
            farwing_protocol::peer::encode(kind, flags | more, request_id, part)
        })
        .collect()
}

/// Joins `MORE` fragments, keyed by request ID and direction. Fragments of
/// one message arrive in order on an ordered channel; fragments of different
/// messages may interleave.
pub struct Reassembly {
    partial: std::collections::HashMap<(u32, bool), Vec<u8>>,
    limit: usize,
}

impl Reassembly {
    /// `limit`: largest complete message body.
    pub fn new(limit: usize) -> Self {
        Self {
            partial: Default::default(),
            limit,
        }
    }
    /// Feed one frame; returns the whole body once its last fragment arrived.
    pub fn push(&mut self, header: &Header, body: &[u8]) -> Result<Option<Vec<u8>>> {
        let more = header.flags & flags::MORE != 0;
        let key = (header.request_id, header.is_response());
        if !more && !self.partial.contains_key(&key) {
            return Ok(Some(body.to_vec()));
        }
        let text = crate::i18n::t();
        anyhow::ensure!(
            header.request_id != 0,
            "{}",
            text.features.peer_push_fragmented
        );
        if !self.partial.contains_key(&key) {
            anyhow::ensure!(
                self.partial.len() < 16,
                "{}",
                text.features.peer_too_many_partial_messages
            );
        }
        let buffer = self.partial.entry(key).or_default();
        if buffer.len() + body.len() > self.limit {
            self.partial.remove(&key);
            anyhow::bail!("{}", text.features.peer_message_too_large);
        }
        buffer.extend_from_slice(body);
        if more {
            return Ok(None);
        }
        Ok(self.partial.remove(&key))
    }
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.partial.is_empty()
    }
    pub fn clear(&mut self) {
        self.partial.clear();
    }
}

/// A `RESPONSE|ERROR` frame with a [`farwing_protocol::peer::PeerError`]
/// body: `reason` is the feature's key, worded by the receiver.
pub fn error_response(kind: FrameType, request_id: u32, code: &str, reason: &str) -> Vec<u8> {
    framed(
        kind,
        flags::RESPONSE | flags::ERROR,
        request_id,
        &farwing_protocol::peer::PeerError {
            code: code.to_owned(),
            reason: reason.to_owned(),
        },
    )
}

/// The answer to request `request_id`: `body`, or a refusal (code, reason).
pub fn answer(
    kind: FrameType,
    request_id: u32,
    result: std::result::Result<&impl prost::Message, (&str, &str)>,
) -> Vec<u8> {
    match result {
        Ok(body) => framed(kind, flags::RESPONSE, request_id, body),
        Err((code, reason)) => error_response(kind, request_id, code, reason),
    }
}

/// One frame of a feature's type: a push or request (`response` false), a
/// response, or a refusal (`body` is the `PeerError`).
pub struct Received<M> {
    pub request_id: u32,
    pub response: bool,
    pub body: std::result::Result<M, farwing_protocol::peer::PeerError>,
}

/// Decode a frame of type `kind` carrying `M` (at most `limit` bytes of
/// body); `None` for any other frame.
pub fn receive<M: prost::Message + Default>(
    kind: FrameType,
    bytes: &[u8],
    limit: usize,
) -> Result<Option<Received<M>>> {
    let Ok((header, body)) = farwing_protocol::peer::decode(bytes) else {
        return Ok(None);
    };
    if header.kind != kind as u16 {
        return Ok(None);
    }
    anyhow::ensure!(body.len() <= limit, "{kind:?} message too large");
    let body = if header.is_error() {
        Err(farwing_protocol::peer::PeerError::decode(body)?)
    } else {
        Ok(M::decode(body)?)
    };
    Ok(Some(Received {
        request_id: header.request_id,
        response: header.is_response(),
        body,
    }))
}

/// The answer to a request of a type this side does not take; nothing for
/// pushes, responses and non-frames.
pub fn unsupported(bytes: &[u8]) -> Option<Vec<u8>> {
    let (header, _) = farwing_protocol::peer::decode(bytes).ok()?;
    (header.request_id != 0 && !header.is_response()).then(|| {
        let mut frame = Vec::with_capacity(farwing_protocol::peer::HEADER_LEN + 16);
        farwing_protocol::peer::write_header(
            &mut frame,
            header.kind,
            flags::RESPONSE | flags::ERROR,
            header.request_id,
        );
        prost::Message::encode(
            &farwing_protocol::peer::PeerError {
                code: farwing_protocol::peer::error_code::UNSUPPORTED.to_owned(),
                reason: String::new(),
            },
            &mut frame,
        )
        .expect("Vec<u8> has unlimited capacity");
        frame
    })
}

/// A request ID for this side's next request: non-zero, wrapping.
pub fn next_request_id(counter: &std::sync::atomic::AtomicU32) -> u32 {
    loop {
        let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Decode any frame.
pub fn decode(bytes: &[u8]) -> Result<(Header, &[u8])> {
    farwing_protocol::peer::decode(bytes).map_err(|error| anyhow!("{error}"))
}

/// The body of a frame of type `kind`, or `None` when `bytes` is another
/// frame type (or not a frame at all).
pub fn body_of(kind: FrameType, bytes: &[u8]) -> Option<&[u8]> {
    match farwing_protocol::peer::decode(bytes) {
        Ok((header, body)) if header.kind == kind as u16 => Some(body),
        _ => None,
    }
}

/// Whether `bytes` is a frame of one of `kinds`.
pub fn is_type(bytes: &[u8], kinds: &[FrameType]) -> bool {
    farwing_protocol::peer::is_frame(bytes)
        && farwing_protocol::peer::decode(bytes)
            .is_ok_and(|(header, _)| kinds.iter().any(|kind| header.kind == *kind as u16))
}

pub fn hello(features: &[&str]) -> Hello {
    Hello::new(
        crate::product::version(),
        features
            .iter()
            .map(|name| ((*name).to_owned(), 1))
            .collect(),
    )
}

static HELLO_REQUESTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// `HELLO` request.
pub fn hello_request(hello: &Hello) -> Vec<u8> {
    framed(FrameType::Hello, 0, next_request_id(&HELLO_REQUESTS), hello)
}

/// `HELLO|RESPONSE`.
pub fn hello_response(hello: &Hello, request_id: u32) -> Vec<u8> {
    framed(FrameType::Hello, flags::RESPONSE, request_id, hello)
}

/// A decoded peer `HELLO`.
pub struct ReceivedHello {
    pub hello: Hello,
    pub response: bool,
    pub request_id: u32,
}

pub fn decode_hello(bytes: &[u8]) -> Result<Option<ReceivedHello>> {
    let (header, body) = decode(bytes)?;
    if header.frame_type() != Some(FrameType::Hello) {
        return Ok(None);
    }
    let hello = Hello::decode(body)?;
    anyhow::ensure!(
        hello.compatible(),
        "对端 Farwing 协议版本不兼容（{}..={}）",
        hello.min_protocol_version,
        hello.protocol_version
    );
    Ok(Some(ReceivedHello {
        hello,
        response: header.is_response(),
        request_id: header.request_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragments_reassemble_in_order_and_interleaved() {
        let large: Vec<u8> = (0..FRAGMENT * 2 + 100).map(|i| i as u8).collect();
        let first = fragments(FrameType::Clipboard, flags::RESPONSE, 7, &large);
        assert_eq!(first.len(), 3);
        let second = fragments(FrameType::Clipboard, 0, 7, b"small");
        assert_eq!(second.len(), 1);
        let mut reassembly = Reassembly::new(1 << 20);
        let mut done = Vec::new();
        // A request with the same ID in the other direction interleaves.
        for frame in [&first[0], &second[0], &first[1], &first[2]] {
            let (header, body) = decode(frame).unwrap();
            if let Some(whole) = reassembly.push(&header, body).unwrap() {
                done.push((header.is_response(), whole));
            }
        }
        assert_eq!(done[0], (false, b"small".to_vec()));
        assert_eq!(done[1], (true, large));
        let mut tight = Reassembly::new(FRAGMENT);
        let (header, body) = decode(&first[0]).unwrap();
        tight.push(&header, body).unwrap();
        let (header, body) = decode(&first[1]).unwrap();
        assert!(tight.push(&header, body).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn hello_round_trip() {
        let mut controller = hello(&[feature::DISPLAY_CONFIG]);
        controller.profile = Some(farwing_protocol::peer::Profile { color: 0x3080ff });
        let request = hello_request(&controller);
        let received = decode_hello(&request).unwrap().unwrap();
        assert!(!received.response);
        assert_eq!(received.hello, controller);
        let response = hello_response(&hello(&[feature::VIDEO_RECOVERY]), 3);
        let received = decode_hello(&response).unwrap().unwrap();
        assert!(received.response && received.request_id == 3);
        assert!(received.hello.has(feature::VIDEO_RECOVERY));
        assert!(!received.hello.has(feature::TOUCH));
        assert!(body_of(FrameType::Hello, &response).is_some());
        assert!(body_of(FrameType::Session, &response).is_none());
    }
}
