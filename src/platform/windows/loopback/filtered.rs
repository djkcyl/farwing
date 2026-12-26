//! One process-loopback worker per shared application selection.
use super::{Devices, Samples, applications};
use crate::platform::windows::{
    Handle, call_sound,
    process_loopback::{Capture, Stream, Target},
};
use anyhow::Result;
use farwing_audio::desktop_mix::{DesktopMix, InputClock};
use farwing_client_core::features::host::audio::AudioMode;
use std::collections::BTreeSet;
use std::sync::{atomic::Ordering, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

struct Input {
    target: Target,
    stream: Stream,
    clock: InputClock,
}

impl Input {
    fn drain(&mut self, mix: &mut DesktopMix) -> bool {
        let result = self.stream.drain(|at, _, pcm| {
            if let Some(pcm) = pcm {
                mix.add(&mut self.clock, at, pcm);
            }
        });
        if let Err(error) = result {
            tracing::warn!(%error, target = ?self.target, "application audio stream stopped");
            return false;
        }
        true
    }
}

pub(super) fn start(
    mode: AudioMode,
    names: BTreeSet<String>,
    cancel_calls: bool,
    deliver: Samples,
) -> Result<Capture> {
    Capture::spawn(move |stop, ready| {
        std::thread::scope(|scope| {
            let (publish, changes) = mpsc::sync_channel(1);
            let (_lifetime, closed) = mpsc::channel::<()>();
            let count = names.len();
            // Every client wakes this same thread. Read all pending packets on
            // each wake so the number of sources does not multiply the wait.
            let event = Handle(unsafe { CreateEventW(None, false, false, None)? });
            let mut inputs = Vec::new();
            let mut calls = cancel_calls.then(call_sound::Reader::all_outputs);
            if count > 0 {
                // Enumerating render sessions can take longer than a 10 ms
                // audio block. Keep it off the reader and share it across viewers.
                scope.spawn(move || follow(mode, names, publish, closed));
                update(&mut inputs, changes.recv()??, &event)?;
            }
            let mut mix = DesktopMix::new(call_sound::now());
            tracing::info!(
                ?mode,
                apps = count,
                streams = inputs.len(),
                cancel_calls,
                "desktop application audio opened"
            );
            let _ = ready.send(Ok(()));
            while !stop.load(Ordering::Acquire) {
                if let Ok(targets) = changes.try_recv() {
                    update(&mut inputs, targets?, &event)?;
                }
                unsafe {
                    WaitForSingleObject(event.0, 10);
                }
                inputs.retain_mut(|input| input.drain(&mut mix));
                let now = call_sound::now();
                while let Some((time, mut block)) = mix.take(now) {
                    if let Some(calls) = &mut calls {
                        calls.cancel(&mut block, time);
                    }
                    deliver(block, Instant::now());
                }
            }
            Ok(())
        })
    })
}

fn follow(
    mode: AudioMode,
    names: BTreeSet<String>,
    publish: mpsc::SyncSender<Result<Vec<Target>>>,
    closed: mpsc::Receiver<()>,
) {
    let devices = match Devices::new() {
        Ok(devices) => devices,
        Err(error) => {
            let _ = publish.send(Err(error));
            return;
        }
    };
    loop {
        let targets = applications::targets(mode, &names, &devices);
        if publish.send(targets).is_err()
            || !matches!(
                closed.recv_timeout(Duration::from_millis(500)),
                Err(mpsc::RecvTimeoutError::Timeout)
            )
        {
            return;
        }
    }
}

fn update(inputs: &mut Vec<Input>, targets: Vec<Target>, event: &Handle) -> Result<()> {
    inputs.retain(|input| targets.contains(&input.target));
    let mut failure = None;
    for target in targets {
        if inputs.iter().any(|input| input.target == target) {
            continue;
        }
        match Stream::process(target, event) {
            Ok(stream) => {
                if let Target::AllBut(pid) = target {
                    tracing::info!(pid, "desktop audio excludes a process tree");
                }
                inputs.push(Input {
                    target,
                    stream,
                    clock: InputClock::default(),
                });
            }
            Err(error) => {
                tracing::warn!(?target, %error, "application audio stream unavailable");
                failure = Some(error);
            }
        }
    }
    if inputs.is_empty()
        && let Some(error) = failure
    {
        return Err(error);
    }
    Ok(())
}
