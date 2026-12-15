//! The controller owns forwarding instructions, layer selection and frame keys.
use crate::account::api::ServerApi;
use crate::features::stream_control::StreamControlHandle;
use crate::features::stream_control::wire::{ForwardStatus, MediaForward};
use crate::media::frame_crypto::{Decryptor, FrameKey};
use crate::transport::rtc::{
    NativePeer,
    forward::{Active, Forwarding, HostSide},
    std_mutex_lock,
};
use anyhow::{Context, Result, bail};
use farwing_net::rtc::receive::{
    OpenFrame, ReceiveParameters, VideoTrack, receive_audio, receive_video,
};
use farwing_net::rtc::{
    PicturePath, RemoteNtpEstimator, forward, observe_remote_ntp, send_picture_loss_indication,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;

/// The forwarder connection must carry media within this.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The viewer's choice of stream is checked this often.
const CHOICE_CHECK: Duration = Duration::from_millis(500);
/// After the first track's picture came through the forwarder, the others
/// may take this long before joining counts as done.
const OTHER_TRACKS_WAIT: Duration = Duration::from_secs(1);
/// Without a keyframe through the forwarder this long, the joining viewer
/// asks again.
const KEYFRAME_AGAIN: Duration = Duration::from_millis(600);
/// A room left plays on at most this long until the host's picture is back.
const LEAVE_WAIT: Duration = Duration::from_secs(3);

/// The pictures of a forwarded room's tracks (`(index, track)`) this viewer
/// has.
fn pictures(context: &HostSide, tracks: &[(u32, String)]) -> Vec<Arc<PicturePath>> {
    tracks
        .iter()
        .filter_map(|(index, _)| context.tracks.get(*index as i32))
        .map(|source| source.picture.clone())
        .collect()
}

/// The forwarder's stream this viewer chose (`deployment-design.md` §5.4):
/// 流畅 is its low layer, another manual tier its main one.
fn chosen_layer(control: &StreamControlHandle) -> farwing_protocol::api::ForwardLayer {
    use crate::features::stream_control::StreamQuality;
    use farwing_protocol::api::ForwardLayer;
    match control.snapshot().settings.quality {
        StreamQuality::Auto => ForwardLayer::Auto,
        StreamQuality::Fast => ForwardLayer::Low,
        _ => ForwardLayer::Main,
    }
}

/// The pictures of `tracks` once the host connection has them all: an
/// instruction may come just before the host's track does.
async fn arrived_pictures(
    context: &HostSide,
    tracks: &[(u32, String)],
) -> Result<Vec<Arc<PicturePath>>> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        loop {
            let changed = context.tracks.changed.notified();
            let found = pictures(context, tracks);
            if found.len() == tracks.len() {
                return found;
            }
            changed.await;
        }
    })
    .await
    .context("the host's video tracks did not arrive")
}

/// Until source `source`'s frames are shown (0: the host's).
async fn shown(picture: &PicturePath, source: u64) {
    let mut changes = picture.watch();
    while picture.shown() != source {
        if changes.changed().await.is_err() {
            return;
        }
    }
}

impl NativePeer {
    pub(crate) fn start_forwarding(&self, api: ServerApi, session: String) {
        let (forwarding, context) = self.forwarding_context();
        self.spawn_viewing_task(forwarding.run(
            context,
            self.stream_control_handle(),
            api,
            session,
        ));
    }
}

