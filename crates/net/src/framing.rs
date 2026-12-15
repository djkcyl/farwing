//! Length-prefixed realtime messages on a direct connection.

use farwing_protocol::{PROTOCOL_VERSION, direct::MAX_FRAME, realtime::Envelope};
use std::{io, str::Utf8Error};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("failed to read direct frame")]
    Read(#[source] io::Error),
    #[error("invalid direct frame length {0}")]
    Length(usize),
    #[error("direct frame is not UTF-8")]
    Utf8(#[from] Utf8Error),
    #[error("invalid direct envelope")]
    Envelope(#[from] serde_json::Error),
    #[error("unsupported protocol version {0}")]
    Version(u32),
    #[error("outgoing direct frame too large")]
    TooLarge,
    #[error("failed to send direct frame")]
    Write(#[source] io::Error),
}

pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Envelope>, FrameError> {
    let mut length = [0u8; 4];
    match reader.read_exact(&mut length).await {
        Ok(_) => {}
        // Preserve the direct transport's EOF convention for the length prefix.
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(FrameError::Read(error)),
    }
    let length = u32::from_be_bytes(length) as usize;
    if !(1..=MAX_FRAME).contains(&length) {
        return Err(FrameError::Length(length));
    }
    let mut body = vec![0u8; length];
    reader
        .read_exact(&mut body)
        .await
        .map_err(FrameError::Read)?;
    let envelope = Envelope::decode(std::str::from_utf8(&body)?)?;
    if envelope.v != PROTOCOL_VERSION {
        return Err(FrameError::Version(envelope.v));
    }
    Ok(Some(envelope))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    envelope: &Envelope,
) -> Result<(), FrameError> {
    let text = envelope.encode();
    if text.len() > MAX_FRAME {
        return Err(FrameError::TooLarge);
    }
    let mut frame = Vec::with_capacity(4 + text.len());
    frame.extend_from_slice(&(text.len() as u32).to_be_bytes());
    frame.extend_from_slice(text.as_bytes());
    writer.write_all(&frame).await.map_err(FrameError::Write)?;
    writer.flush().await.map_err(FrameError::Write)
}

#[cfg(test)]
mod tests {
    use super::*;
    use farwing_protocol::realtime::types;

    #[tokio::test]
    async fn frames_round_trip() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        let envelope = Envelope::new(types::PING, serde_json::json!({"t": 1}));
        write_frame(&mut a, &envelope).await.unwrap();
        drop(a);
        let read = read_frame(&mut b).await.unwrap().unwrap();
        assert_eq!(read.kind, types::PING);
        assert_eq!(read.data, envelope.data);
        assert!(read_frame(&mut b).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rejects_invalid_length_and_truncated_payload() {
        for length in [0, MAX_FRAME as u32 + 1] {
            let header = length.to_be_bytes();
            assert!(matches!(
                read_frame(&mut header.as_slice()).await,
                Err(FrameError::Length(n)) if n == length as usize
            ));
        }
        let mut truncated = &b"\0\0\0\x02{"[..];
        assert!(matches!(
            read_frame(&mut truncated).await,
            Err(FrameError::Read(e)) if e.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[tokio::test]
    async fn rejects_incompatible_protocol() {
        let mut envelope = Envelope::new(types::PING, ());
        envelope.v = PROTOCOL_VERSION + 1;
        let mut buf = Vec::new();
        write_frame(&mut buf, &envelope).await.unwrap();
        assert!(matches!(
            read_frame(&mut buf.as_slice()).await,
            Err(FrameError::Version(v)) if v == envelope.v
        ));
    }
}
