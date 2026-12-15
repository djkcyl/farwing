//! FPP routing. Transfer data and credit use the same owner for a given stream kind.
use super::peer::{self, FrameType, channel};
use crate::transport::transfer::{body_kind, kind};
use anyhow::Result;

#[cfg(feature = "controller")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Controller {
    Session,
    Clipboard,
    Drag { bulk: bool },
    File,
    Diagnostics,
    Port,
    Datagram,
    Unhandled(FrameType),
    UnknownFrame(u16),
    UnknownStream(i32),
}

#[cfg(feature = "controller")]
pub fn controller(label: &str, data: &[u8]) -> Result<Controller> {
    let (header, body) = peer::decode(data)?;
    let Some(frame) = header.frame_type() else {
        return Ok(Controller::UnknownFrame(header.kind));
    };
    Ok(match frame {
        FrameType::Drag => Controller::Drag { bulk: false },
        FrameType::Port => Controller::Port,
        FrameType::Flow if label == channel::TUNNEL => Controller::Port,
        FrameType::PortDatagram => Controller::Datagram,
        FrameType::File => Controller::File,
        FrameType::Transfer | FrameType::Flow => match body_kind(frame, body) {
            // The file receiver reports malformed bulk frames on the controller.
            None | Some(kind::FILE) => Controller::File,
            Some(kind::CLIPBOARD) => Controller::Clipboard,
            Some(kind::DRAG) => Controller::Drag { bulk: true },
            Some(kind::DIAGNOSTICS) => Controller::Diagnostics,
            Some(other) => Controller::UnknownStream(other),
        },
        FrameType::Diagnostics => Controller::Diagnostics,
        FrameType::Clipboard => Controller::Clipboard,
        FrameType::Hello
        | FrameType::Session
        | FrameType::Annotation
        | FrameType::Audio
        | FrameType::Cursor
        | FrameType::HostEvent
        | FrameType::Permissions
        | FrameType::Participants => Controller::Session,
        other => Controller::Unhandled(other),
    })
}

#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    Session,
    Clipboard,
    ClipboardBulk,
    Drag,
    Annotation,
    File,
    Diagnostics,
    Ignore,
}

/// Only the session and bulk channels reach this dispatcher. The control
/// channel has a synchronous input path and the port channels have their own receiver.
#[cfg(feature = "host")]
pub fn host(label: &str, data: &[u8]) -> Result<Host> {
    let (header, body) = peer::decode(data)?;
    Ok(match header.frame_type() {
        Some(frame @ (FrameType::Transfer | FrameType::Flow)) => match body_kind(frame, body) {
            Some(kind::CLIPBOARD | kind::DRAG) if label == channel::BULK => Host::ClipboardBulk,
            Some(kind::DIAGNOSTICS) => Host::Diagnostics,
            Some(kind::FILE) => Host::File,
            _ => Host::Ignore,
        },
        Some(FrameType::Diagnostics) => Host::Diagnostics,
        Some(FrameType::File) => Host::File,
        _ if label != channel::SESSION => Host::Ignore,
        Some(FrameType::Drag) => Host::Drag,
        Some(FrameType::Annotation) => Host::Annotation,
        Some(FrameType::Clipboard) => Host::Clipboard,
        // The session worker also answers unsupported requests.
        _ => Host::Session,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::transfer::{self, Chunk, Flow};

    fn streams(kind: i32) -> [Vec<u8>; 2] {
        [
            peer::message(
                FrameType::Transfer,
                &Chunk {
                    kind,
                    stream: 7,
                    data: bytes::Bytes::from_static(b"piece"),
                    ..Default::default()
                },
            ),
            peer::message(
                FrameType::Flow,
                &Flow {
                    kind,
                    stream: 7,
                    channel: transfer::channel::BULK,
                    credit: 100,
                },
            ),
        ]
    }

    #[cfg(feature = "controller")]
    #[test]
    fn controller_keeps_tunnel_credit_separate_from_bulk_and_drag() -> Result<()> {
        use crate::features::port_mapping::wire;
        let credit = wire::encode_flow(7, 100);
        assert_eq!(controller(channel::TUNNEL, &credit)?, Controller::Port);
        assert_eq!(
            controller(channel::BULK, &credit)?,
            Controller::UnknownStream(0)
        );
        for (kind, target) in [
            (kind::CLIPBOARD, Controller::Clipboard),
            (kind::FILE, Controller::File),
            (kind::DRAG, Controller::Drag { bulk: true }),
            (kind::DIAGNOSTICS, Controller::Diagnostics),
        ] {
            for frame in streams(kind) {
                assert_eq!(controller(channel::BULK, &frame)?, target);
            }
        }
        let drag = peer::frame(FrameType::Drag, &[]);
        assert_eq!(
            controller(channel::SESSION, &drag)?,
            Controller::Drag { bulk: false }
        );
        assert!(controller(channel::SESSION, b"not a frame").is_err());
        Ok(())
    }

    #[cfg(feature = "host")]
    #[test]
    fn host_preserves_session_and_bulk_channel_ownership() -> Result<()> {
        for kind in [kind::CLIPBOARD, kind::DRAG] {
            for frame in streams(kind) {
                assert_eq!(host(channel::BULK, &frame)?, Host::ClipboardBulk);
                assert_eq!(host(channel::SESSION, &frame)?, Host::Ignore);
            }
        }
        for label in [channel::BULK, channel::SESSION] {
            for frame in streams(kind::DIAGNOSTICS) {
                assert_eq!(host(label, &frame)?, Host::Diagnostics);
            }
            for frame in streams(kind::FILE) {
                assert_eq!(host(label, &frame)?, Host::File);
            }
        }
        for (frame, target) in [
            (FrameType::Input, Host::Session),
            (FrameType::Clipboard, Host::Clipboard),
            (FrameType::Drag, Host::Drag),
            (FrameType::Annotation, Host::Annotation),
        ] {
            let message = peer::frame(frame, &[]);
            assert_eq!(host(channel::SESSION, &message)?, target);
            assert_eq!(host(channel::BULK, &message)?, Host::Ignore);
        }
        assert!(host(channel::SESSION, b"not a frame").is_err());
        Ok(())
    }
}
