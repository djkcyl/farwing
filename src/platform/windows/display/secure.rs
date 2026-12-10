//! Display changes on a lock or sign-in screen. Windows takes them only from
//! the desktop it shows, and only SYSTEM may enter that one: the background
//! host asks its service, which runs a `display-agent` in the session; the
//! agent moves to the input desktop, makes the one change and exits.
use super::topology::{SavedTopology, Topology};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(crate) enum Job {
    Layout(SavedTopology),
    Dpi { identity: String, dpi: u32 },
    Hdr { identity: String, enable: bool },
}

/// The agent's exit codes.
pub(crate) const DONE: u32 = 0;
pub(crate) const FAILED: u32 = 1;
/// Windows refused it there too.
pub(crate) const REFUSED: u32 = 5;

/// Has the service make `job` on the shown desktop. `false` when this
/// process can't ask (not the background host); an error when it failed.
pub(crate) fn delegate(job: Job) -> Result<bool> {
    if !crate::platform::windows::host_service::resident::is_owner() {
        return Ok(false);
    }
    use base64::Engine;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&job)?);
    crate::platform::windows::host_service::requests::secure_display(encoded)?;
    tracing::info!("display change made on the lock or sign-in screen");
    Ok(true)
}

/// The agent: the job, on the input desktop; its exit code. A fresh thread
/// moves there (one that ever had a window can't).
pub(crate) fn run(encoded: &str) -> u32 {
    let encoded = encoded.to_owned();
    std::thread::spawn(move || job(&encoded))
        .join()
        .unwrap_or(FAILED)
}

fn job(encoded: &str) -> u32 {
    let result = (|| -> Result<()> {
        use base64::Engine;
        let job: Job = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded)?,
        )?;
        enter_input_desktop()?;
        match job {
            Job::Layout(layout) => {
                layout.apply()?;
            }
            Job::Dpi { identity, dpi } => Topology::query(false)?
                .metadata()?
                .into_iter()
                .find(|t| t.identity == identity && t.available)
                .context(t().system.display_target_disconnected)?
                .set_dpi(dpi, || true)?,
            Job::Hdr { identity, enable } => {
                ensure!(
                    super::topology::set_virtual_hdr(&identity, enable)?,
                    "{}",
                    t().system.display_target_disconnected
                );
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => DONE,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "display change on the secure desktop failed");
            if error.to_string() == t().system.display_desktop_unavailable {
                REFUSED
            } else {
                FAILED
            }
        }
    }
}

fn enter_input_desktop() -> Result<()> {
    use windows::Win32::System::StationsAndDesktops::*;
    unsafe {
        let desktop = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(
                DESKTOP_READOBJECTS.0
                    | DESKTOP_WRITEOBJECTS.0
                    | DESKTOP_CREATEWINDOW.0
                    | DESKTOP_ENUMERATE.0
                    | DESKTOP_SWITCHDESKTOP.0,
            ),
        )?;
        // Kept open: the thread stays on it until the agent exits.
        SetThreadDesktop(desktop)?;
    }
    Ok(())
}
