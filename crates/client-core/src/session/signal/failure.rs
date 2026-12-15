//! Translate transport failures at the client boundary, before session recovery.
use farwing_net::signal::Failure;
use farwing_protocol::realtime;

#[derive(Clone, Debug)]
pub enum SignalFailure {
    /// The realtime socket could not be (re)established.
    Socket(String),
    /// The server closed the connection for good.
    Closed(String),
    /// The server rejected the ticket, resume token or protocol version.
    Rejected(String),
    /// The session or presence was ended by the other party, a revoked
    /// permission or credential; carries the server's reason when known.
    Kicked(String),
    /// The host went offline while this controller session existed.
    PublisherDisconnected,
    /// The media peer failed.
    Peer(String),
    /// The media peer could not connect directly and the session may not
    /// use the server's relays: why (`farwing_protocol::realtime::relay_denied`).
    NoRelay(String),
}

impl std::fmt::Display for SignalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = &crate::i18n::t().session;
        match self {
            Self::Socket(reason) => f.write_str(&(text.signal_connection_lost)(reason)),
            Self::Closed(reason) => f.write_str(&(text.signal_server_closed)(reason)),
            Self::Rejected(reason) => f.write_str(&(text.signal_server_rejected)(reason)),
            Self::Kicked(reason) => f.write_str(match reason.as_str() {
                realtime::reason::PERMISSION_REVOKED => text.ended_permission_revoked,
                realtime::reason::KICKED => text.ended_kicked,
                realtime::reason::REPLACED => text.ended_replaced,
                realtime::reason::IDENTITY_MISMATCH => text.ended_identity_mismatch,
                realtime::reason::REVOKED => text.ended_access_turned_off,
                realtime::reason::HOST_CLOSED => text.ended_by_host,
                realtime::relay_denied::NOT_ALLOWED
                | realtime::relay_denied::QUOTA
                | realtime::relay_denied::BUSY => {
                    crate::features::network_control::relay_denied_text(reason)
                }
                _ => text.ended_session,
            }),
            Self::PublisherDisconnected => f.write_str(text.host_went_offline),
            Self::Peer(reason) => f.write_str(&(text.media_connection_failed)(reason)),
            Self::NoRelay(reason) => f.write_str(&(text.no_direct_path)(
                crate::features::network_control::relay_denied_text(reason),
            )),
        }
    }
}
impl std::error::Error for SignalFailure {}

pub(super) fn client_error(error: anyhow::Error) -> anyhow::Error {
    let error = match error.downcast::<farwing_net::framing::FrameError>() {
        Ok(frame) => {
            let detail = crate::transport::direct::frame_error(frame);
            return SignalFailure::Socket(format!("{detail:#}")).into();
        }
        Err(other) => other,
    };
    let failure = match error.downcast::<Failure>() {
        Ok(failure) => failure,
        Err(other) => return other,
    };
    let text = &crate::i18n::t().session;
    match failure {
        Failure::Socket(reason) => SignalFailure::Socket(reason),
        Failure::Closed(reason) => SignalFailure::Closed(reason),
        Failure::Rejected(reason) => SignalFailure::Rejected(reason),
        Failure::Kicked(reason) => SignalFailure::Kicked(reason),
        Failure::PublisherDisconnected => SignalFailure::PublisherDisconnected,
        Failure::PresenceLost(reason) => {
            let reason = client_error((*reason).into());
            SignalFailure::Socket((text.warning_presence_lost)(&format!("{reason:#}")))
        }
        Failure::Other(message) => return anyhow::Error::msg(message),
        Failure::PresenceClosed => SignalFailure::Socket(text.online_connection_closed.into()),
        Failure::PresenceNotReady => {
            return anyhow::anyhow!("{}", text.online_connection_not_ready);
        }
        Failure::Offline => return anyhow::anyhow!("{}", text.no_server_connection),
        Failure::DirectLost => return anyhow::anyhow!("{}", text.direct_connection_lost),
        Failure::DirectTimeout => {
            SignalFailure::Socket(text.direct_connection_not_responding.into())
        }
    }
    .into()
}

/// A notice that could not be submitted belongs to this socket only. It does
/// not notify the session owner of a connection failure or trigger recovery.
pub(super) fn submission_error(error: anyhow::Error) -> anyhow::Error {
    if matches!(
        error.downcast_ref::<Failure>(),
        Some(Failure::PresenceClosed)
    ) {
        anyhow::anyhow!("{}", crate::i18n::t().session.online_connection_closed)
    } else {
        client_error(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carried_errors_keep_the_localized_cause_and_retry_classification() {
        let cause = Failure::Kicked(realtime::reason::REVOKED.to_owned());
        let error = client_error(Failure::PresenceLost(Box::new(cause)).into());
        assert!(
            error
                .to_string()
                .contains(crate::i18n::t().session.ended_access_turned_off)
        );
        assert!(client_error(Failure::PresenceClosed.into()).is::<SignalFailure>());
        assert!(!submission_error(Failure::PresenceClosed.into()).is::<SignalFailure>());
    }
}
