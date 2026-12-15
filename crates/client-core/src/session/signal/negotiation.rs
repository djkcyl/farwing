//! Session negotiation payloads exchanged over the realtime plane.
use super::identity;
use anyhow::{Context as _, Result, ensure};
use farwing_protocol::api::Purpose;
use farwing_protocol::realtime::{Candidate, SessionStart, SessionStarted};
use farwing_protocol::realtime::{Envelope, IceServer, RtcCandidate, RtcDescription, types};

/// Controller-side state of an accepted `session.start`.
#[derive(Clone)]
pub struct ControlSessionInfo {
    /// Device identities of both peers for this attempt.
    pub binding: super::identity::Binding,
    /// How this controller relates to the host, as stated by the server.
    pub relation: farwing_protocol::api::Relation,
    /// Capabilities the server granted this participant.
    pub grants: Vec<String>,
    /// Server-assigned participant ID of this controller.
    pub participant_id: String,
    /// Server session ID; filters every session-scoped message.
    pub session_id: String,
    pub ice_servers: Vec<IceServer>,
    pub force_relay: bool,
    /// Whether the session may use the server's relays (and why not).
    pub relay: farwing_protocol::realtime::RelayAccess,
    /// This controller's attempt ID (`session.start`).
    pub attempt_id: String,
    /// What this controller offered: its decoders and starting stream.
    pub offer: farwing_protocol::session::ConnectOptions,
}

impl ControlSessionInfo {
    pub fn transport(
        &self,
        preference: crate::media::TransportChoice,
    ) -> crate::media::TransportChoice {
        use crate::media::TransportChoice;
        if self.force_relay {
            TransportChoice::Relay
        } else if preference == TransportChoice::Relay && !self.relay.allowed {
            TransportChoice::Auto
        } else {
            preference
        }
    }
}

impl std::fmt::Debug for ControlSessionInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlSessionInfo")
            .field("participant_id", &"***REDACTED***")
            .field("session_id", &"***REDACTED***")
            .field("ice_server_count", &self.ice_servers.len())
            .field("force_relay", &self.force_relay)
            .finish_non_exhaustive()
    }
}

/// The peer's SDP is not bound to its device identity: the session is ended
/// rather than waiting for another answer.
#[derive(Debug)]
pub struct IdentityFailure(pub String);

impl std::fmt::Display for IdentityFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&(crate::i18n::t().session.error_peer_identity_failed)(
            &self.0,
        ))
    }
}

impl std::error::Error for IdentityFailure {}

/// Whether a session-scoped message belongs to `expected`.
fn same_session(envelope: &Envelope, expected: &ControlSessionInfo) -> bool {
    envelope.sid.as_deref() == Some(expected.session_id.as_str())
}

pub enum RemoteRtc {
    Answer {
        sdp: String,
        restart_ice: bool,
        generation: u64,
    },
    Candidate(Candidate),
}

