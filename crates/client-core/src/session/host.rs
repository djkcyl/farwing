//! Host-side admission, participant permissions and authenticated signalling.
use super::signal::{identity, router::Router};
use crate::account::api::{ClientIdentity, validate_device_id};
use crate::features::host::participants::Profile;
use anyhow::{Context, Result, ensure};
use farwing_protocol::api::{DirectRecord, Purpose, Relation};
use farwing_protocol::realtime::{
    Candidate, ControllerInfo, Envelope, IceServer, RtcCandidate, RtcDescription, SessionIncoming,
    SessionPermissions, types,
};
use farwing_protocol::{caps, ids, limits, session};
use std::collections::HashMap;

/// Session kinds of [`ConnectOptions::kind`], from the authenticated purpose.
pub mod kind {
    pub const DESKTOP: i32 = 1;
    pub const FILES: i32 = 5;
    pub const PORTS: i32 = 9;
}

/// Host view of the controller's connect options.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConnectOptions {
    pub kind: i32,
    pub decoders: Vec<session::Decoder>,
    pub display: Option<session::LocalDisplay>,
    pub stream: session::StreamSettings,
    pub device_id: String,
    pub e2ee_only: bool,
}

impl ConnectOptions {
    fn new(wire: session::ConnectOptions, purpose: Purpose, device_id: String) -> Self {
        Self {
            kind: match purpose {
                Purpose::Desktop | Purpose::Audio | Purpose::Camera => kind::DESKTOP,
                Purpose::Files | Purpose::Diagnostics => kind::FILES,
                Purpose::Ports => kind::PORTS,
            },
            decoders: wire.decoders,
            display: wire.display,
            stream: wire.stream.unwrap_or(session::StreamSettings {
                fps: 60,
                cursor: true,
                ..Default::default()
            }),
            device_id,
            e2ee_only: wire.e2ee_only,
        }
    }

    pub fn data_only(&self) -> bool {
        matches!(self.kind, kind::FILES | kind::PORTS)
    }

    /// Deferred display preparation always opens a desktop stream.
    pub fn for_desktop(&self) -> Self {
        Self {
            kind: kind::DESKTOP,
            ..self.clone()
        }
    }
}

/// A visitor's confirmation can have no PAKE key. Keep that decision across
/// signalling reconnects until the host or the server ends the session.
#[derive(Default)]
pub struct Admissions {
    accepted: HashMap<String, Option<[u8; 32]>>,
}

impl Admissions {
    pub fn forget(&mut self, sid: &str) {
        self.accepted.remove(sid);
    }

    pub fn incoming(
        &mut self,
        envelope: &Envelope,
        occupied: impl FnOnce(&str) -> bool,
        router: Option<&Router>,
        take_admission: impl FnOnce(&str) -> Option<Option<[u8; 32]>>,
        identity: impl FnOnce() -> Result<ClientIdentity>,
        guest: bool,
    ) -> Result<Incoming> {
        let (sid, message) = parse_incoming(envelope, occupied)?;
        let pake = self.admission_key(sid, &message, router, take_admission)?;
        let controller = message.controller;
        let binding = identity::Binding {
            local: identity::Local {
                identity: identity()?,
                pake,
            },
            role: identity::Role::Host,
            peer_device: controller.device_id.clone(),
            peer_key: controller.public_key.clone(),
            session_id: sid.to_owned(),
            attempt_id: message.attempt_id,
        };
        binding.check_trust()?;

        let options = ConnectOptions::new(
            message.options,
            message.purpose,
            controller.device_id.clone(),
        );
        tracing::info!(kind=options.kind, relation=?message.relation,
            decoders=?options.decoders, stream=?options.stream,
            "host incoming media capabilities");
        ensure!(
            !options.data_only() || message.relation != Relation::Assist,
            "不支持的被控连接类型"
        );
        ensure!(
            options.data_only() || !options.decoders.is_empty(),
            "主控解码能力为空"
        );
        ensure!(
            !guest || matches!(message.relation, Relation::Assist | Relation::Trusted),
            "未登录时只接受访客与受信任设备"
        );

        Ok(Incoming {
            attempt: Attempt {
                participant_id: message.participant_id,
                relation: message.relation,
                purpose: message.purpose,
                binding,
                limit: capability_limit(&controller, message.purpose),
                force_relay: message.force_relay,
                generation: 0,
                early: Vec::new(),
            },
            options,
            controller,
            visit: message.visit,
            ice_servers: message.ice_servers,
            forward: message.forward,
            grants: message.grants,
        })
    }

