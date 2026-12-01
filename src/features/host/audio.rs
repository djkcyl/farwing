//! One desktop sound source per authorized device connection, shared by all screens;
//! the forwarder uplink has one more for the forwarded participants.
use super::{Lease, lock};
use crate::media::audio::{
    encoder::Config,
    sender::{Frame, RATE, Source, Transmitter},
};
use crossbeam_queue::ArrayQueue;
use crate::i18n::t;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DefaultDevices {
    #[default]
    Keep,
    Microphone,
    Speakers,
    Both,
}
impl DefaultDevices {
    pub const ALL: [Self; 4] = [Self::Keep, Self::Microphone, Self::Speakers, Self::Both];
    pub fn label(self) -> &'static str {
        match self {
            Self::Keep => t().features.audio_defaults_keep,
            Self::Microphone => t().features.audio_defaults_microphone,
            Self::Speakers => t().features.audio_defaults_speakers,
            Self::Both => t().features.audio_defaults_both,
        }
    }
    pub fn microphone(self) -> bool {
        matches!(self, Self::Microphone | Self::Both)
    }
    pub fn speakers(self) -> bool {
        matches!(self, Self::Speakers | Self::Both)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Device {
    pub id: String,
    pub name: String,
}
impl Device {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.id.is_empty()
                && self.id.len() <= 4096
                && !self.id.contains('\0')
                && self.name.len() <= 4096
                && !self.name.contains('\0'),
            "{}", t().features.audio_device_id_invalid
        );
        Ok(())
    }
}
#[derive(Clone, Default)]
pub(crate) struct Inventory {
    pub devices: Vec<Device>,
    pub error: Option<String>,
    pub pending: bool,
    pub updated: Option<Instant>,
}

#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Status {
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
pub(crate) trait AudioOwner: Send + Sync {
    fn requested(&self) -> bool;
    fn granted(&self) -> bool;
    fn audio_quality(&self) -> crate::media::audio::encoder::Quality;
    fn audio_device_changes(&self) -> tokio::sync::watch::Receiver<Option<Device>>;
    fn audio_status(&self, status: Status);
    /// The owner asks the desktop's sound to leave out this device's calls.
    fn exclude_calls(&self) -> bool;
}

impl AudioOwner for Lease {
    fn requested(&self) -> bool {
        Lease::requested(self)
    }
    fn granted(&self) -> bool {
        Lease::granted(self, farwing_protocol::caps::AUDIO)
    }
    fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        Lease::audio_quality(self)
    }
    fn audio_device_changes(&self) -> tokio::sync::watch::Receiver<Option<Device>> {
        Lease::audio_device_changes(self)
    }
    fn audio_status(&self, status: Status) {
        Lease::audio_status(self, status);
    }
    fn exclude_calls(&self) -> bool {
        self.host().exclude_calls()
    }
}

/// The forwarder uplink's sound: the host's device and quality.
pub(crate) struct HostAudio(pub(crate) super::access::Handle);

impl AudioOwner for HostAudio {
    fn requested(&self) -> bool {
        self.0.requested()
    }
    fn granted(&self) -> bool {
        true
    }
    fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        self.0.audio_quality()
    }
    fn audio_device_changes(&self) -> tokio::sync::watch::Receiver<Option<Device>> {
        self.0.audio_device_changes()
    }
    fn audio_status(&self, _status: Status) {}
    fn exclude_calls(&self) -> bool {
        self.0.exclude_calls()
    }
}

