//! The microphone for voice (`docs/protocol/chat-design.md` §7.4).
//!
//! The microphone comes in at its own rate, goes to 48 kHz mono and
//! through WebRTC's audio processing (sonora, its Rust port): a high-pass,
//! the echo canceller (AEC3) with what the call's output device plays as
//! the reference (its loopback, so other programs' sound there counts
//! too), noise suppression and gain control. The "AI" noise level runs
//! RNNoise (nnnoiseless) in place of WebRTC's noise suppression. Out come
//! 10-ms mono blocks at 48 kHz.

use anyhow::{Context, Result, anyhow, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_queue::ArrayQueue;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const RATE: u32 = 48_000;
/// 10 ms at 48 kHz.
pub(crate) const BLOCK: usize = 480;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Noise {
    Off,
    #[default]
    Standard,
    Ai,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CaptureConfig {
    /// An input endpoint's ID; `None`: the system's default.
    pub input: Option<String>,
    /// The output whose sound is the echo (the call's output).
    pub output: Option<String>,
    pub echo: bool,
    pub noise: Noise,
    pub gain: bool,
    /// A test tone instead of the microphone (Hz).
    pub tone: Option<f32>,
}

pub(crate) struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub blocks: Arc<ArrayQueue<[f32; BLOCK]>>,
    /// The last block's peak (f32 bits), for a meter.
    peak: Arc<AtomicU32>,
    error: Arc<Mutex<Option<String>>>,
}

/// Calls do not lower other programs' sound (§7.4): this process's audio
/// sessions on the voice devices opt out of Windows' ducking, before the
/// streams open.
pub(crate) fn keep_others_loud(input: Option<&str>, output: Option<&str>) {
    let (input, output) = (input.map(str::to_owned), output.map(str::to_owned));
    let worker = std::thread::spawn(move || {
        use windows::Win32::Media::Audio::{
            IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
            eCommunications, eConsole, eRender,
        };
        use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
        use windows::core::{HSTRING, Interface};
        // SAFETY: COM on this thread only; every interface is released here.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                let mut devices: Vec<IMMDevice> = Vec::new();
                for flow in [eRender, eCapture] {
                    for role in [eConsole, eCommunications] {
                        if let Ok(d) = enumerator.GetDefaultAudioEndpoint(flow, role) {
                            devices.push(d);
                        }
                    }
                }
                for id in [input, output].into_iter().flatten() {
                    if let Ok(d) = enumerator.GetDevice(&HSTRING::from(id.as_str())) {
                        devices.push(d);
                    }
                }
                for device in devices {
                    let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
                    let Ok(control) = manager.GetAudioSessionControl(None, 0) else { continue };
                    if let Ok(control) = control.cast::<IAudioSessionControl2>() {
                        let _ = control.SetDuckingPreference(true);
                    }
                }
            }
            CoUninitialize();
        }
    });
    let _ = worker.join();
}

/// The window in front belongs to an elevated process while this one is
/// not: keys pressed there do not reach push-to-talk (asked at most once
/// a second).
pub(crate) fn foreground_elevated() -> bool {
    static LAST: Mutex<Option<(std::time::Instant, bool)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, answer)) = *last
        && at.elapsed() < Duration::from_secs(1)
    {
        return answer;
    }
    let answer = elevated_in_front();
    *last = Some((std::time::Instant::now(), answer));
    answer
}

fn elevated_in_front() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    fn elevated(process: HANDLE) -> Option<bool> {
        // SAFETY: plain queries on handles owned here.
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
            let mut e = TOKEN_ELEVATION::default();
            let mut length = 0;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some((&raw mut e).cast()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut length,
            );
            let _ = CloseHandle(token);
            ok.ok()?;
            Some(e.TokenIsElevated != 0)
        }
    }
    // SAFETY: as above.
    unsafe {
        if elevated(GetCurrentProcess()).unwrap_or(false) {
            return false;
        }
        let window = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        // An elevated process's token is not open to this one: elevated too.
        let answer = elevated(process).unwrap_or(true);
        let _ = CloseHandle(process);
        answer
    }
}

/// An audio endpoint: its ID and name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub id: String,
    pub name: String,
}

/// The active inputs (`input`) or outputs.
pub(crate) fn endpoints(input: bool) -> Vec<Endpoint> {
    let host = cpal::default_host();
    let devices = if input { host.input_devices() } else { host.output_devices() };
    devices
        .map(|list| {
            list.filter_map(|d| {
                Some(Endpoint {
                    id: d.id().ok()?.id().to_owned(),
                    name: d.description().ok()?.name().to_owned(),
                })
            })
            .collect()
        })
        .unwrap_or_default()
}