    fn admission_key(
        &mut self,
        sid: &str,
        message: &SessionIncoming,
        router: Option<&Router>,
        take_admission: impl FnOnce(&str) -> Option<Option<[u8; 32]>>,
    ) -> Result<Option<[u8; 32]>> {
        let direct = router.is_some_and(|router| router.is_direct(sid));
        if let Some(key) = router.and_then(|router| router.take_session_key(sid)) {
            self.accepted.insert(sid.to_owned(), Some(key));
        }
        if let Some(key) = self.accepted.get(sid) {
            return Ok(*key);
        }
        if message.relation == Relation::Assist && !direct {
            // Only the local user or a code check can admit a visitor.
            // The direct endpoint already performed that check.
            let key =
                take_admission(&message.controller.device_id).context("本机没有放行这位访客")?;
            self.accepted.insert(sid.to_owned(), key);
            return Ok(key);
        }
        Ok(None)
    }
}

fn parse_incoming(
    envelope: &Envelope,
    occupied: impl FnOnce(&str) -> bool,
) -> Result<(&str, SessionIncoming)> {
    let sid = envelope
        .sid
        .as_deref()
        .filter(|sid| ids::is_uuid(sid))
        .context("会话标识缺失或无效")?;
    ensure!(!occupied(sid), "会话已存在");
    let message: SessionIncoming = envelope.body().context("会话参数无效")?;
    ensure!(
        !message.participant_id.is_empty()
            && message.participant_id.len() <= 256
            && ids::is_uuid(&message.attempt_id),
        "会话参与者标识缺失或无效"
    );
    validate_device_id(&message.controller.device_id).context("会话主控身份无效")?;
    Ok((sid, message))
}

/// Apply the same ceiling to the initial grants and every later permission change.
fn capability_limit(controller: &ControllerInfo, purpose: Purpose) -> Option<Vec<String>> {
    let mut limit = controller.effective_caps_limit();
    if purpose == Purpose::Camera {
        limit = Some(
            [caps::CAMERA, caps::LISTEN]
                .into_iter()
                .filter(|cap| {
                    limit
                        .as_ref()
                        .is_none_or(|items| items.iter().any(|c| c == cap))
                })
                .map(str::to_owned)
                .collect(),
        );
    }
    limit
}

pub struct Incoming {
    pub attempt: Attempt,
    pub options: ConnectOptions,
    pub controller: ControllerInfo,
    pub visit: String,
    pub ice_servers: Vec<IceServer>,
    pub forward: bool,
    grants: Vec<String>,
}

impl Incoming {
    pub fn grants(
        &self,
        visitor: impl FnOnce() -> Vec<String>,
        trusted: impl FnOnce(&str, &str) -> Option<Vec<String>>,
        camera_allowed: impl FnOnce() -> bool,
    ) -> Result<Vec<String>> {
        let grants = match self.attempt.relation {
            Relation::Own => caps::all(),
            Relation::Friend | Relation::Share => self.grants.clone(),
            Relation::Trusted => trusted(&self.controller.device_id, &self.controller.public_key)
                .context("本机没有信任这台设备")?,
            Relation::Assist => visitor(),
        };
        let grants = self.attempt.limit_grants(grants);
        ensure!(
            !self.attempt.camera_only() || camera_allowed(),
            "本机未允许远程查看摄像头"
        );
        ensure!(
            grants
                .iter()
                .any(|cap| cap == self.attempt.purpose.required_cap()),
            "主控没有本次会话所需的权限"
        );
        Ok(grants)
    }

    pub fn profile(&self) -> Profile {
        Profile {
            nickname: self.controller.display_name().to_owned(),
            device_name: self.controller.alias.clone(),
            relation: match self.attempt.relation {
                Relation::Own => "own",
                Relation::Friend => "friend",
                Relation::Assist => "assist",
                Relation::Trusted => "trusted",
                Relation::Share => "share",
            }
            .to_owned(),
        }
    }

