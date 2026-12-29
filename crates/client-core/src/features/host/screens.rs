//! Host screen and camera orchestration for a participant's negotiated tracks.
//! A host shares the inventory monitor and camera devices between participants.
mod actions;
mod backend;
mod cameras;
mod headless;
mod inventory;
mod messages;
mod tracks;

use crate::features::host::{input::Access as _, lock};
use crate::i18n::t;
use crate::media::{
    capture, desktop_tracks,
    publish::{VideoConfig, format::Negotiated},
};
use crate::session::host::peer::{
    channels,
    media::{self, Access as _},
};
use anyhow::{Context, Result, ensure};
pub use backend::{Access, Backend, Fallback, Layout, Scale, Target};
use farwing_net::send::{Timeline, Transport, VideoTrack};
pub use inventory::Monitor;
pub use messages::{display_list, receive_session};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use webrtc::{
    peer_connection::RTCPeerConnection, rtp_transceiver::rtp_sender::RTCRtpSender,
    track::track_local::TrackLocal,
};

#[derive(Clone)]
pub struct Inventory<T> {
    /// When the read began: an older read does not undo a newer one.
    pub read_at: std::time::Instant,
    pub targets: Vec<T>,
    pub screens: Vec<capture::Screen>,
    /// `None` when the layout could not be read (a topology in change):
    /// the screens are still maintained.
    pub layout: Option<super::displays::SavedTopology>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Published {
    /// Automatic quality: `target` is the tier it settled at.
    pub automatic: bool,
    pub hdr: bool,
    pub source: capture::Source,
    pub capturing: bool,
    pub visible: bool,
    pub target: crate::media::publish::parameters::Target,
    pub fps: u32,
    pub format: crate::media::publish::format::Format,
    pub budget_size: (u32, u32),
    pub encoder: Option<crate::media::publish::format::Backend>,
    pub capture: String,
}
impl Published {
    /// The display it shows: a screen's ID or a camera's display ID.
    pub fn display_id(&self) -> i32 {
        match &self.source {
            capture::Source::Screen(screen) => screen.id,
            capture::Source::Camera(camera) => super::cameras::display_id(&camera.camera),
        }
    }
    /// The screen it shows (-1: not a screen).
    pub fn screen_id(&self) -> i32 {
        self.source.screen().map_or(-1, |s| s.id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenInfo<T> {
    pub screen: capture::Screen,
    /// The mode before this session changed the layout.
    pub initial: Option<(u32, u32)>,
    pub target: Option<T>,
    pub kind: crate::features::stream_control::wire::DisplayKind,
}
use channels::Ready;

pub struct Reports<T> {
    pub media_ready: Arc<Ready>,
    pub catalog: Mutex<Vec<ScreenInfo<T>>>,
    pub current: AtomicI32,
    pub publications: Vec<Mutex<Option<watch::Receiver<Published>>>>,
    pub pointers: Vec<Arc<Mutex<Option<capture::Snapshot>>>>,
    pub changed: watch::Sender<u64>,
    /// `VideoFeedback` of this participant, by track SSRC.
    pub recovery: Arc<crate::media::publish::recovery::Inbox>,
    /// The participant's picture goes through the forwarder: its tracks
    /// take no frames themselves once it receives from there
    /// (`docs/protocol/deployment-design.md` §5.4).
    pub forwarded: Arc<crate::features::host::forwarding::Flags>,
}
impl<T> Reports<T> {
    pub fn notify(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }
    pub fn media(&self) -> Vec<(usize, Published)> {
        self.publications
            .iter()
            .enumerate()
            .filter_map(|(index, rx)| lock(rx).as_ref().map(|rx| (index, rx.borrow().clone())))
            .collect()
    }
}

pub struct Slot<L> {
    /// What the track shows now.
    pub source: Option<capture::Source>,
    /// The camera it shows, among the host's viewers of it.
    camera: Option<std::sync::Arc<crate::features::host::cameras::Use>>,
    /// The screen a stopped screen track keeps, to resume.
    pub suspended: Option<capture::Screen>,
    pub config: Arc<Mutex<VideoConfig>>,
    pub negotiated: Arc<Negotiated>,
    pub transport: Transport,
    pub sender: Arc<RTCRtpSender>,
    track: Arc<VideoTrack>,
    clock: Arc<Timeline>,
    worker: Option<media::Worker>,
    observer: Option<tokio::task::JoinHandle<()>>,
    lease: Option<L>,
    awaiting_source: bool,
}
impl<L> Slot<L> {
    /// The screen the track shows, if it shows one.
    pub fn screen(&self) -> Option<&capture::Screen> {
        self.source.as_ref().and_then(capture::Source::screen)
    }
    /// The display it shows: a screen's ID or a camera's display ID.
    pub fn display_id(&self) -> Option<i32> {
        match self.source.as_ref()? {
            capture::Source::Screen(screen) => Some(screen.id),
            capture::Source::Camera(camera) => {
                Some(crate::features::host::cameras::display_id(&camera.camera))
            }
        }
    }
}
pub struct Screens<B: Backend> {
    /// When the inventory applied last was read.
    inventory_read: std::time::Instant,
    pub displays: Arc<B::Layout>,
    layout_released: bool,
    pub slots: Vec<Slot<B::Lease>>,
    pub reports: Arc<Reports<B::Target>>,
    connection: std::sync::Weak<RTCPeerConnection>,
    lease: B::Lease,
    cancel: CancellationToken,
    connected: Arc<AtomicBool>,
    base: VideoConfig,
    /// The stream this participant asked for.
    stream: farwing_protocol::session::StreamSettings,
    source_generation: u16,
    initial: Option<capture::Screen>,
    deferred: Option<Deferred>,
    headless: headless::State,
    receiver: crate::media::publish::parameters::ReceiverCap,
    /// When the controller's receive statistics were last logged.
    stats_logged: Option<std::time::Instant>,
    /// This participant's parameters by camera ID (its `CameraParams`).
    camera_params: std::collections::HashMap<String, crate::media::camera::Params>,
    /// A session for the cameras only: the displays stay as they are.
    camera_only: bool,
    /// Hearing the host's microphone (`audio_1`).
    listen: Option<B::Listen>,
}
pub struct Deferred {
    pub options: crate::features::stream_control::publisher::ConnectOptions,
    pub encoding: crate::media::publish::EncodingSettings,
}
impl<B: Backend> Screens<B> {
    /// The controller's decode health; caps the frame rate of every stream
    /// while its decoder falls behind.
    pub fn receiver_stats(&mut self, stats: &crate::features::stream_control::wire::ReceiverStats) {
        let cap = self
            .receiver
            .report(stats.receive_fps, stats.decode_fps, stats.decode_delay_ms);
        if self
            .stats_logged
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(10))
        {
            self.stats_logged = Some(std::time::Instant::now());
            tracing::info!(
                receive_fps = stats.receive_fps,
                decode_fps = stats.decode_fps,
                render_fps = stats.render_fps,
                decode_delay_ms = stats.decode_delay_ms,
                dropped_frames = stats.dropped_frames,
                "controller receive statistics"
            );
        }
        if self.base.receiver_fps != cap {
            tracing::info!(
                cap,
                decode_fps = stats.decode_fps,
                receive_fps = stats.receive_fps,
                decode_delay_ms = stats.decode_delay_ms,
                "controller decoder frame-rate cap changed"
            );
        }
        self.base.receiver_fps = cap;
        for slot in &self.slots {
            let mut config = lock(&slot.config);
            if config.receiver_fps != cap {
                config.receiver_fps = cap;
                config.revision = config.revision.wrapping_add(1);
            }
        }
    }
    /// Whether the participant watches the picture (not audio only): only
    /// those watching share the viewers' stream and take part in forwarding.
    fn watching(&self, watching: bool) {
        if let Some(key) = self.lease.participant() {
            crate::features::host::participants::set_watching(key, watching);
            self.lease.set_eligible(key, watching);
        }
    }
    pub async fn resume_capture(&mut self) -> Result<()> {
        self.watching(true);
        // A camera session shows what its viewer opens.
        if self.camera_only {
            return Ok(());
        }
        if let Some(id) = self.prepare_video().await? {
            return self.start(id).await;
        }
        self.refresh()?;
        let ids: Vec<_> = self
            .slots
            .iter()
            .filter_map(|s| s.screen().or(s.suspended.as_ref()))
            .filter(|s| {
                self.info(s.id)
                    .is_ok_and(|v| v.screen.identity == s.identity)
            })
            .map(|s| s.id)
            .collect();
        if !ids.is_empty() {
            for id in ids {
                self.start(id).await?;
            }
            return Ok(());
        }
        let current = {
            let catalog = lock(&self.reports.catalog);
            catalog
                .iter()
                .find(|s| s.screen.primary)
                .or(catalog.first())
                .map(|s| s.screen.id)
        };
        if let Some(id) = current {
            return self.start(id).await;
        }
        let index = 0;
        self.slots[index].suspended = self.initial.clone();
        self.slots[index].awaiting_source = true;
        self.maintain_headless().await?;
        ensure!(
            self.slots.iter().any(|s| s.screen().is_some()),
            "{}",
            t().features.screen_none_not_restored
        );
        Ok(())
    }
    pub async fn prepare_video(&mut self) -> Result<Option<i32>> {
        let Some(deferred) = self.deferred.as_ref() else {
            return Ok(None);
        };
        let camera_only = self.camera_only;
        let preparation = async {
            // A camera session leaves the displays as they are: the primary
            // screen only stands in for the encoder check.
            let screen = if camera_only {
                B::screens()?
                    .into_iter()
                    .min_by_key(|s| !s.primary)
                    .context(t().features.screen_none_not_restored)?
            } else {
                self.displays.prepare(deferred.options.clone()).await?
            };
            let media = self
                .lease
                .capabilities(screen.clone(), deferred.encoding.gpu_compatibility)
                .await?;
            let mut options = deferred.options.clone();
            options.stream = self.stream;
            B::Lease::negotiate(&options, screen, &media, deferred.encoding)
        }
        .await;
        let prepared = match preparation {
            Ok(prepared) => prepared,
            Err(error) => {
                if !camera_only && let Err(restore) = self.displays.rollback_preparation().await {
                    tracing::error!(%restore,"failed video preparation layout recovery");
                }
                return Err(error);
            }
        };
        self.base = prepared.config;
        self.initial = Some(prepared.screen.clone());
        for slot in &mut self.slots {
            let negotiated = Arc::new(prepared.negotiated.for_track());
            slot.track.configure(negotiated.clone());
            slot.negotiated = negotiated;
            *lock(&slot.config) = prepared.config;
        }
        self.reports
            .current
            .store(prepared.screen.id, Ordering::Release);
        self.deferred = None;
        self.refresh()?;
        self.reports.notify();
        Ok(Some(prepared.screen.id))
    }
    pub fn stream(&self) -> farwing_protocol::session::StreamSettings {
        self.stream
    }
    /// This participant asks for `settings`: every track it has (shown or
    /// stopped) and the ones it starts take them.
    pub fn set_stream(&mut self, settings: farwing_protocol::session::StreamSettings) {
        self.stream = settings;
        self.base = crate::features::stream_control::publisher::config_of(
            &settings,
            self.base.auto_tier,
            self.base,
        );
        for slot in &self.slots {
            let Some(screen) = slot.screen().or(slot.suspended.as_ref()) else {
                continue;
            };
            let mut config = lock(&slot.config);
            if let Err(error) = crate::features::stream_control::publisher::configure(
                &settings,
                screen,
                &mut config,
                &slot.negotiated,
            ) {
                tracing::warn!(screen = screen.id, error = %format!("{error:#}"), "stream settings not applied to a track");
            }
        }
        self.reports.notify();
    }
    /// The stream as this participant gets it.
    pub fn stream_state(&self) -> crate::features::stream_control::wire::StreamState {
        use crate::features::stream_control::wire::{self, Quality};
        use crate::media::geometry::Tier;
        use crate::media::publish::parameters::Target;
        let revision = *self.reports.changed.borrow();
        let tracks = self
            .reports
            .media()
            .into_iter()
            .filter(|(_, state)| state.capturing)
            .map(|(index, state)| wire::TrackState {
                track: index as u32,
                screen: state.display_id(),
                codec: wire::Codec::of(Some(state.format.codec.session())) as i32,
                chroma444: state.format.chroma == 3,
                hdr: state.hdr,
                bit10: state.format.depth == 10,
                quality: match state.target {
                    Target::Tier(Tier::P720) => Quality::Low,
                    Target::Tier(Tier::P1080) => Quality::Standard,
                    Target::Tier(Tier::P1440) => Quality::High,
                    Target::Tier(Tier::P2160) => Quality::Ultra,
                    Target::Custom { .. } => Quality::Custom,
                    Target::Lossless => Quality::Lossless,
                } as i32,
                fps: state.fps,
                hardware: state
                    .encoder
                    .is_some_and(|b| b != crate::media::publish::format::Backend::Software),
                encoder: state
                    .encoder
                    .map(|b| b.name().to_owned())
                    .unwrap_or_default(),
                capture: state.capture,
            })
            .collect();
        wire::StreamState {
            revision,
            settings: Some(self.stream.into()),
            limits: Some(self.slots[0].negotiated.limits()),
            tracks,
        }
    }
    /// The tier automatic quality settled at for this participant, if it
    /// runs in automatic quality.
    pub fn settled_tier(reports: &Reports<B::Target>) -> Option<crate::media::geometry::Tier> {
        reports
            .media()
            .into_iter()
            .find(|(_, state)| state.capturing && state.automatic)
            .map(|(_, state)| state.target.tier())
    }
    pub fn authorization(&self) -> B::Lease {
        self.lease.clone()
    }
    pub async fn new(
        connection: Arc<RTCPeerConnection>,
        lease: B::Lease,
        cancel: CancellationToken,
        connected: Arc<AtomicBool>,
        initial: VideoConfig,
        stream: farwing_protocol::session::StreamSettings,
        negotiated: Arc<Negotiated>,
        network: Transport,
        selected: Option<capture::Screen>,
        displays: Arc<B::Layout>,
        deferred: Option<Deferred>,
        camera_only: bool,
    ) -> Result<Self> {
        let reports = Arc::new(Reports {
            media_ready: Arc::new(Ready::default()),
            catalog: Mutex::default(),
            current: AtomicI32::new(selected.as_ref().map_or(-1, |s| s.id)),
            publications: (0..desktop_tracks::VIDEO.len())
                .map(|_| Mutex::new(None))
                .collect(),
            pointers: (0..desktop_tracks::VIDEO.len())
                .map(|_| Arc::default())
                .collect(),
            changed: watch::channel(0).0,
            recovery: Arc::default(),
            forwarded: Arc::default(),
        });
        let mut slots = Vec::new();
        for (index, id) in desktop_tracks::VIDEO.into_iter().enumerate() {
            let negotiated = Arc::new(negotiated.for_track());
            let transport = if index == 0 {
                network.clone()
            } else {
                network.fork(index)
            };
            let track = Arc::new(VideoTrack::named(
                id,
                initial.format.codec,
                negotiated.clone(),
            ));
            let sender = connection
                .add_track(track.clone() as Arc<dyn TrackLocal + Send + Sync>)
                .await?;
            let parameters = sender.get_parameters().await;
            for encoding in parameters.encodings {
                transport.register_ssrc(encoding.ssrc);
            }
            slots.push(Slot {
                source: None,
                camera: None,
                suspended: None,
                config: Arc::new(Mutex::new(initial)),
                negotiated,
                transport,
                sender,
                track,
                clock: Timeline::new(),
                worker: None,
                observer: None,
                lease: None,
                awaiting_source: false,
            });
        }
        let mut state = Self {
            layout_released: false,
            inventory_read: std::time::Instant::now(),
            displays,
            slots,
            reports,
            connection: Arc::downgrade(&connection),
            lease,
            cancel,
            connected,
            base: initial,
            stream,
            source_generation: 0,
            initial: selected.clone(),
            deferred,
            headless: Default::default(),
            receiver: Default::default(),
            stats_logged: None,
            camera_params: Default::default(),
            camera_only,
            listen: None,
        };
        state.apply_inventory(&B::inventory(true)?)?;
        if let Some(selected) = selected {
            state.start_at(0, selected, initial).await?;
        }
        Ok(state)
    }
    pub fn refresh(&mut self) -> Result<()> {
        self.apply_inventory(&B::inventory(false)?)
    }
    fn apply_inventory(&mut self, inventory: &Inventory<B::Target>) -> Result<()> {
        let Inventory {
            read_at,
            targets,
            screens,
            layout,
        } = inventory;
        if let Some(layout) = layout {
            self.displays.observe_layout(layout)?;
        }
        let mut catalog = Vec::new();
        for mut screen in screens.iter().cloned() {
            let mut target = targets
                .iter()
                .find(|target| {
                    screen
                        .identity
                        .as_ref()
                        .map_or(target.source() == screen.device_name, |identity| {
                            *identity == target.identity()
                        })
                })
                .cloned();
            let kind = self.displays.annotate(&mut screen, &mut target)?;
            catalog.push(ScreenInfo {
                initial: self.displays.initial_size(&screen),
                screen,
                target,
                kind,
            });
        }
        self.inventory_read = self.inventory_read.max(*read_at);
        let mut old = lock(&self.reports.catalog);
        if *old != catalog {
            *old = catalog;
            drop(old);
            self.reports.notify();
        }
        Ok(())
    }
    pub fn info(&self, id: i32) -> Result<ScreenInfo<B::Target>> {
        lock(&self.reports.catalog)
            .iter()
            .find(|s| s.screen.id == id)
            .cloned()
            .ok_or_else(|| {
                crate::features::host::displays::refuse(
                    farwing_protocol::peer::error_code::NOT_FOUND,
                    crate::features::stream_control::wire::display_reason::NOT_FOUND,
                )
            })
    }
    /// This participant's view of the displays.
    pub fn display_list(&self) -> crate::features::stream_control::wire::Displays {
        let revision = *self.reports.changed.borrow();
        let catalog = lock(&self.reports.catalog).clone();
        let requested = self.reports.current.load(Ordering::Acquire);
        let active = if catalog.iter().any(|s| s.screen.id == requested) {
            requested
        } else {
            catalog.first().map_or(-1, |s| s.screen.id)
        };
        let tracks: BTreeMap<_, _> = self
            .reports
            .media()
            .into_iter()
            .filter(|(_, state)| state.capturing)
            .map(|(index, state)| (state.display_id(), index))
            .collect();
        let catalog: &[ScreenInfo<B::Target>] = if self.camera_only { &[] } else { &catalog };
        let mut list = display_list(catalog, &tracks, active, revision);
        list.displays.extend(self.camera_displays(&tracks));
        list
    }
}

impl<B: Backend> channels::Screens for Screens<B> {
    type Lease = B::Lease;
    type Inventory = Inventory<B::Target>;

    fn hello() -> crate::protocol::peer::Hello {
        B::hello()
    }
    fn authorization(&self) -> B::Lease {
        self.authorization()
    }

    async fn receive(
        &mut self,
        data: &[u8],
    ) -> anyhow::Result<crate::features::stream_control::publisher::Received> {
        receive_session(self, data).await
    }

    async fn maintain(&mut self, inventory: Option<&Self::Inventory>) -> anyhow::Result<()> {
        self.maintain(inventory).await
    }

    fn publication(&self) -> channels::Publication {
        channels::Publication {
            displays: self.display_list(),
            stream: self.stream_state(),
            capturing: self.reports.media().iter().any(|(_, s)| s.capturing),
            cameras: self.camera_list(),
        }
    }
}
