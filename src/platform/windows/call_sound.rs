//! The call sound this device plays, for its own loopback captures to take
//! out (`docs/protocol/chat-design.md` §9.3): the call output writes what it
//! hands to the device into a shared ring, with when it did; a capture of
//! the same device's sound (in the device center or in the background host)
//! reads it in step and takes it out with the echo canceller.

use crate::media::audio::BLOCK as FRAMES;
#[cfg(feature = "publish")]
use crate::media::audio::echo::Canceller;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
#[cfg(feature = "publish")]
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::PCWSTR;

const MAGIC: u32 = 0x4657_4354;
/// Frames the ring holds (2 s at 48 kHz).
const CAPACITY: u64 = 96_000;
/// How long a block waits for its reference to be written.
#[cfg(feature = "publish")]
const PATIENCE: Duration = Duration::from_millis(15);
/// The loopback's time and the reference's may drift this far apart before
/// they are paired again.
#[cfg(feature = "publish")]
const SLACK: u64 = 1_440;

#[repr(C)]
struct Header {
    magic: AtomicU32,
    _reserved: AtomicU32,
    /// Odd while the writer changes the anchor.
    sequence: AtomicU64,
    /// A new output stream (another device, a restart).
    generation: AtomicU64,
    /// The output's endpoint (a hash of its ID); 0: none open.
    endpoint: AtomicU64,
    /// Frames written.
    written: AtomicU64,
    /// The frame the device took next at the last callback, and when (QPC,
    /// 100 ns).
    anchor_frame: AtomicU64,
    anchor_time: AtomicU64,
    /// Moves of the volume mixer's slider for this program.
    mixer: AtomicU64,
}

const SIZE: usize = size_of::<Header>() + CAPACITY as usize * 2 * size_of::<f32>();

fn name() -> Vec<u16> {
    crate::product::local_object("CallSound.v1")
        .encode_utf16()
        .chain(Some(0))
        .collect()
}

/// An endpoint ID's hash (FNV-1a), never 0.
pub(crate) fn endpoint_key(id: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.to_ascii_lowercase().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash.max(1)
}

/// QPC now, in 100 ns units (the clock of WASAPI's timestamps).
#[cfg(feature = "publish")]
pub(crate) fn now() -> u64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut ticks, mut frequency) = (0i64, 0i64);
    // SAFETY: plain queries into locals.
    unsafe {
        let _ = QueryPerformanceCounter(&mut ticks);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    (u128::from(ticks as u64) * 10_000_000 / u128::from(frequency.max(1) as u64)) as u64
}

/// `at` on the QPC clock (100 ns).
#[cfg(feature = "publish")]
pub(crate) fn time_of(at: Instant) -> u64 {
    now().saturating_sub((Instant::now().saturating_duration_since(at).as_nanos() / 100) as u64)
}

struct Mapping {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

// SAFETY: the view is shared memory touched only through atomics and the
// sample ring, whose readers tolerate concurrent writes.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: both came from the calls that made this mapping.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

impl Mapping {
    fn header(&self) -> &Header {
        // SAFETY: the view is at least SIZE bytes, page aligned.
        unsafe { &*self.view.Value.cast::<Header>() }
    }

    fn samples(&self) -> *mut f32 {
        // SAFETY: the samples follow the header inside the view.
        unsafe { self.view.Value.cast::<u8>().add(size_of::<Header>()).cast::<f32>() }
    }

    /// Creates the ring; the background host may read it.
    fn create() -> anyhow::Result<Self> {
        #[cfg(feature = "host")]
        let sddl = format!(
            "D:P(A;;GA;;;SY)(A;;GA;;;OW)(A;;GR;;;{})",
            super::host_service::vault::host_sid()?
        );
        #[cfg(not(feature = "host"))]
        let sddl = "D:P(A;;GA;;;SY)(A;;GA;;;OW)";
        let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let name = name();
        // SAFETY: the descriptor is freed below; the name outlives the call.
        let handle = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut descriptor, None)?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&attributes),
                PAGE_READWRITE,
                0,
                SIZE as u32,
                PCWSTR(name.as_ptr()),
            );
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            handle?
        };
        // SAFETY: a fresh section of SIZE bytes.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_WRITE | FILE_MAP_READ, 0, 0, SIZE) };
        if view.Value.is_null() {
            // SAFETY: the handle is ours.
            unsafe {
                let _ = CloseHandle(handle);
            }
            anyhow::bail!("call sound view: {}", windows::core::Error::from_thread());
        }
        let mapping = Self { handle, view };
        mapping.header().magic.store(MAGIC, Ordering::Release);
        Ok(mapping)
    }

    #[cfg(feature = "publish")]
    fn open() -> Option<Self> {
        use windows::Win32::System::Memory::OpenFileMappingW;
        let name = name();
        // SAFETY: plain calls; the handle is owned by the result.
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(name.as_ptr())).ok()?;
            let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, SIZE);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return None;
            }
            let mapping = Self { handle, view };
            (mapping.header().magic.load(Ordering::Acquire) == MAGIC).then_some(mapping)
        }
    }
}

