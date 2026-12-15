//! Drive the production controller through a real WebRTC peer on loopback.
#![cfg(feature = "controller")]

#[path = "support/control.rs"]
mod control;
#[path = "support/host.rs"]
mod host;

use anyhow::{Context, Result, bail};
use farwing_client_core::account::auth::NativeIdentity;
use farwing_client_core::features::network_control::NetworkControl;
use farwing_client_core::media::{audio::encoder::Config as AudioConfig, desktop_tracks};
use farwing_client_core::session::signal::{
    ControlSessionInfo, SignalSession,
    driver::{ControllerEndpoint, NetworkEvents},
    ice::NetworkEvent,
    identity::{Binding, Local, Role},
    negotiation::{ControlPurpose, build_session_start},
};
use farwing_net::{
    fct::ControlReceiver,
    rtc::{
        ConnectionCore, SessionWorkers,
        controller::{ControllerPeer, PeerState},
        negotiation, receive,
    },
    signal::DirectStream,
    video_receiver::VideoDecodeResult,
};
use farwing_protocol::api::Relation;
use farwing_protocol::crypto::local_device_id;
use farwing_protocol::realtime::{
    Envelope, PeerIdentity, RtcCandidate, RtcDescription, SessionStart, SessionStarted, network,
    types,
};
use farwing_protocol::session::{Codec, ConnectOptions, Decoder};
use std::{sync::Arc, time::Duration};
use tokio::io::{duplex, split};
use tokio::sync::{Notify, mpsc, oneshot};

async fn start_session() -> Result<(SignalSession, ControlSessionInfo, DirectStream, Binding)> {
    let viewer = NativeIdentity::generate()?.client_identity()?;
    let host = NativeIdentity::generate()?.client_identity()?;
    let mut viewer = Local::new(viewer);
    viewer.identity.device_id = local_device_id(&viewer.identity.public_key()).unwrap();
    let start = build_session_start(
        &viewer.identity.device_id,
        ConnectOptions {
            decoders: vec![Decoder {
                codec: Codec::H264,
                chroma444: false,
                bit10: false,
                width: 1280,
                height: 720,
                hardware: false,
                av1_visible_size: true,
            }],
            ..Default::default()
        },
        ControlPurpose::Viewing,
        "",
    )?;
    let (a, b) = duplex(64 * 1024);
    let (reader, writer) = split(a);
    let mut signal = SignalSession::direct(reader, writer, std::net::Ipv4Addr::LOCALHOST.into());
    let (reader, writer) = split(b);
    let mut remote = DirectStream::new(reader, writer);
    let binding = Binding {
        local: Local::new(host),
        role: Role::Host,
        peer_device: viewer.identity.device_id.clone(),
        peer_key: viewer.identity.public_key(),
        session_id: uuid::Uuid::new_v4().to_string(),
        attempt_id: start.attempt_id.clone(),
    };
    let acknowledge = async {
        let request = remote.next().await?.context("missing session.start")?;
        assert_eq!(request.kind, types::SESSION_START);
        assert_eq!(
            request.body::<SessionStart>()?.attempt_id,
            binding.attempt_id
        );
        let public_key = binding.local.identity.public_key();
        remote.send(Envelope::ack(
            request.id.as_deref().unwrap(),
            SessionStarted {
                session_id: binding.session_id.clone(),
                participant_id: "viewer".into(),
                host: PeerIdentity {
                    device_id: local_device_id(&public_key).unwrap(),
                    public_key,
                },
                relation: Relation::Own,
                grants: vec![farwing_protocol::caps::VIEW.into()],
                ice_servers: vec![],
                relay: Default::default(),
                force_relay: false,
            },
        ))
    };
    let (info, ()) = tokio::try_join!(signal.start_controller(viewer, start), acknowledge)?;
    Ok((signal, info, remote, binding))
}