/// Decode `rtc.answer` / `rtc.candidate` addressed to this controller attempt.
pub fn parse_remote_rtc(
    envelope: &Envelope,
    expected: &ControlSessionInfo,
) -> Result<Option<RemoteRtc>> {
    if !same_session(envelope, expected) {
        return Ok(None);
    }
    match envelope.kind.as_str() {
        types::RTC_ANSWER => {
            let answer: RtcDescription = envelope.body().context("decode rtc.answer")?;
            if answer.attempt_id != expected.attempt_id {
                return Ok(None);
            }
            anyhow::ensure!(!answer.sdp.is_empty(), "rtc.answer did not contain SDP");
            anyhow::ensure!(
                answer.sdp.len() <= farwing_protocol::limits::MAX_SDP_BYTES,
                "remote SDP exceeds the safety limit"
            );
            expected
                .binding
                .verify(&answer.sdp)
                .map_err(|error| IdentityFailure(format!("{error:#}")))?;
            Ok(Some(RemoteRtc::Answer {
                sdp: answer.sdp,
                restart_ice: answer.restart,
                generation: envelope.generation.unwrap_or(0),
            }))
        }
        types::RTC_CANDIDATE => {
            let candidate: RtcCandidate = envelope.body().context("decode rtc.candidate")?;
            if candidate.attempt_id != expected.attempt_id {
                return Ok(None);
            }
            Ok(Some(RemoteRtc::Candidate(super::received_candidate(
                candidate.candidate,
            )?)))
        }
        _ => Ok(None),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlPurpose {
    Viewing,
    Audio,
    PortMapping,
    FileTransfer,
    Diagnostics,
    /// The host's cameras only.
    Camera,
}

impl ControlPurpose {
    /// Both ticket and session.start must describe the same media role.
    pub fn media(profile: crate::media::ConnectionMediaProfile) -> Self {
        if profile.camera_only {
            Self::Camera
        } else if profile.audio_only {
            Self::Audio
        } else {
            Self::Viewing
        }
    }

    pub fn needs_media(self) -> bool {
        matches!(self, Self::Viewing | Self::Audio | Self::Camera)
    }

    pub fn wire(self) -> Purpose {
        match self {
            Self::Viewing => Purpose::Desktop,
            Self::Audio => Purpose::Audio,
            Self::PortMapping => Purpose::Ports,
            Self::FileTransfer => Purpose::Files,
            Self::Diagnostics => Purpose::Diagnostics,
            Self::Camera => Purpose::Camera,
        }
    }
}

pub fn build_session_start(
    controller_device_id: &str,
    options: farwing_protocol::session::ConnectOptions,
    purpose: ControlPurpose,
    visit: &str,
) -> Result<SessionStart> {
    crate::account::api::validate_device_id(controller_device_id)
        .context("cannot build a session request for an invalid device identifier")?;
    anyhow::ensure!(
        !options.decoders.is_empty(),
        "cannot build a session request without a usable video decoder"
    );
    Ok(SessionStart {
        attempt_id: uuid::Uuid::new_v4().to_string(),
        options,
        purpose: Some(purpose.wire()),
        visit: visit.to_owned(),
    })
}

pub fn accept_session(
    local: identity::Local,
    start: SessionStart,
    started: SessionStarted,
) -> Result<ControlSessionInfo> {
    ensure!(
        farwing_protocol::ids::is_uuid(&started.session_id) && !started.participant_id.is_empty(),
        "session.start ack did not contain a usable session"
    );
    crate::account::api::validate_device_id(&started.host.device_id)
        .context("session.start ack did not identify the host")?;
    let binding = identity::Binding {
        local,
        role: identity::Role::Controller,
        peer_device: started.host.device_id,
        peer_key: started.host.public_key,
        session_id: started.session_id.clone(),
        attempt_id: start.attempt_id.clone(),
    };
    binding.check_trust()?;
    let info = ControlSessionInfo {
        binding,
        relation: started.relation,
        grants: started.grants,
        participant_id: started.participant_id,
        session_id: started.session_id,
        ice_servers: started.ice_servers,
        force_relay: started.force_relay,
        relay: started.relay,
        attempt_id: start.attempt_id,
        offer: start.options,
    };
    tracing::debug!(?info, "session handshake accepted");
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::auth::NativeIdentity;
    use farwing_protocol::api::Relation;
    use farwing_protocol::crypto::{DeviceKey, local_device_id};
    use farwing_protocol::realtime::PeerIdentity;
    use farwing_protocol::session::ConnectOptions;
    use uuid::Uuid;

    #[test]
    fn media_purpose_matches_the_requested_source() -> Result<()> {
        use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};

        for (audio_only, camera_only, expected) in [
            (false, false, Purpose::Desktop),
            (true, false, Purpose::Audio),
            (false, true, Purpose::Camera),
        ] {
            let options = ConnectionMediaOptions {
                audio_only,
                camera_only,
                ..Default::default()
            };
            let profile = options.resolve(LocalDisplayInfo::FALLBACK)?;
            assert_eq!(ControlPurpose::media(profile).wire(), expected);
        }
        Ok(())
    }

    #[test]
    fn accepted_session_binds_the_offered_attempt_and_host() -> Result<()> {
        let local = identity::Local::new(NativeIdentity::generate()?.client_identity()?);
        let public_key = DeviceKey::generate().public_key();
        let host_id = local_device_id(&public_key).unwrap();
        let start = SessionStart {
            attempt_id: Uuid::new_v4().to_string(),
            options: ConnectOptions {
                e2ee_only: true,
                ..Default::default()
            },
            purpose: Some(Purpose::Desktop),
            visit: String::new(),
        };
        let mut reply = SessionStarted {
            participant_id: "viewer".into(),
            session_id: Uuid::new_v4().to_string(),
            host: PeerIdentity {
                device_id: host_id.clone(),
                public_key,
            },
            relation: Relation::Own,
            grants: vec![farwing_protocol::caps::VIEW.into()],
            ice_servers: Vec::new(),
            relay: Default::default(),
            force_relay: true,
        };
        let info = accept_session(local.clone(), start.clone(), reply.clone())?;
        assert_eq!(info.binding.attempt_id, start.attempt_id);
        assert_eq!(info.binding.session_id, reply.session_id);
        assert_eq!(info.binding.peer_device, host_id);
        assert_eq!(info.offer, start.options);
        assert_eq!(info.grants, reply.grants);
        assert!(info.force_relay);
        use crate::media::TransportChoice;
        assert_eq!(info.transport(TransportChoice::P2p), TransportChoice::Relay);

        let candidate = |length| {
            Envelope::new(
                types::RTC_CANDIDATE,
                RtcCandidate {
                    attempt_id: info.attempt_id.clone(),
                    candidate: Candidate {
                        candidate: "x".repeat(length),
                        ..Default::default()
                    },
                },
            )
            .with_sid(&info.session_id)
        };
        let limit = farwing_protocol::limits::MAX_CANDIDATE_BYTES;
        assert!(parse_remote_rtc(&candidate(limit + 1), &info).is_err());
        assert!(matches!(
            parse_remote_rtc(&candidate(limit), &info)?,
            Some(RemoteRtc::Candidate(_))
        ));

        reply.host.public_key = DeviceKey::generate().public_key();
        let error = accept_session(local, start, reply).unwrap_err();
        assert!(error.is::<identity::IdentityMismatch>());
        Ok(())
    }
}