/// This process's call output's side.
pub(crate) struct Writer(Mapping);

/// The writer, made on first use; `None` when the ring cannot be made.
pub(crate) fn writer() -> Option<&'static Writer> {
    static WRITER: OnceLock<Option<Writer>> = OnceLock::new();
    WRITER
        .get_or_init(|| match Mapping::create() {
            Ok(mapping) => Some(Writer(mapping)),
            Err(error) => {
                tracing::warn!(%error, "call sound ring unavailable");
                None
            }
        })
        .as_ref()
}

impl Writer {
    /// A new output stream on `endpoint` (its ID).
    pub(crate) fn begin(&self, endpoint: &str) {
        let header = self.0.header();
        header.generation.fetch_add(1, Ordering::AcqRel);
        header.endpoint.store(endpoint_key(endpoint), Ordering::Release);
    }

    /// The volume mixer's slider for this program moved: the gain to the
    /// loopback changed.
    pub(crate) fn mixer_moved(&self) {
        self.0.header().mixer.fetch_add(1, Ordering::AcqRel);
    }

    /// The output stream closed.
    pub(crate) fn end(&self) {
        self.0.header().endpoint.store(0, Ordering::Release);
    }

    /// At a callback's start: the device takes the frame `unconsumed`
    /// before the last written next, at `time` (QPC, 100 ns). Real-time safe.
    pub(crate) fn anchor(&self, time: u64, unconsumed: u64) {
        let header = self.0.header();
        let frame = header.written.load(Ordering::Relaxed).saturating_sub(unconsumed);
        header.sequence.fetch_add(1, Ordering::AcqRel);
        header.anchor_frame.store(frame, Ordering::Release);
        header.anchor_time.store(time, Ordering::Release);
        header.sequence.fetch_add(1, Ordering::AcqRel);
    }

    /// 10 ms of the call as it goes to the device. Real-time safe.
    pub(crate) fn push(&self, block: &[f32; FRAMES * 2], gain: f32) {
        let header = self.0.header();
        let written = header.written.load(Ordering::Relaxed);
        let samples = self.0.samples();
        for (i, pair) in block.chunks_exact(2).enumerate() {
            let slot = ((written + i as u64) % CAPACITY) as usize;
            // SAFETY: slot < CAPACITY, inside the ring.
            unsafe {
                *samples.add(slot * 2) = pair[0] * gain;
                *samples.add(slot * 2 + 1) = pair[1] * gain;
            }
        }
        header.written.store(written + FRAMES as u64, Ordering::Release);
    }
}

/// A loopback capture's side: takes the call out of what it records.
#[cfg(feature = "publish")]
pub(crate) struct Reader {
    mapping: Option<Mapping>,
    tried: Option<Instant>,
    endpoint: u64,
    generation: u64,
    position: Option<u64>,
    canceller: Canceller,
    reference: [f32; FRAMES * 2],
    reported: Option<Instant>,
    /// The writer did not catch up last time: no more waiting until it moves.
    stalled: Option<u64>,
    /// The anchors' frame minus the position (timing), its last value and
    /// range since the last report.
    drift: Option<i64>,
    drift_range: (i64, i64),
    /// The loopback's energy before and after, while a call plays.
    energy: (f64, f64),
    /// The mixer moves seen.
    mixer: u64,
}

#[cfg(feature = "publish")]
impl Reader {
    /// For the loopback of `endpoint` (its ID).
    pub(crate) fn new(endpoint: &str) -> Self {
        Self {
            mapping: None,
            tried: None,
            endpoint: endpoint_key(endpoint),
            generation: 0,
            position: None,
            canceller: Canceller::new(),
            reference: [0.0; FRAMES * 2],
            reported: None,
            stalled: None,
            drift: None,
            drift_range: (i64::MAX, i64::MIN),
            energy: (0.0, 0.0),
            mixer: 0,
        }
    }

    fn anchor(header: &Header) -> Option<(u64, u64)> {
        for _ in 0..8 {
            let before = header.sequence.load(Ordering::Acquire);
            if before % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let frame = header.anchor_frame.load(Ordering::Acquire);
            let time = header.anchor_time.load(Ordering::Acquire);
            if header.sequence.load(Ordering::Acquire) == before {
                return Some((frame, time));
            }
        }
        None
    }

