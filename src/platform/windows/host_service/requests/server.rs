use super::{Device, NAME, Reply, Request};
use crate::i18n::t;
use crate::platform::windows::host_service::{
    pipe::{Handle, Pipe},
    process, resident, user_backend, vault,
};
use anyhow::{Result, ensure};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// Serve the resident `child` (its PID, 0 while there is none).
pub(crate) fn serve(running: &impl Fn() -> bool, child: &AtomicU32) -> Result<()> {
    while running() {
        let sddl = format!("D:P(A;;GA;;;SY)(A;;GRGW;;;{})", vault::host_sid()?);
        let pipe = Pipe::listener_with(&NAME, &sddl, 1, true)?;
        if pipe.accept(running).is_err() {
            continue;
        }
        if let Err(error) = connection(&pipe, running, child) {
            tracing::debug!(%error, "resident request connection ended");
        }
    }
    Ok(())
}

fn connection(pipe: &Pipe, running: &impl Fn() -> bool, child: &AtomicU32) -> Result<()> {
    let pid = pipe.peer_pid(true)?;
    ensure!(
        pid != 0 && pid == child.load(Ordering::Acquire),
        "{}",
        t().system.service_resident_identity_mismatch
    );
    let current = || running() && child.load(Ordering::Acquire) == pid;
    // The resident's default-device routing; dropped (restored) when it leaves.
    let mut routing: Option<crate::platform::windows::virtual_audio::Routing> = None;
    while current() {
        if !pipe.available_within(resident::IDLE_WAIT)? {
            if let Some(routing) = &mut routing
                && let Err(error) = routing.maintain()
            {
                tracing::debug!(%error, "default audio devices not maintained");
            }
            continue;
        }
        let request: Request = pipe.receive_timeout(Duration::from_secs(5), current)?;
        let reply = match request {
            Request::AudioRouting(wanted) => route_audio(&mut routing, wanted),
            request => handle(request, pid),
        }
        .unwrap_or_else(|error| Reply::Error(format!("{error:#}")));
        pipe.send(&reply, current)?;
    }
    Ok(())
}

fn route_audio(
    routing: &mut Option<crate::platform::windows::virtual_audio::Routing>,
    wanted: Option<(bool, bool)>,
) -> Result<Reply> {
    match wanted {
        Some((speakers, microphone)) => routing.get_or_insert_with(Default::default).apply(speakers, microphone)?,
        None => *routing = None,
    }
    Ok(Reply::Done)
}

fn handle(request: Request, pid: u32) -> Result<Reply> {
    Ok(match request {
        Request::Power(action) => {
            crate::platform::windows::system_power::execute(action)?;
            Reply::Done
        }
        Request::WolConfigure(key) => Reply::Adapters(crate::platform::windows::wol::setup::configure(
            &key,
            &tokio_util::sync::CancellationToken::new(),
        )?),
        Request::Device(device) => Reply::Handle(duplicate_into(open(device)?, pid)?),
        Request::UserBackend { session, pid: backend } => {
            user_backend::verify(backend, session)?;
            use windows::Win32::System::Threading::*;
            let process = Handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, backend)? });
            Reply::Handle(duplicate_into(process, pid)?)
        }
        Request::WallpaperSource => Reply::Wallpaper(crate::platform::windows::device_profile::wallpaper_source()?),
        Request::WallpaperImage(source) => {
            use base64::Engine;
            Reply::Bytes(base64::engine::general_purpose::STANDARD.encode(
                crate::platform::windows::device_profile::wallpaper_image(&source)?,
            ))
        }
        Request::AudioRouting(_) => unreachable!("handled with the connection's routing"),
        Request::SecureDisplay(job) => {
            let agent = process::Agent::start_display(process::session(pid)?, &job)?;
            match agent.wait(std::time::Duration::from_secs(20))? {
                crate::platform::windows::display::secure::DONE => Reply::Done,
                crate::platform::windows::display::secure::REFUSED => {
                    anyhow::bail!("{}", t().system.display_desktop_unavailable)
                }
                code => anyhow::bail!("{}", (t().system.display_secure_failed)(&code.to_string())),
            }
        }
    })
}

fn open(device: Device) -> Result<Handle> {
    match device {
        Device::Display => crate::platform::windows::display::virtual_driver::Driver::raw(),
        Device::AudioBridge => crate::platform::windows::virtual_audio::Bridge::raw(),
    }
}

fn duplicate_into(handle: Handle, pid: u32) -> Result<u64> {
    use windows::Win32::{Foundation::*, System::Threading::*};
    let target = Handle(unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, pid)? });
    let mut duplicated = HANDLE::default();
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle.0,
            target.0,
            &mut duplicated,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )?;
    }
    Ok(duplicated.0 as u64)
}
