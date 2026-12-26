//! One desktop sound source per authorized device connection, shared by all screens;
//! the forwarder uplink has one more for the forwarded participants.
#[cfg(test)]
mod tests;

use super::lock;
use crate::i18n::t;
use crate::media::audio::{
    encoder::Config,
    source::{BLOCK, Frame, Source},
};
use anyhow::Result;
use crossbeam_queue::ArrayQueue;
use farwing_net::send::audio::RATE;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub use super::settings::{AudioApps, AudioDevice as Device, AudioMode, DefaultDevices};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub device: Option<Device>,
    pub apps: AudioApps,
}

impl Selection {
    /// Application capture spans outputs. Remember the owner's chosen device
    /// so it is restored when switching back to system audio.
    pub fn endpoint(&self) -> Option<&Device> {
        self.device.as_ref().filter(|_| self.app_filter().is_none())
    }

    /// Empty exclusion keeps the normal device. Empty inclusion stays on
    /// the application route and must deliver silence.
    pub fn app_filter(&self) -> Option<(AudioMode, &std::collections::BTreeSet<String>)> {
        let names = self.apps.selected()?;
        (self.apps.mode == AudioMode::Only || !names.is_empty()).then_some((self.apps.mode, names))
    }
}

pub struct Application {
    pub name: String,
    pub playing: bool,
    pub multiple: bool,
}

#[derive(Clone, Default)]
pub struct Inventory {
    pub devices: Vec<Device>,
    pub applications: Option<Arc<[Application]>>,
    pub error: Option<String>,
    pub pending: bool,
    pub updated: Option<Instant>,
}

#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Status {
    pub configured: bool,
    pub capturing: bool,
    pub device: String,
    pub error: Option<String>,
    pub packets: u64,
    #[serde(default)]
    pub target_bitrate: u32,
}
/// Who a desktop sound source is for: a participant (its lease), or the
/// forwarder uplink (the host's settings, no grant of its own).
pub trait AudioOwner: Send + Sync {
    fn requested(&self) -> bool;
    fn granted(&self) -> bool;
    fn audio_quality(&self) -> crate::media::audio::encoder::Quality;
    fn audio_selection_changes(&self) -> tokio::sync::watch::Receiver<Selection>;
    fn audio_status(&self, status: Status);
    /// The owner asks the desktop's sound to leave out this device's calls.
    fn exclude_calls(&self) -> bool;
}

pub type Samples = Arc<dyn Fn([f32; BLOCK * 2], Instant) + Send + Sync>;

/// Devices, endpoint handles and subscriptions stay on the capture thread.
pub trait Backend: 'static {
    type Transmitter: Default + Send + Sync;
    type Devices;
    type Endpoint;
    type Capture;
    type Route: Clone + Eq;
    const INCLUDE_ALL: Self::Route;

    fn sent(transmitter: &Self::Transmitter) -> u64;
    fn devices() -> Result<Self::Devices>;
    fn changes(devices: &Self::Devices, selected: Option<&str>) -> Changes;
    fn endpoint(devices: &Self::Devices, selected: Option<&str>) -> Result<Option<Self::Endpoint>>;
    fn id(endpoint: &Self::Endpoint) -> &str;
    fn source_name(endpoint: &Self::Endpoint, route: &Self::Route) -> String;
    fn route(selection: &Selection, exclude_calls: bool) -> Result<Self::Route>;
    fn subscribe(
        endpoint: &Self::Endpoint,
        route: Self::Route,
        samples: Samples,
    ) -> Result<Self::Capture>;
    /// True while the device is producing audio.
    fn poll(capture: &mut Self::Capture) -> Result<bool>;
}

#[derive(Default)]
pub struct Changes {
    pub refresh: bool,
    pub rebuild: bool,
}