impl Forwarding {
    /// Follows the host's instructions until the host connection ends.
    async fn run(
        self: Arc<Self>,
        context: HostSide,
        control: StreamControlHandle,
        api: ServerApi,
        session: String,
    ) {
        let mut instructions = control.forward_instructions();
        tracing::info!("following the host's forwarding instructions");
        // The viewer's choice of stream follows its quality setting.
        let chooser = {
            let this = Arc::clone(&self);
            let (control, api, session) = (control.clone(), api.clone(), session.clone());
            let stop = context.stop.clone();
            tokio::spawn(async move {
                let mut told: Option<(String, farwing_protocol::api::ForwardLayer)> = None;
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = tokio::time::sleep(CHOICE_CHECK) => {}
                    }
                    let room = std_mutex_lock(&this.active)
                        .as_ref()
                        .map(|a| a.room.clone());
                    let Some(room) = room else {
                        told = None;
                        continue;
                    };
                    let now = Some((room.clone(), chosen_layer(&control)));
                    if told == now {
                        continue;
                    }
                    let layer = now.as_ref().map(|(_, layer)| *layer).unwrap_or_default();
                    match api.sfu_layer(&room, &session, layer).await {
                        Ok(()) => {
                            tracing::info!(
                                ?layer,
                                "the forwarder knows this viewer's choice of stream"
                            );
                            told = now;
                        }
                        Err(error) => {
                            tracing::debug!(error = %format!("{error:#}"), "choice of stream not sent")
                        }
                    }
                }
            })
        };
        // The host repeats its last instruction on a new route.
        let mut handled = None;
        loop {
            tokio::select! {
                _ = context.stop.cancelled() => break,
                changed = instructions.changed() => if changed.is_err() { break },
            }
            let Some(instruction) = instructions.borrow_and_update().clone() else {
                continue;
            };
            if handled.replace(instruction.generation) == Some(instruction.generation) {
                continue;
            }
            // The same room and tracks with a new frame key: no new connection.
            if let Some(key) = self.rekey(&instruction) {
                let status = match key {
                    Ok(()) => ForwardStatus {
                        generation: instruction.generation,
                        receiving: true,
                        error: String::new(),
                    },
                    Err(error) => ForwardStatus {
                        generation: instruction.generation,
                        receiving: false,
                        error: format!("{error:#}"),
                    },
                };
                control.forward_status(status);
                continue;
            }
            // Other tracks of the same room (another layer, another screen):
            // the old connection plays on until the new one's picture takes
            // over.
            let (replaced, left) = match self.take() {
                Some(old) if old.room == instruction.room => (Some(old), None),
                old => (None, old),
            };
            if let Some(old) = left {
                // The forwarder's picture stays until the host's is back.
                let pictures = pictures(&context, &old.tracks);
                for picture in &pictures {
                    picture.want(0);
                }
                let (api, session) = (api.clone(), session.clone());
                tokio::spawn(async move {
                    let back = futures_util::future::join_all(
                        pictures.iter().map(|picture| shown(picture, 0)),
                    );
                    let _ = tokio::time::timeout(LEAVE_WAIT, back).await;
                    old.stop.cancel();
                    let _ = old.connection.close().await;
                    let _ = api.sfu_unsubscribe(&old.room, &session, old.number).await;
                    tracing::info!(room = %old.room, "left the forwarding room");
                });
            }
            if instruction.room.is_empty() {
                tracing::info!("the host sends the picture directly again");
                continue;
            }
            // A newer instruction ends the wait for this room.
            let mut newer = instructions.clone();
            let reached = match &replaced {
                Some(old) => forward::reached_without_relay(&old.connection).await,
                None => false,
            };
            // The keys the room's frames are sealed with so far: a key
            // change may still be on its way to the frames.
            let keys = replaced
                .as_ref()
                .and_then(|old| old.decrypt.as_ref())
                .map(|decrypt| std_mutex_lock(decrypt).clone());
            let status = match self
                .join(
                    &context,
                    &control,
                    &api,
                    &session,
                    &instruction,
                    reached,
                    keys,
                    &mut newer,
                )
                .await
            {
                Ok(()) => ForwardStatus {
                    generation: instruction.generation,
                    receiving: true,
                    error: String::new(),
                },
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), room = %instruction.room,
                        "cannot receive through the forwarder");
                    let tracks: Vec<(u32, String)> = instruction
                        .tracks
                        .iter()
                        .map(|t| (t.index, t.track.clone()))
                        .collect();
                    if let Some(old) = self.take() {
                        old.stop.cancel();
                        let _ = old.connection.close().await;
                        let _ = api.sfu_unsubscribe(&old.room, &session, old.number).await;
                    }
                    // The picture stays with what showed it, the host's
                    // stream or the room's old connection.
                    let before = replaced.as_ref().map_or(0, |old| u64::from(old.number));
                    for picture in pictures(&context, &tracks) {
                        picture.want(before);
                    }
                    ForwardStatus {
                        generation: instruction.generation,
                        receiving: false,
                        error: format!("{error:#}"),
                    }
                }
            };
            if let Some(old) = replaced {
                if status.receiving {
                    old.stop.cancel();
                    let _ = old.connection.close().await;
                    let _ = api.sfu_unsubscribe(&old.room, &session, old.number).await;
                } else {
                    // The host sends directly again; the old connection is
                    // left once its picture is back.
                    *std_mutex_lock(&self.active) = Some(old);
                }
            }
            control.forward_status(status);
        }
        if let Some(old) = self.take() {
            old.stop.cancel();
            let _ = old.connection.close().await;
        }
        chooser.abort();
    }

    /// `Some` when `instruction` only changes the frame key of the active
    /// room.
    fn rekey(&self, instruction: &MediaForward) -> Option<Result<()>> {
        let active = std_mutex_lock(&self.active);
        let active = active.as_ref()?;
        let tracks: Vec<(u32, String)> = instruction
            .tracks
            .iter()
            .map(|t| (t.index, t.track.clone()))
            .collect();
        if instruction.room != active.room
            || tracks != active.tracks
            || instruction.audio != active.audio
        {
            return None;
        }
        let decrypt = active.decrypt.as_ref()?;
        Some(
            FrameKey::new(instruction.key_id as u8, &instruction.key).map(|key| {
                tracing::info!(key = instruction.key_id, "new forwarded frame key");
                std_mutex_lock(decrypt).add_key(key);
            }),
        )
    }

    async fn join(
        &self,
        context: &HostSide,
        control: &StreamControlHandle,
        api: &ServerApi,
        session: &str,
        instruction: &MediaForward,
        reached: bool,
        keys: Option<Decryptor>,
        newer: &mut watch::Receiver<Option<MediaForward>>,
    ) -> Result<()> {
        // The forwarder's frames take over at their first keyframe.
        let tracks: Vec<(u32, String)> = instruction
            .tracks
            .iter()
            .map(|t| (t.index, t.track.clone()))
            .collect();
        let number = self
            .opened
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let source = u64::from(number);
        let pictures = arrived_pictures(context, &tracks).await?;
        for picture in &pictures {
            picture.want(source);
        }

        let (connection, rtcp_timing) = forward::open(
            farwing_net::rtc::controller::rtc_ice_servers(&context.ice_servers),
            crate::transport::nat::settings::load().aggressive_punching,
            tracks.len(),
            !instruction.audio.is_empty(),
        )
        .await?;
        let stop = context.stop.child_token();
        let ssrcs = Arc::new(StdMutex::new(BTreeMap::new()));
        let ssrcs_wanted = ssrcs.clone();
        let decrypt = match instruction.mode.as_str() {
            "e2ee" => {
                let mut keys = keys.unwrap_or_default();
                keys.add_key(FrameKey::new(instruction.key_id as u8, &instruction.key)?);
                Some(Arc::new(StdMutex::new(keys)))
            }
            "compatible" => None,
            other => bail!("unknown forwarding mode {other}"),
        };
        // Forwarder track ID → this viewer's track index.
        let indexes: BTreeMap<String, i32> = instruction
            .tracks
            .iter()
            .map(|t| (t.track.clone(), t.index as i32))
            .collect();
        let (state_tx, mut state) = watch::channel(RTCPeerConnectionState::New);
        connection.on_peer_connection_state_change(Box::new(move |s| {
            tracing::info!(state = ?s, "forwarder connection state changed");
            let _ = state_tx.send(s);
            Box::pin(async {})
        }));
        let (first_tx, mut first) = watch::channel(false);
        {
            let context = context.clone();
            let stop = stop.clone();
            let ssrcs = ssrcs.clone();

            let control = control.clone();
            let decrypt = decrypt.clone();
            let weak = Arc::downgrade(&connection);
            connection.on_track(Box::new(move |track, receiver, _| {
                if track.kind() == RTPCodecType::Audio {
                    if let Some(owner) = context.workers.upgrade() {
                        let _ = owner.spawn_in(
                            stop.clone(),
                            play_forwarded_audio(track, control.audio(), decrypt.clone()),
                        );
                    }
                    return Box::pin(async {});
                }
                let Some(index) = indexes.get(&track.id()).copied() else {
                    tracing::debug!(track = %track.id(), "unexpected forwarded track");
                    return Box::pin(async {});
                };
                let Some(track_source) = context.tracks.get(index) else {
                    tracing::warn!(
                        index,
                        "forwarded track for a track this viewer does not have"
                    );
                    return Box::pin(async {});
                };
                let (Some(owner), Some(connection)) = (context.workers.upgrade(), weak.upgrade())
                else {
                    return Box::pin(async {});
                };
                std_mutex_lock(&ssrcs).insert(index, track.ssrc());
                let _ = first_tx.send(true);
                let stop = stop.clone();
                let context = context.clone();

                let control = control.clone();
                let rtcp_timing = rtcp_timing.clone();
                let decrypt = decrypt.clone();
                let _ = owner.spawn_in(stop.clone(), async move {
                    let parameters = ReceiveParameters::of(&receiver.get_parameters().await);
                    let codec = track.codec();
                    let remote_ntp =
                        Arc::new(StdMutex::new(RemoteNtpEstimator::new(Instant::now())));
                    let Some(owner) = context.workers.upgrade() else {
                        return;
                    };
                    // The forwarder does not answer for the host's clock: the
                    // host connection's round trip stands in for this path's.
                    let (assumed, rtt, ssrc) = (
                        rtcp_timing.clone(),
                        context.rtt_micros.clone(),
                        track.ssrc(),
                    );
                    let _ = owner.spawn_in(stop.clone(), async move {
                        let mut ticks = tokio::time::interval(Duration::from_secs(1));
                        loop {
                            ticks.tick().await;
                            assumed.assume_rtt(
                                ssrc,
                                Duration::from_micros(
                                    rtt.load(std::sync::atomic::Ordering::Relaxed),
                                ),
                            );
                        }
                    });
                    let _ = owner.spawn_in(
                        stop.clone(),
                        observe_remote_ntp(
                            Arc::clone(&receiver),
                            track.ssrc(),
                            Arc::clone(&remote_ntp),
                            rtcp_timing,
                        ),
                    );
                    tracing::info!(index, ssrc = track.ssrc(), codec = %codec.capability.mime_type,
                        "forwarded video track selected");
                    let _ = send_picture_loss_indication(&connection, track.ssrc()).await;
                    let audio = control.audio();
                    receive_video(
                        track,
                        track_source.started.subscribe(),
                        track_source.keyframe_tx.clone(),
                        VideoTrack {
                            workers: context.workers.clone(),
                            stop,
                            parameters,
                            extmap_allow_mixed: false,
                            connection,
                            video_annexb_sinks: Arc::clone(&track_source.sinks),
                            performance: Arc::new(track_source.performance.clone()),
                            nack_rtt_micros: context.rtt_micros.clone(),
                            remote_ntp,
                            recovery: Box::new(control),
                            playout: Box::new(move || audio.video_playout(true)),
                            decrypt: decrypt.map(open_frame),
                            picture: track_source.picture.clone(),
                            source,
                        },
                    )
                    .await;
                });
                Box::pin(async {})
            }));
        }
        *std_mutex_lock(&self.active) = Some(Active {
            number,
            room: instruction.room.clone(),
            audio: instruction.audio.clone(),
            tracks: instruction
                .tracks
                .iter()
                .map(|t| (t.index, t.track.clone()))
                .collect(),
            decrypt,
            connection: connection.clone(),
            stop,
            ssrcs,
        });
        let offer = forward::offer(&connection, reached).await?;
        let tracks = instruction
            .tracks
            .iter()
            .map(|t| t.track.clone())
            .chain((!instruction.audio.is_empty()).then(|| instruction.audio.clone()))
            .collect();
        let subscription = api
            .sfu_subscribe(
                &instruction.room,
                session,
                number,
                offer,
                Some(tracks),
                chosen_layer(control),
            )
            .await
            .context("subscribe to the forwarding room")?;
        connection
            .set_remote_description(RTCSessionDescription::answer(subscription.answer)?)
            .await
            .context("install the forwarder's answer")?;
        let connected = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let mut switched_at = None::<Instant>;
            let mut asked_at = None::<Instant>;
            loop {
                // The keyframe asked for when the connection came up may have
                // gone by just before it: ask again while none came through.
                let up = *first.borrow() && *state.borrow() == RTCPeerConnectionState::Connected;
                let since = asked_at.get_or_insert_with(Instant::now);
                if !up {
                    *since = Instant::now();
                } else if since.elapsed() >= KEYFRAME_AGAIN
                    && pictures.iter().any(|p| p.shown() != source)
                {
                    *since = Instant::now();
                    let ssrcs: Vec<u32> = std_mutex_lock(&ssrcs_wanted).values().copied().collect();
                    for ssrc in ssrcs {
                        tracing::debug!(
                            ssrc,
                            "no keyframe through the forwarder yet; asking again"
                        );
                        let _ = send_picture_loss_indication(&connection, ssrc).await;
                    }
                }
                // Done once the pictures come through the forwarder (the
                // host's stream stops then); a track may lag a little.
                let switched = pictures.iter().filter(|p| p.shown() == source).count();
                if switched > 0 {
                    switched_at.get_or_insert_with(Instant::now);
                }
                let pictures_done = switched == pictures.len()
                    || switched_at.is_some_and(|at| at.elapsed() >= OTHER_TRACKS_WAIT);
                if *state.borrow_and_update() == RTCPeerConnectionState::Connected
                    && *first.borrow_and_update()
                    && pictures_done
                {
                    return Ok(());
                }
                if matches!(
                    *state.borrow(),
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) {
                    bail!("the forwarder connection failed");
                }
                tokio::select! {
                    r = state.changed() => r?,
                    r = first.changed() => r?,
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                    r = newer.changed() => {
                        r?;
                        let generation = newer.borrow_and_update().as_ref().map(|n| n.generation);
                        if generation != Some(instruction.generation) {
                            bail!("superseded by a newer instruction");
                        }
                    }
                }
            }
        })
        .await;
        match connected {
            Ok(result) => result?,
            // Media flows but no keyframe made it (a slow downlink): the
            // picture switches at the next one, as it would have to anyway.
            Err(_) if *state.borrow() == RTCPeerConnectionState::Connected && *first.borrow() => {
                tracing::info!(
                    "no keyframe through the forwarder yet; receiving through it anyway"
                );
            }
            Err(_) => bail!("no media from the forwarder in time"),
        }
        tracing::info!(room = %instruction.room, %session, mode = %instruction.mode,
            tracks = instruction.tracks.len(), "receiving through the forwarder");
        Ok(())
    }
}

