use super::*;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use farwing_client_core::features::host::audio::Backend;
use farwing_client_core::media::audio::source::Source;
use farwing_net::send;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use audio::{AudioApps, AudioMode, Selection};
use std::collections::BTreeSet;

#[test]
fn app_capture_never_uses_a_remembered_physical_device() -> Result<()> {
    let mut selection = Selection {
        device: Some(Device {
            id: "test".into(),
            name: "test".into(),
        }),
        apps: AudioApps::default(),
    };
    assert_eq!(Windows::route(&selection, false)?, loopback::Route::Device);
    assert_eq!(
        Windows::route(&selection, true)?,
        loopback::Route::SuppressCalls
    );
    selection.apps.mode = AudioMode::Exclude;
    assert_eq!(selection.endpoint().unwrap().id, "test");
    assert_eq!(Windows::route(&selection, false)?, loopback::Route::Device);
    selection.apps.select("voice.exe", true);
    assert!(selection.endpoint().is_none());
    selection.apps.mode = AudioMode::Only;
    assert!(selection.endpoint().is_none());
    let route = Windows::route(&selection, false);
    if process_loopback::supported() {
        assert!(
            matches!(route?, loopback::Route::Applications { mode: AudioMode::Only, names, .. } if names.is_empty())
        );
    } else {
        assert!(route.is_err());
    }
    selection.apps.mode = AudioMode::System;
    assert_eq!(selection.endpoint().unwrap().id, "test");
    Ok(())
}

const DEVICE: &str = "FARWING_TEST_AUDIO_OUTPUT";
const TONES: [f32; 4] = [900.0, 1800.0, 2700.0, 3600.0];