struct Shared {
    lease: Arc<dyn AudioOwner>,
    /// The participant gets the forwarder's sound while this is set.
    forwarded: Mutex<Option<Arc<super::forwarding::Flags>>>,
    /// End-to-end forwarding: frames are encrypted before packetization.
    cipher: Mutex<Option<super::peer::uplink::Cipher>>,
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
    pub transmitter: Transmitter,
    transport: super::transport::Transport,
}
#[derive(Clone)]
pub(crate) struct Audio(Arc<Shared>);
impl Audio {
    pub fn new(
        lease: Arc<dyn AudioOwner>,
        cancel: CancellationToken,
        connected: Arc<AtomicBool>,
        transport: super::transport::Transport,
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
            transmitter: Transmitter::default(),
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
        let (id, Ok(audio_control::AudioMessage {
            body: Some(Body::Request(request)),
        })) = (received.request_id, received.body)
        else {
            anyhow::bail!("unexpected audio control message");
        };
        anyhow::ensure!(id != 0 && !received.response, "audio request without an ID");
        let kbps = request.kbps;
        let result = (|| {
            if !self.0.quality_control.load(Ordering::Acquire) {
                return Err(reason::NOT_NEGOTIATED);
            }
            if (crate::media::audio::encoder::Quality { kbps }).validate().is_err() {
                return Err(reason::INVALID_QUALITY);
            }
            if !self.allowed() {
                return Err(reason::NOT_ALLOWED);
            }
            self.0.remote_quality.store(kbps, Ordering::Relaxed);
            self.0.wake.notify_one();
            let (revision, quality, config) = self.quality_status().ok_or(reason::NOT_NEGOTIATED)?;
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
    pub fn encrypt(&self, cipher: Option<super::peer::uplink::Cipher>) {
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
    pub fn transmitter(&self) -> &Transmitter {
        &self.0.transmitter
    }
    /// What the desktop's sound leaves out when the owner asks for no
    /// calls (§9.4): the device center's process tree where Windows
    /// captures per process and the capture follows the default output;
    /// otherwise the call sound the device center reports playing (§9.3).
    fn leave(&self, follows_default: bool) -> crate::platform::windows::loopback::Leave {
        use crate::platform::windows::{loopback::Leave, process_loopback};
        if !self.0.lease.exclude_calls() {
            return Leave::Nothing;
        }
        if follows_default
            && process_loopback::supported()
            && let Some(pid) = process_loopback::control_center()
        {
            return Leave::Process(pid);
        }
        Leave::Calls
    }
    fn open(
        &self,
        endpoint: &crate::platform::windows::loopback::Endpoint,
        leave: crate::platform::windows::loopback::Leave,
        generation: u64,
        origin: Instant,
    ) -> anyhow::Result<crate::platform::windows::loopback::Subscription> {
        let source = self.clone();
        let clock = Mutex::new(None::<(Instant, u32)>);
        self.0.active.store(true, Ordering::Release);
        // One capture per endpoint serves every participant.
        let capture = crate::platform::windows::loopback::subscribe(
            endpoint,
            leave,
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
                        tick.wrapping_add(480)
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
        status.device = endpoint.name();
        status.capturing = false;
        status.error = None;
        Ok(capture)
    }
    pub fn run(&self) {
        use crate::platform::windows::loopback::{Devices, Endpoint, Subscription as Capture};
        let origin = Instant::now();
        let mut choice = self.0.lease.audio_device_changes();
        let mut selected_device = choice.borrow_and_update().clone();
        let mut stream: Option<Capture> = None;
        // What the open stream leaves out.
        let mut leave = crate::platform::windows::loopback::Leave::Nothing;
        let mut devices: Option<Devices> = None;
        let mut endpoint: Option<Endpoint> = None;
        let mut generation = self.0.generation.load(Ordering::Acquire);
        let mut retry = Retry::new(origin);
        let mut next_device_check = origin;
        let mut next_status = origin;
        let mut started = None;
        while !self.0.cancel.is_cancelled() && self.0.lease.requested() {
            let now = Instant::now();
            if choice.has_changed().unwrap_or(false) {
                let selected = choice.borrow_and_update().clone();
                if selected.as_ref().map(|d| &d.id) != selected_device.as_ref().map(|d| &d.id) {
                    self.0.recover.store(false, Ordering::Release);
                    // Changing from default to the same physical endpoint only
                    // changes the selection policy; keep its live stream intact.
                    retry.reset(now);
                    next_device_check = now;
                }
                selected_device = selected;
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
                    devices = Some(Devices::new()?);
                    next_device_check = now;
                }
                if let Some(monitor) = &devices {
                    let changed = monitor.changes(endpoint.as_ref().map(|e| e.id.as_str()));
                    if changed.refresh || now >= next_device_check {
                        let selected =
                            monitor.endpoint(selected_device.as_ref().map(|d| d.id.as_str()))?;
                        let different =
                            endpoint.as_ref().map(|e| &e.id) != selected.as_ref().map(|e| &e.id);
                        if different || changed.rebuild {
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
                        next_device_check = now + Duration::from_secs(2);
                        // The device center started or quit, or the owner
                        // changed the setting: open again.
                        if stream.is_some() && self.leave(selected_device.is_none()) != leave {
                            self.invalidate();
                            stream = None;
                            started = None;
                            generation = self.0.generation.load(Ordering::Acquire);
                            retry.wake(now);
                        }
                    }
                }
                if stream.is_none() && retry.ready(now) {
                    if let Some(endpoint) = &endpoint {
                        leave = self.leave(selected_device.is_none());
                        let capture = self.open(endpoint, leave, generation, origin)?;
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
                        status.error = Some(selected_device.as_ref().map_or_else(
                            || t().features.audio_no_default_device.into(),
                            |device| (t().features.audio_device_disconnected)(&device.name),
                        ));
                        retry.failed(now);
                    }
                }
                if let Some(capture) = &mut stream {
                    capture.poll()?;
                    lock(&self.0.status).capturing = capture.producing();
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
                status.packets = self.0.transmitter.sent.load(Ordering::Relaxed);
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
            packets = self.0.transmitter.sent.load(Ordering::Relaxed),
            "host desktop audio closed"
        );
    }
}
impl Source for Audio {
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