struct Shared<B: Backend> {
    lease: Arc<dyn AudioOwner>,
    /// The participant gets the forwarder's sound while this is set.
    forwarded: Mutex<Option<Arc<super::forwarding::Flags>>>,
    /// End-to-end forwarding: frames are encrypted before packetization.
    cipher: Mutex<Option<crate::media::publish::sending::Cipher>>,
    cancel: CancellationToken,
    connected: Arc<AtomicBool>,
    encoding: Mutex<Option<Config>>,
    quality_control: AtomicBool,
    remote_quality: AtomicU32,
    quality_report: Mutex<(u64, Option<(crate::media::audio::encoder::Quality, u32)>)>,
    status: Mutex<Status>,
    generation: AtomicU64,
    active: AtomicBool,
    media_allowed: AtomicBool,
    recover: AtomicBool,
    stopped: AtomicBool,
    frames: ArrayQueue<Frame>,
    wake: Notify,
    report_wake: Notify,
    transmitter: B::Transmitter,
    transport: farwing_net::send::Transport,
}
pub struct Audio<B: Backend>(Arc<Shared<B>>);

impl<B: Backend> Clone for Audio<B> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<B: Backend> Audio<B> {
    pub fn new(
        lease: Arc<dyn AudioOwner>,
        cancel: CancellationToken,
        connected: Arc<AtomicBool>,
        transport: farwing_net::send::Transport,
    ) -> Self {
        Self(Arc::new(Shared {
            lease,
            forwarded: Mutex::default(),
            cipher: Mutex::default(),
            cancel,
            connected,
            encoding: Mutex::default(),
            quality_control: AtomicBool::new(false),
            remote_quality: AtomicU32::new(0),
            quality_report: Mutex::new((0, None)),
            status: Mutex::default(),
            generation: AtomicU64::new(0),
            active: AtomicBool::new(false),
            media_allowed: AtomicBool::new(true),
            recover: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            frames: ArrayQueue::new(10),
            wake: Notify::new(),
            report_wake: Notify::new(),
            transmitter: B::Transmitter::default(),
            transport,
        }))
    }
    pub fn enable_quality_control(&self, audio_only: bool) {
        self.0.quality_control.store(true, Ordering::Release);
        if audio_only {
            self.0.remote_quality.store(256, Ordering::Relaxed);
        }
    }
    fn quality(&self) -> crate::media::audio::encoder::Quality {
        let kbps = self.0.remote_quality.load(Ordering::Relaxed);
        if kbps == 0 {
            self.0.lease.audio_quality()
        } else {
            crate::media::audio::encoder::Quality { kbps }
        }
    }
    fn quality_status(&self) -> Option<(u64, crate::media::audio::encoder::Quality, Config)> {
        let mut report = lock(&self.0.quality_report);
        let quality = self.quality();
        let config = (*lock(&self.0.encoding))?.quality(quality);
        let values = (quality, config.bitrate);
        if report.1 != Some(values) {
            report.0 = report.0.wrapping_add(1);
            report.1 = Some(values);
        }
        Some((report.0, quality, config))
    }
    /// The rate push for the controller (while quality control is on).
    pub fn quality_state(&self) -> Option<Vec<u8>> {
        if !self.0.quality_control.load(Ordering::Acquire) {
            return None;
        }
        let (revision, quality, config) = self.quality_status()?;
        Some(crate::protocol::audio_control::push(
            crate::protocol::audio_control::AudioState {
                revision,
                kbps: quality.kbps,
                effective_bps: config.bitrate,
            },
        ))
    }
    /// The answer to a controller's rate request; `None` for other frames.
    pub fn quality_request(&self, bytes: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        use crate::protocol::audio_control::{self, AudioState, Body, reason};
        let Some(received) = audio_control::decode(bytes)? else {
            return Ok(None);
        };
        let (
            id,
            Ok(audio_control::AudioMessage {
                body: Some(Body::Request(request)),
            }),
        ) = (received.request_id, received.body)
        else {
            anyhow::bail!("unexpected audio control message");
        };
        anyhow::ensure!(id != 0 && !received.response, "audio request without an ID");
        let kbps = request.kbps;
        let result = (|| {
            if !self.0.quality_control.load(Ordering::Acquire) {
                return Err(reason::NOT_NEGOTIATED);
            }
            if (crate::media::audio::encoder::Quality { kbps })
                .validate()
                .is_err()
            {
                return Err(reason::INVALID_QUALITY);
            }
            if !self.allowed() {
                return Err(reason::NOT_ALLOWED);
            }
            self.0.remote_quality.store(kbps, Ordering::Relaxed);
            self.0.wake.notify_one();
            let (revision, quality, config) =
                self.quality_status().ok_or(reason::NOT_NEGOTIATED)?;
            Ok(AudioState {
                revision,
                kbps: quality.kbps,
                effective_bps: config.bitrate,
            })
        })();
        Ok(Some(audio_control::response(id, result)))
    }
    pub fn configure(&self, encoding: Option<Config>) {
        let mut current = lock(&self.0.encoding);
        if *current != encoding {
            self.0.recover.store(false, Ordering::Release);
            self.invalidate();
            *current = encoding;
            tracing::info!(?encoding, "host desktop audio negotiated");
        }
    }
    pub fn set_media_allowed(&self, allowed: bool) {
        if self.0.media_allowed.swap(allowed, Ordering::AcqRel) != allowed {
            self.invalidate();
        }
    }
    /// While `forwarded` is set, the forwarder carries this participant's
    /// sound (`deployment-design.md` §5.4).
    pub fn follow_forwarding(&self, forwarded: Arc<super::forwarding::Flags>) {
        *lock(&self.0.forwarded) = Some(forwarded);
    }
    pub fn encrypt(&self, cipher: Option<crate::media::publish::sending::Cipher>) {
        *lock(&self.0.cipher) = cipher;
    }
    pub fn allowed(&self) -> bool {
        self.0.media_allowed.load(Ordering::Acquire)
            && self.0.lease.requested()
            && self.0.lease.granted()
            && !lock(&self.0.forwarded)
                .as_ref()
                .is_some_and(|f| f.receiving.load(Ordering::Acquire))
            && self.encoding().is_some()
            && !self.0.cancel.is_cancelled()
    }
    fn invalidate(&self) {
        self.0.active.store(false, Ordering::Release);
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        while self.0.frames.pop().is_some() {}
        self.0.wake.notify_one();
        self.0.report_wake.notify_one();
    }
    pub fn transport_lost(&self) {
        self.invalidate();
    }
    pub fn transmitter(&self) -> &B::Transmitter {
        &self.0.transmitter
    }
    fn open(
        &self,
        endpoint: &B::Endpoint,
        route: &B::Route,
        generation: u64,
        origin: Instant,
    ) -> Result<B::Capture> {
        let source = self.clone();
        let clock = Mutex::new(None::<(Instant, u32)>);
        self.0.active.store(true, Ordering::Release);
        // One capture per endpoint serves every participant.
        let capture = B::subscribe(
            endpoint,
            route.clone(),
            Arc::new(move |samples, at| {
                if !source.current(generation) {
                    return;
                }
                let mut clock = lock(&clock);
                let timestamp = match *clock {
                    Some((last, tick))
                        if at.saturating_duration_since(last) < Duration::from_millis(50)
                            && at >= last =>
                    {
                        tick.wrapping_add(BLOCK as u32)
                    }
                    _ => {
                        (at.saturating_duration_since(origin).as_secs_f64() * f64::from(RATE))
                            as u64 as u32
                    }
                };
                *clock = Some((at, timestamp));
                drop(clock);
                source.0.frames.force_push(Frame {
                    samples,
                    timestamp,
                    generation,
                    created: at,
                });
                source.0.wake.notify_one();
            }),
        )?;

        let mut status = lock(&self.0.status);
        status.device = B::source_name(endpoint, route);
        status.capturing = false;
        status.error = None;
        Ok(capture)
    }
    pub fn run(&self) {
        let origin = Instant::now();
        let mut choice = self.0.lease.audio_selection_changes();
        let mut selection = choice.borrow_and_update().clone();
        let mut stream: Option<B::Capture> = None;
        let mut route = B::INCLUDE_ALL;
        let mut devices: Option<B::Devices> = None;
        let mut endpoint: Option<B::Endpoint> = None;
        let mut generation = self.0.generation.load(Ordering::Acquire);
        let mut retry = Retry::new(origin);
        let mut next_device_check = origin;
        let mut next_status = origin;
        let mut started = None;
        while !self.0.cancel.is_cancelled() && self.0.lease.requested() {
            let now = Instant::now();
            if choice.has_changed().unwrap_or(false) {
                let selected = choice.borrow_and_update().clone();
                if selected != selection {
                    self.0.recover.store(false, Ordering::Release);
                    // Changing from default to the same physical endpoint only
                    // changes the selection policy; keep its live stream intact.
                    retry.reset(now);
                    next_device_check = now;
                }
                selection = selected;
            }
            let wanted = self.allowed() && self.0.connected.load(Ordering::Acquire);
            let next = self.0.generation.load(Ordering::Acquire);
            if (!wanted && (stream.is_some() || devices.is_some() || endpoint.is_some()))
                || next != generation
            {
                self.invalidate();
                stream = None;
                started = None;
                generation = self.0.generation.load(Ordering::Acquire);
                if self.0.recover.swap(false, Ordering::AcqRel) && wanted {
                    retry.failed(now);
                } else {
                    retry.reset(now);
                }
                next_device_check = now;
                lock(&self.0.status).capturing = false;
                if !wanted {
                    endpoint = None;
                    devices = None;
                    lock(&self.0.status).device.clear();
                }
            }
            let result = (|| -> anyhow::Result<()> {
                if !wanted {
                    return Ok(());
                }
                if devices.is_none() && retry.ready(now) {
                    devices = Some(B::devices()?);
                    next_device_check = now;
                }
                if let Some(monitor) = &devices {
                    let changed = B::changes(monitor, endpoint.as_ref().map(B::id));
                    if changed.refresh || now >= next_device_check {
                        let selected =
                            B::endpoint(monitor, selection.endpoint().map(|d| d.id.as_str()))?;
                        let next_route = B::route(&selection, self.0.lease.exclude_calls())?;
                        let different =
                            endpoint.as_ref().map(B::id) != selected.as_ref().map(B::id);
                        if different || changed.rebuild || next_route != route {
                            self.invalidate();
                            stream = None;
                            started = None;
                            generation = self.0.generation.load(Ordering::Acquire);
                            lock(&self.0.status).capturing = false;
                            retry.wake(now);
                        }
                        // Notices while no endpoint is available can signal a device's return.
                        if changed.refresh && stream.is_none() {
                            retry.wake(now);
                        }
                        endpoint = selected;
                        route = next_route;
                        next_device_check = now + Duration::from_secs(2);
                    }
                }
                if stream.is_none() && retry.ready(now) {
                    if let Some(endpoint) = &endpoint {
                        let capture = self.open(endpoint, &route, generation, origin)?;
                        if !self.current(generation) {
                            return Ok(());
                        }
                        stream = Some(capture);
                        started = Some(now);
                        tracing::info!("host desktop audio capture opened");
                    } else {
                        self.invalidate();
                        generation = self.0.generation.load(Ordering::Acquire);
                        let mut status = lock(&self.0.status);
                        status.device.clear();
                        status.capturing = false;
                        status.error = Some(selection.endpoint().map_or_else(
                            || t().features.audio_no_default_device.into(),
                            |device| (t().features.audio_device_disconnected)(&device.name),
                        ));
                        retry.failed(now);
                    }
                }
                if let Some(capture) = &mut stream {
                    let producing = B::poll(capture)?;
                    lock(&self.0.status).capturing = producing;
                    if started.is_some_and(|at| {
                        now.saturating_duration_since(at) >= Duration::from_secs(2)
                    }) {
                        retry.reset(now);
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                self.invalidate();
                stream = None;
                started = None;
                endpoint = None;
                devices = None;
                generation = self.0.generation.load(Ordering::Acquire);
                retry.failed(now);
                next_device_check = now;
                let message = (t().features.audio_unavailable)(&format!("{error:#}"));
                let mut status = lock(&self.0.status);
                if status.error.as_ref() != Some(&message) {
                    tracing::warn!(%error,"host desktop audio rebuilding; video retained");
                }
                status.error = Some(message);
                status.capturing = false;
                status.device.clear();
            }
            self.0
                .transport
                .audio_budget(if stream.is_some() && wanted {
                    self.encoding().map_or(0, |c| c.bitrate)
                } else {
                    0
                });
            if now >= next_status {
                next_status = now + Duration::from_millis(250);
                let mut status = lock(&self.0.status);
                status.configured = self.encoding().is_some();
                status.packets = B::sent(&self.0.transmitter);
                status.target_bitrate = self.encoding().map_or(0, |config| config.bitrate);
                self.0.lease.audio_status(status.clone());
            }
            std::thread::park_timeout(Duration::from_millis(if wanted { 5 } else { 50 }));
        }
        self.invalidate();
        drop(stream);
        drop(endpoint);
        drop(devices);
        self.0.transport.audio_budget(0);
        self.0.stopped.store(true, Ordering::Release);
        self.0.wake.notify_one();
        self.0.report_wake.notify_one();
        tracing::info!(
            packets = B::sent(&self.0.transmitter),
            "host desktop audio closed"
        );
    }
}
impl<B: Backend> Source for Audio<B> {
    fn current(&self, generation: u64) -> bool {
        self.0.active.load(Ordering::Acquire)
            && self.0.generation.load(Ordering::Acquire) == generation
            && self.0.connected.load(Ordering::Acquire)
            && self.allowed()
    }
    fn stopped(&self) -> &AtomicBool {
        &self.0.stopped
    }
    fn encoding(&self) -> Option<Config> {
        let config = *lock(&self.0.encoding);
        config.map(|config| config.quality(self.quality()))
    }
    fn frames(&self) -> &ArrayQueue<Frame> {
        &self.0.frames
    }
    fn wake(&self) -> &Notify {
        &self.0.wake
    }
    fn report_wake(&self) -> &Notify {
        &self.0.report_wake
    }
    fn fault(&self, error: String) {
        self.send_error(error);
        self.0.recover.store(true, Ordering::Release);
        self.invalidate();
    }
    fn send_error(&self, error: String) {
        lock(&self.0.status).error = Some(error);
    }
    fn seal(&self, frame: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(cipher) = lock(&self.0.cipher).clone() else {
            return Ok(None);
        };
        let sealed = lock(&cipher).encrypt(crate::media::frame_crypto::Codec::Opus, frame)?;
        Ok(Some(sealed))
    }
}

struct Retry {
    at: Instant,
    failures: u32,
}
impl Retry {
    fn new(now: Instant) -> Self {
        Self {
            at: now,
            failures: 0,
        }
    }
    fn ready(&self, now: Instant) -> bool {
        now >= self.at
    }
    fn wake(&mut self, now: Instant) {
        self.at = now;
    }
    fn reset(&mut self, now: Instant) {
        self.failures = 0;
        self.at = now;
    }
    fn failed(&mut self, now: Instant) {
        let delay = [100, 250, 500, 1000][self.failures.min(3) as usize];
        self.failures = self.failures.saturating_add(1);
        self.at = now + Duration::from_millis(delay);
    }
}