impl Capture {
    pub(crate) fn start(config: CaptureConfig) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let blocks = Arc::new(ArrayQueue::new(50));
        let peak = Arc::new(AtomicU32::new(0));
        let error = Arc::new(Mutex::new(None));
        let thread = {
            let (stop, blocks, peak, error) = (stop.clone(), blocks.clone(), peak.clone(), error.clone());
            std::thread::Builder::new()
                .name("voice-capture".into())
                .spawn(move || {
                    let mut out = Output::new(&config, blocks, peak);
                    let result = if let Some(hz) = config.tone {
                        tone(hz, &stop, &mut out)
                    } else {
                        microphone(&config, &stop, &mut out)
                    };
                    if let Err(e) = result {
                        tracing::warn!(error = %format!("{e:#}"), "voice capture failed");
                        *error.lock().unwrap_or_else(|p| p.into_inner()) = Some(format!("{e:#}"));
                    }
                })
                .ok()
        };
        Self {
            stop,
            thread,
            blocks,
            peak,
            error,
        }
    }

    pub(crate) fn peak(&self) -> f32 {
        f32::from_bits(self.peak.load(Ordering::Relaxed))
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Where captured samples go: resampled to 48 kHz, cut into blocks,
/// processed, denoised when asked.
struct Output {
    resampler: Option<(u32, crate::media::audio::dsp::Resampler)>,
    pending: Vec<f32>,
    processing: Option<sonora::AudioProcessing>,
    denoise: Option<Box<nnnoiseless::DenoiseState<'static>>>,
    blocks: Arc<ArrayQueue<[f32; BLOCK]>>,
    peak: Arc<AtomicU32>,
    stereo_in: Vec<f32>,
    stereo_out: Vec<f32>,
    /// A reference block split into channels, and where its copy goes.
    render: [Vec<f32>; 2],
    render_out: [Vec<f32>; 2],
}

impl Output {
    fn new(config: &CaptureConfig, blocks: Arc<ArrayQueue<[f32; BLOCK]>>, peak: Arc<AtomicU32>) -> Self {
        use sonora::config::{
            AdaptiveDigital, EchoCanceller, GainController2, HighPassFilter, NoiseSuppression, NoiseSuppressionLevel,
        };
        let processing = config.tone.is_none().then(|| {
            let settings = sonora::Config {
                high_pass_filter: Some(HighPassFilter::default()),
                echo_canceller: config.echo.then(EchoCanceller::default),
                noise_suppression: (config.noise == Noise::Standard).then(|| NoiseSuppression {
                    level: NoiseSuppressionLevel::High,
                    ..Default::default()
                }),
                gain_controller2: config.gain.then(|| GainController2 {
                    adaptive_digital: Some(AdaptiveDigital::default()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            sonora::AudioProcessing::builder()
                .config(settings)
                .capture_config(sonora::StreamConfig::new(RATE, 1))
                .render_config(sonora::StreamConfig::new(RATE, 2))
                .build()
        });
        Self {
            resampler: None,
            pending: Vec::with_capacity(BLOCK * 4),
            processing,
            denoise: (config.noise == Noise::Ai).then(nnnoiseless::DenoiseState::new),
            blocks,
            peak,
            stereo_in: Vec::new(),
            stereo_out: vec![0.0; 8192],
            render: [vec![0.0; BLOCK], vec![0.0; BLOCK]],
            render_out: [vec![0.0; BLOCK], vec![0.0; BLOCK]],
        }
    }

    /// 10 ms of what the call's output device plays (interleaved stereo,
    /// 48 kHz): the echo canceller's reference.
    fn render(&mut self, block: &[f32; BLOCK * 2]) {
        let Some(processing) = self.processing.as_mut() else { return };
        for (i, pair) in block.chunks_exact(2).enumerate() {
            self.render[0][i] = pair[0];
            self.render[1][i] = pair[1];
        }
        let [left, right] = &mut self.render_out;
        let _ = processing.process_render_f32(&[&self.render[0], &self.render[1]], &mut [left, right]);
    }

    /// Mono samples at `rate`.
    fn push(&mut self, samples: &[f32], rate: u32) -> Result<()> {
        if rate == RATE {
            self.pending.extend_from_slice(samples);
        } else {
            if self.resampler.as_ref().is_none_or(|(r, _)| *r != rate) {
                self.resampler = Some((rate, crate::media::audio::dsp::Resampler::with_rates(rate, RATE)?));
            }
            let (_, resampler) = self.resampler.as_mut().expect("set above");
            // The resampler takes interleaved stereo.
            self.stereo_in.clear();
            self.stereo_in.extend(samples.iter().flat_map(|s| [*s, *s]));
            let mut offset = 0;
            while offset < self.stereo_in.len() {
                let (used, made) = resampler.process(&self.stereo_in[offset..], &mut self.stereo_out)?;
                self.pending.extend(self.stereo_out[..made].chunks_exact(2).map(|p| p[0]));
                if used == 0 && made == 0 {
                    break;
                }
                offset += used;
            }
        }
        while self.pending.len() >= BLOCK {
            let mut block = [0f32; BLOCK];
            block.copy_from_slice(&self.pending[..BLOCK]);
            self.pending.drain(..BLOCK);
            if let Some(processing) = self.processing.as_mut() {
                let mut processed = [0f32; BLOCK];
                if processing.process_capture_f32(&[&block], &mut [&mut processed]).is_ok() {
                    block = processed;
                }
            }
            if let Some(state) = self.denoise.as_mut() {
                // RNNoise works on 16-bit sample values.
                let input: Vec<f32> = block.iter().map(|s| s * 32768.0).collect();
                let mut output = [0f32; BLOCK];
                state.process_frame(&mut output, &input);
                for (b, o) in block.iter_mut().zip(output) {
                    *b = (o / 32768.0).clamp(-1.0, 1.0);
                }
            }
            let peak = block.iter().fold(0f32, |m, s| m.max(s.abs()));
            self.peak.store(peak.to_bits(), Ordering::Relaxed);
            self.blocks.force_push(block);
        }
        Ok(())
    }
}

fn tone(hz: f32, stop: &AtomicBool, out: &mut Output) -> Result<()> {
    let start = Instant::now();
    let mut sent: u64 = 0;
    let mut phase = 0f32;
    let step = hz * std::f32::consts::TAU / RATE as f32;
    while !stop.load(Ordering::Acquire) {
        let due = (start.elapsed().as_millis() / 10) as u64;
        while sent < due {
            let block: Vec<f32> = (0..BLOCK)
                .map(|_| {
                    phase = (phase + step) % std::f32::consts::TAU;
                    phase.sin() * 0.25
                })
                .collect();
            out.push(&block, RATE)?;
            sent += 1;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// What the call's output (`output`, or the default) plays: the echo
/// canceller's reference, 10 ms at a time.
type Reference = (crate::platform::windows::loopback::Subscription, Arc<ArrayQueue<[f32; BLOCK * 2]>>);

fn reference(output: Option<&str>) -> Result<Reference> {
    use crate::platform::windows::loopback::{Devices, Leave, subscribe};
    let endpoint = Devices::new()?
        .endpoint(output)?
        .ok_or_else(|| anyhow!("{}", crate::i18n::t().features.audio_no_default_device))?;
    let queue = Arc::new(ArrayQueue::new(50));
    let sink = queue.clone();
    let subscription = subscribe(
        &endpoint,
        Leave::Nothing,
        Arc::new(move |block, _at| {
            sink.force_push(block);
        }),
    )?;
    Ok((subscription, queue))
}

/// The microphone (cpal, shared mode), processed.
fn microphone(config: &CaptureConfig, stop: &AtomicBool, out: &mut Output) -> Result<()> {
    let host = cpal::default_host();
    let device = match &config.input {
        Some(id) => host
            .input_devices()?
            .find(|d| d.id().ok().is_some_and(|i| i.id() == id))
            .or_else(|| host.default_input_device()),
        None => host.default_input_device(),
    }
    .ok_or_else(|| anyhow!("{}", crate::i18n::t().voice.no_microphone))?;
    let supported = device.default_input_config().context("microphone format")?;
    let stream_config = supported.config();
    let channels = stream_config.channels as usize;
    let rate = stream_config.sample_rate;
    ensure!(channels > 0, "microphone without channels");
    let queue: Arc<ArrayQueue<Vec<f32>>> = Arc::new(ArrayQueue::new(64));
    let failed = Arc::new(AtomicBool::new(false));
    let stream = {
        let (queue, failed) = (queue.clone(), failed.clone());
        let on_error = move |e: cpal::Error| {
            if e.kind() != cpal::ErrorKind::Xrun {
                failed.store(true, Ordering::Release);
            }
        };
        macro_rules! build {
            ($t:ty) => {
                device.build_input_stream(
                    stream_config.clone(),
                    move |data: &[$t], _| {
                        let mono: Vec<f32> = data
                            .chunks_exact(channels)
                            .map(|f| {
                                f.iter().map(|s| <f32 as cpal::FromSample<$t>>::from_sample_(*s)).sum::<f32>()
                                    / channels as f32
                            })
                            .collect();
                        queue.force_push(mono);
                    },
                    on_error,
                    None,
                )
            };
        }
        match supported.sample_format() {
            cpal::SampleFormat::F32 => build!(f32),
            cpal::SampleFormat::I16 => build!(i16),
            cpal::SampleFormat::I32 => build!(i32),
            cpal::SampleFormat::F64 => build!(f64),
            other => return Err(anyhow!("microphone format {other}")),
        }?
    };
    // Without its reference the echo canceller has nothing to work with;
    // the rest of the processing goes on.
    let reference = if config.echo {
        match reference(config.output.as_deref()) {
            Ok(reference) => Some(reference),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "no echo reference; echo cancellation off");
                None
            }
        }
    } else {
        None
    };
    stream.play()?;
    tracing::info!(
        rate,
        channels,
        echo = reference.is_some(),
        noise = ?config.noise,
        gain = config.gain,
        "voice microphone started"
    );
    while !stop.load(Ordering::Acquire) {
        ensure!(!failed.load(Ordering::Acquire), "{}", crate::i18n::t().voice.microphone_lost);
        // What played first, then what the microphone heard.
        if let Some((_, blocks)) = &reference {
            while let Some(block) = blocks.pop() {
                out.render(&block);
            }
        }
        while let Some(samples) = queue.pop() {
            out.push(&samples, rate)?;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