    /// Takes the call out of `block`, whose first frame the loopback
    /// recorded at `time` (QPC, 100 ns). Every block goes through the
    /// canceller, call or not: a call's tail still comes out after it ends.
    pub(crate) fn cancel(&mut self, block: &mut [f32; FRAMES * 2], time: u64) {
        let playing = self.take_reference(time);
        if !playing {
            self.reference.fill(0.0);
        }
        let before: f32 = block.iter().map(|v| v * v).sum();
        self.canceller.process(block, &self.reference);
        if playing {
            self.energy.0 += f64::from(before);
            self.energy.1 += f64::from(block.iter().map(|v| v * v).sum::<f32>());
        }
        if self.reported.is_none_or(|at| at.elapsed() >= Duration::from_secs(30)) {
            self.reported = Some(Instant::now());
            let (delay, explained) = self.canceller.state();
            if self.energy.0 > 0.0 {
                tracing::info!(
                    ?delay,
                    explained,
                    kept_db = (10.0 * (self.energy.1 / self.energy.0).log10()) as f32,
                    drift = ?self.drift_range,
                    "call sound taken out of the loopback"
                );
            }
            self.energy = (0.0, 0.0);
            self.drift_range = (i64::MAX, i64::MIN);
        }
    }

    /// The call's 10 ms that play when the loopback recorded at `time`,
    /// into `self.reference`; `false` while no call plays on this endpoint.
    fn take_reference(&mut self, time: u64) -> bool {
        if self.mapping.is_none() && self.tried.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
            self.tried = Some(Instant::now());
            self.mapping = Mapping::open();
        }
        let Some(mapping) = &self.mapping else { return false };
        let header = mapping.header();
        let samples = mapping.samples();
        let endpoint = header.endpoint.load(Ordering::Acquire);
        let generation = header.generation.load(Ordering::Acquire);
        let anchor = Self::anchor(header);
        let written = header.written.load(Ordering::Acquire);
        let mixer = header.mixer.load(Ordering::Acquire);
        if mixer != self.mixer {
            self.mixer = mixer;
            tracing::debug!("volume mixer moved; learning the call's gain again");
            self.canceller.relearn();
        }
        // A closed output still has its last written frames to play.
        let closing = endpoint == 0
            && self
                .position
                .is_some_and(|position| position + FRAMES as u64 <= written);
        if endpoint != self.endpoint && !closing {
            // No call, or it plays elsewhere.
            if self.position.take().is_some() {
                self.canceller.reset();
            }
            return false;
        }
        if generation != self.generation {
            self.generation = generation;
            if self.position.take().is_some() {
                self.canceller.reset();
            }
        }
        let Some((frame, at)) = anchor else { return false };
        // The frame being written when the loopback recorded this block:
        // what the loopback holds is the device's buffer (10–20 ms) older,
        // so the call comes back a little after its reference.
        let elapsed = i128::from(time) - i128::from(at);
        let target = i128::from(frame) + elapsed * 48_000 / 10_000_000;
        let Ok(target) = u64::try_from(target) else { return false };
        match self.position {
            Some(position) if position.abs_diff(target) <= SLACK => {}
            Some(_) => {
                tracing::debug!("call sound paired again with the loopback");
                self.canceller.reset();
                self.position = Some(target);
            }
            None => self.position = Some(target),
        }
        let position = self.position.unwrap_or(target);
        let drift = target as i64 - position as i64;
        if self.drift.is_some_and(|last| (drift - last).abs() > 96) {
            tracing::debug!(from = self.drift, to = drift, "call sound timing moved");
        }
        self.drift = Some(drift);
        self.drift_range = (self.drift_range.0.min(drift), self.drift_range.1.max(drift));
        let mut written = written;
        if position + FRAMES as u64 > written && !closing && self.stalled != Some(written) {
            // The next callback writes it; the capture can wait that long.
            let until = Instant::now() + PATIENCE;
            while position + FRAMES as u64 > written && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
                written = header.written.load(Ordering::Acquire);
            }
            self.stalled = (position + FRAMES as u64 > written).then_some(written);
        }
        if position + FRAMES as u64 <= written && written - position < CAPACITY - FRAMES as u64 * 10 {
            for i in 0..FRAMES {
                let slot = ((position + i as u64) % CAPACITY) as usize;
                // SAFETY: slot < CAPACITY; a frame being rewritten reads as noise.
                unsafe {
                    self.reference[i * 2] = *samples.add(slot * 2);
                    self.reference[i * 2 + 1] = *samples.add(slot * 2 + 1);
                }
            }
        } else {
            self.reference.fill(0.0);
        }
        self.position = Some(position + FRAMES as u64);
        true
    }
}