    pub fn direct_record(&self, started_at: i64) -> DirectRecord {
        DirectRecord {
            started_at,
            relation: self.attempt.relation,
            purpose: self.attempt.purpose,
            controller_name: self.controller.alias.clone(),
            controller_platform: self.controller.platform,
            ..Default::default()
        }
    }
}

/// A participant keeps one identity and capability ceiling for its whole attempt.
pub struct Attempt {
    pub participant_id: String,
    pub relation: Relation,
    pub purpose: Purpose,
    pub force_relay: bool,
    binding: identity::Binding,
    limit: Option<Vec<String>>,
    generation: u64,
    early: Vec<Envelope>,
}

impl Attempt {
    pub fn session_id(&self) -> &str {
        &self.binding.session_id
    }

    pub fn trusted_key(&self) -> Option<&str> {
        (self.relation == Relation::Trusted).then_some(self.binding.peer_key.as_str())
    }

    pub fn camera_only(&self) -> bool {
        self.purpose == Purpose::Camera
    }

    pub fn prepare_desktop(&self) -> bool {
        self.purpose == Purpose::Desktop
    }

    pub fn limit(&self) -> Option<&[String]> {
        self.limit.as_deref()
    }

    fn limit_grants(&self, mut grants: Vec<String>) -> Vec<String> {
        if let Some(limit) = &self.limit {
            grants.retain(|cap| limit.contains(cap));
        }
        grants
    }

    /// File and port permission depend on the host lease after its grants
    /// are bound. Diagnostics shares the file transport only.
    pub fn check_local(
        &self,
        files: impl FnOnce() -> bool,
        ports: impl FnOnce() -> bool,
    ) -> Result<()> {
        ensure!(
            self.purpose != Purpose::Files || files(),
            "本机未允许文件传输"
        );
        ensure!(
            self.purpose != Purpose::Ports || ports(),
            "本机未允许端口转发"
        );
        Ok(())
    }

    pub fn changed_grants(&self, envelope: &Envelope) -> Result<Option<Vec<String>>> {
        if !matches!(self.relation, Relation::Own | Relation::Friend) {
            return Ok(None);
        }
        let permissions: SessionPermissions = envelope.body().context("权限变更格式无效")?;
        Ok(Some(self.limit_grants(permissions.grants)))
    }

    pub fn defer_rtc(&mut self, envelope: &Envelope) -> Result<()> {
        let bytes: usize = self.early.iter().map(|v| v.data.to_string().len()).sum();
        ensure!(
            self.early.len() < limits::MAX_CANDIDATES
                && bytes + envelope.data.to_string().len() <= 8 * 1024 * 1024,
            "提前协商数据过多"
        );
        self.early.push(envelope.clone());
        Ok(())
    }

    pub fn take_early(&mut self) -> Vec<Envelope> {
        std::mem::take(&mut self.early)
    }

    pub fn candidate(&self, candidate: Candidate) -> Envelope {
        Envelope::new(
            types::RTC_CANDIDATE,
            RtcCandidate {
                attempt_id: self.binding.attempt_id.clone(),
                candidate,
            },
        )
        .with_sid(self.session_id())
        .with_generation(self.generation)
    }

    pub fn rtc(&self, envelope: &Envelope) -> Result<Option<RemoteRtc>> {
        match envelope.kind.as_str() {
            types::RTC_OFFER => {
                let mut offer: RtcDescription = envelope.body().context("offer 格式无效")?;
                if offer.attempt_id != self.binding.attempt_id {
                    return Ok(None);
                }
                let generation = envelope.generation.unwrap_or(0);
                if generation != 0 && generation <= self.generation {
                    tracing::debug!(
                        generation,
                        current = self.generation,
                        "discarded stale offer"
                    );
                    return Ok(None);
                }
                ensure!(
                    !offer.sdp.is_empty() && offer.sdp.len() <= limits::MAX_SDP_BYTES,
                    "offer SDP 缺失或过大"
                );
                if let Err(error) = self.binding.verify(&offer.sdp) {
                    return Ok(Some(RemoteRtc::IdentityMismatch(error)));
                }
                // Older controllers sent ALL on automatic restarts even for relay-only sessions.
                if self.force_relay && offer.restart {
                    offer.network = farwing_protocol::realtime::network::RELAY;
                }
                Ok(Some(RemoteRtc::Offer { offer, generation }))
            }
            types::RTC_CANDIDATE => {
                let candidate: RtcCandidate = envelope.body().context("候选格式无效")?;
                if candidate.attempt_id != self.binding.attempt_id {
                    return Ok(None);
                }
                Ok(Some(RemoteRtc::Candidate(
                    super::signal::received_candidate(candidate.candidate)?,
                )))
            }
            _ => Ok(None),
        }
    }

