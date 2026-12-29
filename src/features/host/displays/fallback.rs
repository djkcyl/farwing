//! Machine-owned headless display. It is deliberately absent from session
//! journals/preferences: closing a connection must not unplug the only screen.
use super::*;
use crate::i18n::t;
use crate::platform::display::{
    topology::VirtualProvider,
    virtual_driver::{FALLBACK_ID, Output},
};
use policy::fallback::{self as plan, Action, Mode as Record};
use std::time::Instant;

#[cfg(test)]
mod tests;

pub(crate) fn role(target: &Target) -> plan::Role {
    match target.virtual_provider {
        None => plan::Role::Physical,
        Some(VirtualProvider::Farwing) => plan::Role::LocalVirtual,
        Some(VirtualProvider::OpenUuyc) => plan::Role::SharedVirtual,
        Some(VirtualProvider::Foreign) => plan::Role::Foreign,
    }
}

pub(super) fn outputs(targets: &[Target]) -> impl Iterator<Item = plan::Output<'_>> + Clone {
    targets.iter().map(|t| plan::Output {
        identity: &t.identity,
        active: t.active,
        available: t.available,
        role: role(t),
    })
}

fn path() -> Result<PathBuf> {
    // Display recovery is independent from account login/authorization. The
    // background host keeps using the machine directory even after the account
    // vault is disabled.
    let root = if crate::platform::windows::host_service::vault::is_host_identity()? {
        crate::platform::windows::host_service::vault::root()?.join("displays")
    } else {
        store::root()?
    };
    Ok(root.join("fallback.json"))
}
fn clear_record() -> Result<()> {
    match std::fs::remove_file(path()?) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
/// The monitor of a driver output. Windows may present it through its render
/// adapter, under another adapter and target ID than the driver reports.
fn output_identity(output: Output) -> Result<Option<String>> {
    Ok(Topology::query(false)?.identity_of(output.adapter, output.target))
}
pub(crate) fn pin() -> Result<Option<Driver>> {
    if Driver::device_instance().is_err() {
        return Ok(None);
    }
    let driver = Driver::open()?;
    driver.pin_fallback()?;
    Ok(Some(driver))
}
pub(super) fn identity(driver: &Driver) -> Result<Option<String>> {
    Ok(driver.fallback()?.map(output_identity).transpose()?.flatten())
}
pub(super) fn screen(driver: &Driver) -> Result<Option<capture::Screen>> {
    let Some(output) = driver.fallback()? else {
        return Ok(None);
    };
    screen_for(output)
}
pub(super) fn screen_for(output: Output) -> Result<Option<capture::Screen>> {
    let Some(identity) = output_identity(output)? else {
        return Ok(None);
    };
    let targets = Topology::query(true)?.metadata()?;
    let Some(target) = targets.iter().find(|t| t.identity == identity) else {
        return Ok(None);
    };
    let Some(mut screen) = capture::screens()?
        .into_iter()
        .find(|s| s.identity.as_deref() == Some(target.identity.as_str()))
    else {
        return Ok(None);
    };
    screen.render_adapter = crate::platform::graphics::encoding_adapters()?
        .first()
        .map(|a| a.luid);
    Ok(Some(screen))
}

/// Caller holds DisplayMutation. `ignore` contains only its verified session
/// targets about to be removed; no other driver's target is excluded this way.
pub(super) fn ensure(
    driver: &Driver,
    width: u32,
    height: u32,
    ignore: &[String],
    verify_frame: bool,
) -> Result<Option<capture::Screen>> {
    let existing = driver.fallback()?;
    let existing_identity = existing.map(output_identity).transpose()?.flatten();
    let targets = Topology::query(true)?.metadata()?;
    if !plan::needed(outputs(&targets).filter(|o| {
        Some(o.identity) != existing_identity.as_deref()
            && !ignore.iter().any(|id| id == o.identity)
            // A live handoff reaches this point only after the shared
            // desktop was missing or failed its frame probe.
            && (!verify_frame || o.role != plan::Role::SharedVirtual)
            && o.active
    })) {
        return screen(driver);
    }
    let record = Record::resolve(store::read::<Record>(&path()?)?, width, height)?;
    store::write(&path()?, &record)?; // Intent survives an owner/driver restart.
    if let Some(screen) = screen(driver)? {
        return Ok(Some(screen));
    }
    // Don't change an adapter underneath an existing manual display.
    if existing.is_none()
        && !targets
            .iter()
            .any(|t| t.virtual_provider == Some(VirtualProvider::Farwing))
    {
        let gpu = crate::platform::graphics::encoding_adapters()?
            .first()
            .cloned()
            .context(t().features.screen_render_adapter_missing)?;
        driver.render_adapter(gpu.luid)?;
    }
    let output = driver.add_fallback(record.width, record.height, record.hz)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let identity = loop {
        if let Some(identity) = output_identity(output)?
            && Topology::query(false)?
                .metadata()?
                .iter()
                .any(|t| t.identity == identity && t.available)
        {
            break identity;
        }
        ensure!(
            Instant::now() < deadline,
            "{}",
            t().features.screen_persistent_not_appeared
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    // Re-read after arrival: keep newly connected physical monitors and do not
    // re-activate a virtual screen that its owner already reclaimed.
    let mut layout = Topology::query(true)?.snapshot()?;
    if record.place(&mut layout, &identity, format!("fallback/{FALLBACK_ID}"))? {
        Topology::apply(&layout)?;
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let selected = loop {
        if let Some(screen) = screen(driver)? {
            break screen;
        }
        ensure!(
            Instant::now() < deadline,
            "{}",
            t().features.screen_persistent_not_capturable
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    if !verify_frame {
        return Ok(Some(selected));
    }
    probe(&selected, Duration::from_secs(3), || true)
        .context(t().features.screen_persistent_no_frame)?;
    tracing::info!(screen=%identity, "persistent headless display ready");
    Ok(Some(selected))
}

pub(crate) fn probe(
    selected: &capture::Screen,
    timeout: Duration,
    active: impl Fn() -> bool,
) -> Result<capture::Screen> {
    let _runtime = crate::features::host::encoder::Runtime::new()?;
    let mut desktop = capture::Desktop::open_selected(selected)?;
    let deadline = Instant::now() + timeout;
    while active() && Instant::now() < deadline {
        if desktop
            .next(
                20,
                crate::media::geometry::Tier::P720,
                false,
                false,
                (1280, 720),
            )?
            .is_some()
            && desktop.available
        {
            return Ok(desktop.screen.clone());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("{}", t().features.screen_requested_unavailable)
}

pub(super) fn retire(driver: &Driver, replacement_identity: Option<&str>) -> Result<bool> {
    let (output, users) = driver.fallback_state()?;
    if users > u32::from(driver.owns_fallback_pin()) {
        return Ok(false);
    }
    let own = output.map(output_identity).transpose()?.flatten();
    let targets = Topology::query(true)?.metadata()?;
    if plan::replacement(outputs(&targets), own.as_deref(), &[], replacement_identity).is_none() {
        return Ok(false);
    }
    if output.is_none() {
        clear_record()?;
        return Ok(true);
    }
    // The driver checks live per-handle pins atomically with removal. A second
    // connection appearing after this snapshot cannot lose its fallback.
    if let Err(error) = driver.remove(FALLBACK_ID) {
        if error
            .downcast_ref::<windows::core::Error>()
            .is_some_and(|e| {
                e.code()
                    == windows::core::HRESULT::from_win32(windows::Win32::Foundation::ERROR_BUSY.0)
            })
        {
            return Ok(false);
        }
        return Err(error);
    }
    clear_record()?;
    tracing::info!("persistent headless display retired after replacement became ready");
    Ok(true)
}

#[derive(Default)]
pub(crate) struct Maintainer {
    policy: plan::Maintenance,
}
impl Maintainer {
    pub(crate) fn tick(&mut self) -> Result<()> {
        if Driver::device_instance().is_err() {
            self.policy = plan::Maintenance::default();
            return Ok(());
        }
        let _serial = display::recovery::Serial::acquire()?;
        let driver = Driver::open()?;
        let (own, users) = driver.fallback_state()?;
        if own.is_none() && !path()?.is_file() {
            self.policy = plan::Maintenance::default();
            return Ok(());
        }
        // An active connection owns the capture handoff, including super-screen
        // restoration. File cleanup releases pins even after a process crash.
        if users != 0 {
            self.policy = plan::Maintenance::default();
            return Ok(());
        }
        let own_identity = own.map(output_identity).transpose()?.flatten();
        let targets = Topology::query(true)?.metadata()?;
        match self
            .policy
            .observe(own_identity.as_deref(), outputs(&targets), Instant::now())
        {
            Action::Keep => {}
            Action::Retire(other) => {
                retire(&driver, Some(other))?;
            }
            Action::Ensure => {
                if own.is_some() || store::read::<Record>(&path()?)?.is_some() {
                    ensure(&driver, 1920, 1080, &[], false)?;
                }
            }
        }
        Ok(())
    }
}
pub(crate) fn start_background() {
    // Installed mode has one account-independent service agent. A portable GUI
    // needs a local maintainer only while that service is unavailable.
    if crate::platform::windows::host_service::install::running().unwrap_or(false) {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("display-fallback".into())
            .spawn(|| {
                let mut owner = Maintainer::default();
                let mut last_error = String::new();
                loop {
                    if crate::platform::windows::host_service::install::running().unwrap_or(false) {
                        owner.policy = plan::Maintenance::default();
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                    match owner.tick() {
                        Ok(()) => last_error.clear(),
                        Err(e) => {
                            let e = format!("{e:#}");
                            if e != last_error {
                                tracing::warn!(error=%e,"headless display maintenance deferred");
                                last_error = e;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
    });
}