fn open_frame(decrypt: Arc<StdMutex<Decryptor>>) -> OpenFrame {
    use crate::media::{VideoCodec, frame_crypto::Codec};
    Arc::new(move |codec, frame| {
        let codec = match codec {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
            VideoCodec::Av1 => Codec::Av1,
        };
        std_mutex_lock(&decrypt).decrypt(codec, frame)
    })
}

/// The forwarder's sound in place of the host's until the track ends
/// (`deployment-design.md` §5.4).
async fn play_forwarded_audio(
    track: Arc<webrtc::track::track_remote::TrackRemote>,
    audio: crate::media::audio::AudioPlayback,
    decrypt: Option<Arc<StdMutex<Decryptor>>>,
) {
    let codec = track.codec().capability;
    let Some(generation) =
        audio.select_forwarded(&codec.mime_type, codec.clock_rate, codec.channels)
    else {
        return;
    };
    tracing::info!(ssrc = track.ssrc(), "forwarded sound selected");
    /// The host's sound plays again however the track ends.
    struct Restore(crate::media::audio::AudioPlayback, u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            self.0.end_forwarded(self.1);
        }
    }
    let _restore = Restore(audio.clone(), generation);
    receive_audio(
        track,
        None,
        Some(move |data: bytes::Bytes, timestamp, sequence| {
            let data = match &decrypt {
                Some(decrypt) => match std_mutex_lock(decrypt)
                    .decrypt(crate::media::frame_crypto::Codec::Opus, &data)
                {
                    Ok(plain) => bytes::Bytes::from(plain),
                    Err(_) => return,
                },
                None => data,
            };
            audio.receive(generation, data, timestamp, sequence);
        }),
    )
    .await;
}