    pub fn answer(
        &mut self,
        sdp: String,
        restart: bool,
        network: u8,
        generation: u64,
    ) -> Result<Envelope> {
        let sdp = self.binding.sign(sdp)?;
        self.generation = generation;
        Ok(Envelope::new(
            types::RTC_ANSWER,
            RtcDescription {
                attempt_id: self.binding.attempt_id.clone(),
                restart,
                network,
                sdp,
            },
        )
        .with_sid(self.session_id())
        .with_generation(generation))
    }
}

pub enum RemoteRtc {
    Offer {
        offer: RtcDescription,
        generation: u64,
    },
    Candidate(Candidate),
    IdentityMismatch(anyhow::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::host::access::{Control, Grants};
    use farwing_protocol::crypto::{DeviceKey, local_device_id};
    use uuid::Uuid;

    fn device() -> ClientIdentity {
        let key = DeviceKey::generate();
        ClientIdentity::new(
            Uuid::new_v4().to_string(),
            local_device_id(&key.public_key()).unwrap(),
            &key.seed(),
        )
        .unwrap()
    }

    fn request(purpose: Purpose, relation: Relation) -> SessionIncoming {
        let controller = device();
        SessionIncoming {
            participant_id: "participant".into(),
            attempt_id: Uuid::new_v4().to_string(),
            visit: String::new(),
            purpose,
            relation,
            grants: caps::all(),
            controller: ControllerInfo {
                device_id: controller.device_id.clone(),
                public_key: controller.public_key(),
                ..Default::default()
            },
            options: session::ConnectOptions {
                decoders: vec![session::Decoder {
                    codec: session::Codec::H264,
                    chroma444: false,
                    bit10: false,
                    width: 1280,
                    height: 720,
                    hardware: true,
                    av1_visible_size: false,
                }],
                ..Default::default()
            },
            ice_servers: Vec::new(),
            force_relay: false,
            relay: Default::default(),
            forward: true,
            budget_kbps: 0,
        }
    }

    fn open(message: SessionIncoming, guest: bool) -> Result<Incoming> {
        let envelope =
            Envelope::new(types::SESSION_INCOMING, message).with_sid(Uuid::new_v4().to_string());
        Admissions::default().incoming(
            &envelope,
            |_| false,
            None,
            |_| Some(None),
            || Ok(device()),
            guest,
        )
    }

    #[test]
    fn relay_only_attempt_preserves_its_policy_across_legacy_restarts() -> Result<()> {
        use farwing_protocol::realtime::network;
        let remote = device();
        let mut request = request(Purpose::Desktop, Relation::Own);
        request.force_relay = true;
        request.controller.device_id = remote.device_id.clone();
        request.controller.public_key = remote.public_key();
        let attempt = open(request, false)?.attempt;
        let controller = identity::Binding {
            local: identity::Local::new(remote),
            role: identity::Role::Controller,
            peer_device: attempt.binding.local.identity.device_id.clone(),
            peer_key: attempt.binding.local.identity.public_key(),
            session_id: attempt.session_id().to_owned(),
            attempt_id: attempt.binding.attempt_id.clone(),
        };
        let envelope = Envelope::new(
            types::RTC_OFFER,
            RtcDescription {
                attempt_id: controller.attempt_id.clone(),
                restart: true,
                network: network::ALL,
                sdp: controller.sign("v=0\r\na=fingerprint:sha-256 AB:CD\r\n".into())?,
            },
        )
        .with_sid(attempt.session_id());
        let Some(RemoteRtc::Offer { offer, .. }) = attempt.rtc(&envelope)? else {
            panic!("expected signed restart");
        };
        assert_eq!(offer.network, network::RELAY);
        Ok(())
    }

    #[test]
    fn camera_grants_and_updates_cannot_grow_past_the_original_limit() -> Result<()> {
        let update = Envelope::new(
            types::SESSION_PERMISSIONS,
            SessionPermissions {
                grants: caps::all(),
            },
        );
        let camera = open(request(Purpose::Camera, Relation::Own), false)?;
        assert!(camera.attempt.camera_only());
        assert!(!camera.attempt.prepare_desktop());
        assert_eq!(
            camera.grants(Vec::new, |_, _| None, || true)?,
            [caps::CAMERA, caps::LISTEN]
        );
        assert_eq!(
            camera.attempt.changed_grants(&update)?.unwrap(),
            [caps::CAMERA, caps::LISTEN]
        );
        assert!(camera.grants(Vec::new, |_, _| None, || false).is_err());

        let mut restricted = request(Purpose::Camera, Relation::Friend);
        restricted.controller.caps_limit = Some(vec![caps::CAMERA.into(), caps::CONTROL.into()]);
        let camera = open(restricted, false)?;
        let mut grants = Grants::default();
        grants.bind(&camera.grants(Vec::new, |_, _| None, || true)?);
        grants.set_limit(camera.attempt.limit());
        grants.replace(&camera.attempt.changed_grants(&update)?.unwrap());
        assert_eq!(
            grants.effective(Control {
                temporary: true,
                blocked: false
            }),
            [caps::CAMERA]
        );
        Ok(())
    }

    #[test]
    fn only_data_sessions_can_skip_decoders_and_diagnostics_does_not_need_file_access() -> Result<()>
    {
        for purpose in [Purpose::Desktop, Purpose::Audio, Purpose::Camera] {
            let mut message = request(purpose, Relation::Own);
            message.options.decoders.clear();
            assert!(open(message, false).is_err());
        }
        for purpose in [Purpose::Files, Purpose::Ports, Purpose::Diagnostics] {
            let mut message = request(purpose, Relation::Friend);
            message.options.decoders.clear();
            message.grants = vec![purpose.required_cap().to_owned()];
            let accepted = open(message, false)?;
            assert!(accepted.options.data_only());
            assert!(!accepted.attempt.prepare_desktop());
            assert_eq!(
                accepted.grants(Vec::new, |_, _| None, || false)?,
                [purpose.required_cap()]
            );
            assert_eq!(
                accepted.attempt.check_local(|| false, || false).is_ok(),
                purpose == Purpose::Diagnostics
            );
            assert!(open(request(purpose, Relation::Assist), false).is_err());
        }
        Ok(())
    }

    #[test]
    fn guest_and_local_grants_cannot_be_overridden_by_server_permissions() -> Result<()> {
        for relation in [Relation::Own, Relation::Friend, Relation::Share] {
            assert!(open(request(Purpose::Desktop, relation), true).is_err());
        }
        let mut revoked = request(Purpose::Desktop, Relation::Friend);
        revoked.grants.clear();
        assert!(
            open(revoked, false)?
                .grants(Vec::new, |_, _| None, || true)
                .is_err()
        );
        let update = Envelope::new(
            types::SESSION_PERMISSIONS,
            SessionPermissions {
                grants: caps::all(),
            },
        );
        let visitor = open(request(Purpose::Desktop, Relation::Assist), true)?;
        assert!(visitor.grants(Vec::new, |_, _| None, || true).is_err());
        assert!(visitor.attempt.changed_grants(&update)?.is_none());
        let trusted = open(request(Purpose::Desktop, Relation::Trusted), true)?;
        assert!(trusted.grants(caps::all, |_, _| None, || true).is_err());
        assert_eq!(
            trusted.grants(caps::all, |_, _| Some(vec![caps::VIEW.into()]), || false)?,
            [caps::VIEW]
        );
        assert!(trusted.attempt.changed_grants(&update)?.is_none());
        Ok(())
    }

    #[test]
    fn controller_key_must_match_the_device_and_grants_must_match_the_purpose() {
        let mut message = request(Purpose::Desktop, Relation::Own);
        message.controller.public_key = device().public_key();
        let error = open(message, false).err().unwrap();
        assert!(error.is::<identity::IdentityMismatch>());

        let mut message = request(Purpose::Camera, Relation::Own);
        message.controller.caps_limit = Some(vec![caps::VIEW.into(), caps::LISTEN.into()]);
        let incoming = open(message, false).unwrap();
        assert!(incoming.grants(Vec::new, |_, _| None, || true).is_err());
    }

    #[test]
    fn confirmed_visitors_resume_only_until_the_session_ends() -> Result<()> {
        let envelope = Envelope::new(
            types::SESSION_INCOMING,
            request(Purpose::Desktop, Relation::Assist),
        )
        .with_sid(Uuid::new_v4().to_string());
        let mut admissions = Admissions::default();
        let host = device();
        let open = |admissions: &mut Admissions, decision| {
            admissions.incoming(
                &envelope,
                |_| false,
                None,
                |_| decision,
                || Ok(host.clone()),
                true,
            )
        };
        assert!(open(&mut admissions, None).is_err());
        let first = open(&mut admissions, Some(None))?;
        assert!(open(&mut admissions, None).is_ok());
        admissions.forget(first.attempt.session_id());
        assert!(open(&mut admissions, None).is_err());
        Ok(())
    }

    #[test]
    fn direct_offer_is_bound_to_the_device_attempt_and_session_key() -> Result<()> {
        let host = device();
        let remote = device();
        let sid = Uuid::new_v4().to_string();
        let mut message = request(Purpose::Desktop, Relation::Assist);
        message.controller.device_id = remote.device_id.clone();
        message.controller.public_key = remote.public_key();
        let key = [7; 32];
        let controller = identity::Binding {
            local: identity::Local {
                identity: remote,
                pake: Some(key),
            },
            role: identity::Role::Controller,
            peer_device: host.device_id.clone(),
            peer_key: host.public_key(),
            session_id: sid.clone(),
            attempt_id: message.attempt_id.clone(),
        };
        let router = Router::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        router.register(&sid, tx);
        router.set_session_key(&sid, key);
        let mut attempt = Admissions::default()
            .incoming(
                &Envelope::new(types::SESSION_INCOMING, message).with_sid(&sid),
                |_| false,
                Some(&router),
                |_| None,
                || Ok(host),
                true,
            )?
            .attempt;
        let sdp = "v=0\r\na=fingerprint:sha-256 AB:CD\r\n";
        let mut offer = RtcDescription {
            attempt_id: controller.attempt_id.clone(),
            restart: true,
            network: 3,
            sdp: controller.sign(sdp.into())?,
        };
        let envelope = Envelope::new(types::RTC_OFFER, &offer)
            .with_sid(&sid)
            .with_generation(2);
        attempt.defer_rtc(&envelope)?;
        let early = attempt.take_early();
        assert!(matches!(
            attempt.rtc(&early[0])?,
            Some(RemoteRtc::Offer { generation: 2, .. })
        ));
        let answer = attempt.answer(sdp.into(), offer.restart, offer.network, 2)?;
        let body: RtcDescription = answer.body()?;
        controller.verify(&body.sdp)?;
        assert!(attempt.rtc(&envelope)?.is_none());
        assert_eq!(attempt.candidate(Default::default()).generation, Some(2));

        offer.sdp = offer.sdp.replace("AB:CD", "FF:FF");
        let tampered = Envelope::new(types::RTC_OFFER, &offer)
            .with_sid(&sid)
            .with_generation(3);
        assert!(matches!(
            attempt.rtc(&tampered)?,
            Some(RemoteRtc::IdentityMismatch(_))
        ));
        offer.attempt_id = Uuid::new_v4().to_string();
        let other = Envelope::new(types::RTC_OFFER, &offer)
            .with_sid(&sid)
            .with_generation(3);
        assert!(attempt.rtc(&other)?.is_none());
        Ok(())
    }
}