fn tone(device: &cpal::Device, hz: f32) -> Result<cpal::Stream> {
    let config = device.default_output_config()?;
    ensure!(config.sample_format() == cpal::SampleFormat::F32);
    let channels = usize::from(config.channels());
    ensure!(
        channels >= 2,
        "a stereo output is needed for the test tones"
    );
    let step = hz / config.sample_rate() as f32;
    let mut phase = 0f32;
    let stream = device.build_output_stream(
        config.config(),
        move |samples: &mut [f32], _| {
            for frame in samples.chunks_exact_mut(channels) {
                // A native exclusion includes audio on other devices. Give
                // the probes opposite polarities so ordinary centered playback
                // can be measured separately instead of counted as leakage.
                frame.fill(0.0);
                let angle = phase * std::f32::consts::TAU;
                // The voice process also plays a centered 1800 Hz tone at
                // the game's frequency. Excluding the game must preserve it.
                let (signal, center) = if hz == TONES[0] {
                    (0.0005 * angle.sin(), 0.0005 * (2.0 * angle).sin())
                } else {
                    (0.001 * angle.sin(), 0.0)
                };
                frame[0] = center + signal;
                frame[1] = center - signal;
                phase = (phase + step).fract();
            }
        },
        |_| {},
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

struct Program(String);

impl Program {
    fn new() -> Result<Self> {
        let name = format!("FarwingAudioTest-{}.exe", uuid::Uuid::new_v4().simple());
        std::fs::copy(std::env::current_exe()?, std::env::temp_dir().join(&name))?;
        Ok(Self(name))
    }

    fn play(&self, device: &str, hz: f32) -> Result<Tone> {
        let child = Command::new(std::env::temp_dir().join(&self.0))
            .args([
                "--ignored",
                "isolate_applications_without_muting_local_playback",
            ])
            .env(DEVICE, device)
            .env("FARWING_TEST_AUDIO_HZ", hz.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .creation_flags(0x08000000)
            .spawn()?;
        Ok(Tone(child))
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(std::env::temp_dir().join(&self.0));
    }
}

struct Tone(std::process::Child);

impl Drop for Tone {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

// Keep only the energy of the four test frequencies, never desktop audio.
#[derive(Default)]
struct Meter {
    energy: [f64; 4],
    center: [f64; 4],
    blocks: usize,
    last: Option<Instant>,
    max_gap: Duration,
}

impl Meter {
    fn add(&mut self, pcm: &[f32], at: Instant) {
        if let Some(last) = self.last.replace(at) {
            self.max_gap = self.max_gap.max(at.saturating_duration_since(last));
        }
        for (n, hz) in TONES.into_iter().enumerate() {
            let (mut x, mut y, mut mid_x, mut mid_y) = (0.0, 0.0, 0.0, 0.0);
            for (i, pair) in pcm.chunks_exact(2).enumerate() {
                let (sin, cos) = (std::f32::consts::TAU * hz * i as f32 / 48_000.0).sin_cos();
                let signal = pair[0] - pair[1];
                let center = pair[0] + pair[1];
                x += signal * sin;
                y += signal * cos;
                mid_x += center * sin;
                mid_y += center * cos;
            }
            self.energy[n] += f64::from(x * x + y * y);
            self.center[n] += f64::from(mid_x * mid_x + mid_y * mid_y);
        }
        self.blocks += 1;
    }

    fn check(&self, raw: &Self, expected: [bool; 4], path: &str) -> Result<()> {
        ensure!(self.blocks >= 60, "{path}: only {} blocks", self.blocks);
        let change: [f64; 4] = std::array::from_fn(|i| {
            10.0 * ((self.energy[i] / self.blocks as f64) / (raw.energy[i] / raw.blocks as f64))
                .log10()
        });
        let center: [f64; 4] = std::array::from_fn(|i| {
            10.0 * ((self.center[i] / self.blocks as f64) / (raw.energy[i] / raw.blocks as f64))
                .log10()
        });
        println!(
            "{path}, change in dB {change:.1?}, centered {center:.1?}, blocks={}, longest gap={:.1?}",
            self.blocks, self.max_gap
        );
        if expected[0] && !expected[1] {
            ensure!(
                center[1] > -12.0,
                "{path}: the voice app's 1800 Hz control tone was lost"
            );
        }
        for ((db, wanted), hz) in change.into_iter().zip(expected).zip(TONES) {
            if wanted {
                ensure!(
                    db > -3.0 && db < 3.0,
                    "{path}: {hz} Hz changed by {db:.1} dB"
                );
            } else {
                ensure!(db < -24.0, "{path}: {hz} Hz leaked at {db:.1} dB");
            }
        }
        Ok(())
    }
}

fn source(owner: impl AudioOwner + 'static, cancel: &CancellationToken) -> Result<Audio> {
    let transport = send::Transport::for_owner(
        Arc::new(|| true),
        cancel.clone(),
        send::Bounds {
            reservation: 250_000,
            maximum: 4_000_000,
            initial: 1_000_000,
            probe: 4_000_000,
        },
        send::Config {
            network_floor: 250_000,
            startup_ceiling: 1_500_000,
            probe_timer: None,
        },
    );
    let source = Audio::new(
        Arc::new(owner),
        cancel.clone(),
        Arc::new(AtomicBool::new(true)),
        transport,
    );
    source.configure(Some(crate::media::audio::encoder::Config::negotiated(
        "maxaveragebitrate=160000",
        Some(20),
    )?));
    Ok(source)
}

#[test]
#[ignore = "plays four quiet generated tones on a Windows output and measures their loopback levels"]
fn isolate_applications_without_muting_local_playback() -> Result<()> {
    use anyhow::Context;
    let host = cpal::default_host();
    if let Ok(id) = std::env::var(DEVICE) {
        let output = host
            .output_devices()?
            .find(|d| d.id().is_ok_and(|v| v.id() == id))
            .context("test output unavailable")?;
        let _tone = tone(&output, std::env::var("FARWING_TEST_AUDIO_HZ")?.parse()?)?;
        let _ = std::io::stdin().read(&mut [0]);
        return Ok(());
    }
    ensure!(process_loopback::supported());
    let devices = loopback::Devices::new()?;
    let output = host
        .output_devices()?
        .find(|d| {
            d.description().is_ok_and(|v| {
                let name = v.name().to_ascii_lowercase();
                ["farwing", "oculus", "cable input"]
                    .iter()
                    .any(|s| name.contains(s))
            })
        })
        .or_else(|| host.default_output_device())
        .context("no audio output")?;
    let id = output.id()?;
    let endpoint = devices
        .endpoint(Some(id.id()))?
        .context("no loopback endpoint")?;
    assert_eq!(
        Windows::source_name(&endpoint, &loopback::Route::Device),
        endpoint.name()
    );
    let (voice, game, music) = (Program::new()?, Program::new()?, Program::new()?);
    let voice_a = voice.play(id.id(), TONES[0])?;
    let _game = game.play(id.id(), TONES[1])?;
    let _music = music.play(id.id(), TONES[2])?;
    let _voice_b = voice.play(id.id(), TONES[3])?;
    let mut selection = Selection {
        device: Some(Device {
            id: endpoint.id.clone(),
            name: endpoint.name(),
        }),
        apps: AudioApps::default(),
    };
    let owner = super::super::access::Handle::default();
    owner.set_allowed(true);
    let request = owner.subscribe().borrow().unwrap();
    let lease = owner
        .lease(&request)
        .with_grants(vec!["view".into(), "audio".into()]);
    let cancel = CancellationToken::new();
    let direct = source(lease, &cancel)?;
    let forwarded = source(HostAudio(owner.clone()), &cancel)?;
    owner.set_audio_selection(selection.clone())?;
    owner.set_exclude_calls(false)?;
    std::thread::scope(|threads| -> Result<()> {
        let _stop = cancel.clone().drop_guard();
        threads.spawn(|| direct.run());
        threads.spawn(|| forwarded.run());
        let raw = Arc::new(Mutex::new(Meter::default()));
        let meter = raw.clone();
        let _reference = loopback::subscribe(
            &endpoint,
            loopback::Route::Device,
            Arc::new(move |pcm, at| meter.lock().unwrap().add(&pcm, at)),
        )?;
        let measure = |step: &str, expected: [bool; 4]| -> Result<()> {
            std::thread::sleep(Duration::from_millis(950));
            *raw.lock().unwrap() = Meter::default();
            for source in [&direct, &forwarded] {
                while source.frames().pop().is_some() {}
            }
            let mut meters = [Meter::default(), Meter::default()];
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(1) {
                for (source, meter) in [&direct, &forwarded].into_iter().zip(&mut meters) {
                    while let Some(frame) = source.frames().pop() {
                        if source.current(frame.generation) {
                            meter.add(&frame.samples, frame.created);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let raw = raw.lock().unwrap();
            ensure!(
                raw.blocks >= 60 && raw.center[1] > 1e-8 && raw.energy.iter().all(|e| *e > 1e-8),
                "missing local tones"
            );
            assert!(forwarded.allowed());
            for ((path, source), filtered) in [("direct", &direct), ("forwarded", &forwarded)]
                .into_iter()
                .zip(&meters)
            {
                if source.allowed() {
                    filtered.check(&raw, expected, &format!("{step} {path}"))?;
                } else {
                    assert_eq!(filtered.blocks, 0);
                }
            }
            Ok(())
        };
        measure("system", [true; 4])?;
        let apps = loopback::applications::list(&devices.list()?)?.unwrap();
        assert!(
            apps.iter()
                .any(|a| a.name == voice.0 && a.playing && a.multiple)
        );

        selection.apps.mode = AudioMode::Only;
        owner.set_audio_selection(selection.clone())?;
        measure("only-empty", [false; 4])?;
        selection
            .apps
            .included
            .insert("FarwingAudioTest-offline.exe".into());
        owner.set_audio_selection(selection.clone())?;
        measure("only-offline", [false; 4])?;
        selection.apps.included = BTreeSet::from([game.0.clone()]);
        owner.set_audio_selection(selection.clone())?;
        measure("only-game", [false, true, false, false])?;
        selection.apps.included = BTreeSet::from([voice.0.clone(), music.0.clone()]);
        owner.set_exclude_calls(true)?;
        owner.set_audio_selection(selection.clone())?;
        let both = [true, false, true, true];
        measure("only-multi", both)?;
        assert_eq!(
            Windows::source_name(&endpoint, &Windows::route(&selection, true)?),
            mode_label(AudioMode::Only)
        );
        let pid = voice_a.0.id();
        drop(voice_a);
        let restarted = voice.play(id.id(), TONES[0])?;
        assert_ne!(pid, restarted.0.id());
        measure("new-pid", both)?;
        direct.set_media_allowed(false);
        assert!(!direct.allowed());
        measure("direct-disabled", both)?;
        direct.set_media_allowed(true);
        assert!(direct.allowed());
        measure("direct-rejoined", both)?;

        selection.apps.mode = AudioMode::Exclude;
        selection.apps.excluded.insert(game.0.clone());
        owner.set_audio_selection(selection.clone())?;
        measure("exclude-native", both)?;
        selection.apps.excluded = BTreeSet::from([voice.0.clone()]);
        owner.set_audio_selection(selection.clone())?;
        measure("exclude-instances", [false, true, true, false])?;
        selection.apps.excluded.insert(music.0.clone());
        owner.set_exclude_calls(false)?;
        owner.set_audio_selection(selection.clone())?;
        measure("exclude-multi", [false, true, false, false])?;
        assert_eq!(
            Windows::source_name(&endpoint, &Windows::route(&selection, false)?),
            mode_label(AudioMode::Exclude)
        );
        selection.apps.mode = AudioMode::System;
        owner.set_audio_selection(selection.clone())?;
        measure("restored", [true; 4])?;
        Ok(())
    })
}