fn check_layout(sdp: &str) {
    let media: Vec<_> = sdp.split("\r\nm=").skip(1).collect();
    let order: Vec<_> = media
        .iter()
        .map(|m| m.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(
        order,
        [
            "audio",
            "video",
            "video",
            "video",
            "video",
            "video",
            "audio",
            "application"
        ]
    );
    assert!(media[0].lines().any(|line| line == "a=sendrecv"));
    assert!(
        media[0]
            .lines()
            .any(|line| line == "a=msid:audio_0 audio_0")
    );
    for section in &media[1..7] {
        assert!(section.lines().any(|line| line == "a=recvonly"));
    }
}

async fn answer_offers(
    mut remote: DirectStream,
    binding: Binding,
    host: &ConnectionCore,
    receiver: ControlReceiver,
) -> Result<()> {
    let (tx, mut candidates) = mpsc::unbounded_channel();
    host.on_local_candidate(move |candidate| {
        if let Some(candidate) = candidate {
            let _ = tx.send(negotiation::from_candidate_init(&candidate));
        }
    });
    let mut generation = 0;
    loop {
        tokio::select! {
            incoming = remote.next() => {
                let Some(envelope) = incoming? else {break};
                match envelope.kind.as_str() {
                    types::RTC_OFFER => {
                        let sent: RtcDescription = envelope.body()?;
                        generation += 1;
                        assert_eq!(envelope.generation, Some(generation));
                        assert_eq!(sent.restart, generation > 1);
                        assert_eq!(sent.network, network::ALL);
                        binding.verify(&sent.sdp)?;
                        check_layout(&sent.sdp);
                        let answer = host::answer(host, sent.sdp).await?;
                        host.activate_control(negotiation::negotiated_mixed_kcp_version(&answer)?, receiver.clone())?;
                        remote.send(Envelope::new(types::RTC_ANSWER, RtcDescription {
                            sdp: binding.sign(answer)?, ..sent
                        }).with_sid(&binding.session_id).with_generation(generation))?;
                    }
                    types::RTC_CANDIDATE => {
                        let rtc: RtcCandidate = envelope.body()?;
                        host.add_remote_candidate(negotiation::to_candidate_init(rtc.candidate)).await?;
                    }
                    other => bail!("unexpected signaling message {other}"),
                }
            }
            Some(candidate) = candidates.recv() => {
                remote.send(Envelope::new(types::RTC_CANDIDATE, RtcCandidate {
                    attempt_id: binding.attempt_id.clone(), candidate,
                }).with_sid(&binding.session_id).with_generation(generation))?;
            }
        }
    }
    remote.close(Duration::from_secs(1)).await;
    assert_eq!(generation, 2);
    Ok(())
}

struct Viewer {
    peer: ControllerPeer,
    network: NetworkControl,
    receiver: ControlReceiver,
    workers: Arc<SessionWorkers>,
    answer: Notify,
}

impl ControllerEndpoint for Viewer {
    fn rtc(&self) -> &ControllerPeer {
        &self.peer
    }
    fn control_receiver(&self) -> ControlReceiver {
        self.receiver.clone()
    }
    fn network_control(&self) -> NetworkControl {
        self.network.clone()
    }
    fn configure_microphone(&self, _: Option<AudioConfig>) {
        self.answer.notify_one();
    }
    async fn close(&self) -> Result<()> {
        self.workers.close().await;
        self.peer.core().close().await
    }
}

struct Network(Arc<Notify>);

impl NetworkEvents for Network {
    type Path = ();
    fn path(&self) {}
    async fn next(&mut self) -> NetworkEvent {
        self.0.notified().await;
        NetworkEvent::Resume
    }
}

async fn watch() -> Result<()> {
    let (mut signal, info, remote, binding) = start_session().await?;
    let (host, track) = host::prepare().await?;
    let host_io = control::host_channels(&host);
    let host_signaling = answer_offers(remote, binding, &host, host_io.receiver.clone());

    let peer = ControllerPeer::loopback().await?;
    let _audio = receive::add_tracks(
        peer.core(),
        desktop_tracks::AUDIO,
        desktop_tracks::VIDEO.len(),
    )
    .await?;
    let channels = peer.core().open_channels().await?;
    let viewer_io = control::controller_channels(&peer, &channels);
    let workers = SessionWorkers::new();
    let mut frames = receive::video_only(
        peer.core(),
        &workers,
        peer.rtcp_timing(),
        desktop_tracks::VIDEO[0],
    );
    let viewer = Viewer {
        peer,
        network: NetworkControl::new(),
        receiver: viewer_io.receiver.clone(),
        workers,
        answer: Notify::new(),
    };

    let controller = async {
        signal.negotiate(&info, &viewer, None).await?;
        assert_eq!(viewer.peer.connection_state(), PeerState::Connected);
        viewer.answer.notified().await;
        let (end, closing) = oneshot::channel();
        let resume = Arc::new(Notify::new());
        let drive = signal.run_controller(&viewer, info, Network(resume.clone()), closing);
        let playback = async {
            control::start_viewing(viewer_io, host_io).await?;
            let check = async {
                let mut decoder =
                    farwing_codec::decoder::Decoder::new(farwing_codec::Codec::H264, &[])?;
                let first = frames.recv().await.context("no video frame")?;
                assert!(first.keyframe);
                let output = decoder.push(&first.data, first.frame_id)?;
                assert_eq!((output[0].width, output[0].height), (64, 64));
                first.completion.complete(VideoDecodeResult::Decoded);
                resume.notify_one();
                viewer.answer.notified().await;
                end.send(()).unwrap();
                Ok(())
            };
            tokio::select! {
                result = check => result,
                result = host::send_video(track) => result,
            }
        };
        tokio::try_join!(drive, playback)?;
        assert_eq!(viewer.peer.connection_state(), PeerState::Closed);
        Ok(())
    };
    let result = tokio::try_join!(controller, host_signaling);
    host.close().await?;
    result?;
    Ok(())
}

#[tokio::test]
async fn controller_receives_video_restarts_ice_and_closes_without_native_devices() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(30), watch()).await?
}
