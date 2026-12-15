//! Display-specific ownership and occupancy; package mechanics are shared.
use super::virtual_driver::Driver;
use crate::i18n::t;
use crate::platform::windows::components::{
    Operation, Status, device,
    driver::{Package, Removal},
};
use anyhow::{Context, Result, ensure};
include!(concat!(env!("OUT_DIR"), "/display_driver.rs"));
const PACKAGE: Package = Package {
    device: device::DISPLAY,
    node: "FarwingDisplay",
    description: "Farwing Virtual Display Adapter",
    inf: "FarwingDisplay.inf",
    catalog: "FarwingDisplay.cat",
    files: FILES,
    repair: true,
};
#[derive(Debug, thiserror::Error)]
#[error("{}", crate::i18n::t().system.driver_display_in_use)]
pub(crate) struct DriverInUse;
pub(crate) fn bundled() -> bool {
    PACKAGE.bundled()
}
pub(crate) fn status() -> Result<Status> {
    Ok(device::display_status(PACKAGE.status()?))
}
pub(crate) fn preflight(operation: Operation) -> Result<()> {
    let current = status()?;
    // Updating only the application/service leaves a current driver and its
    // persistent screen intact. Occupancy matters only if we replace/remove it.
    if operation == Operation::Install && current.ready {
        return Ok(());
    }
    if operation == Operation::Uninstall || current.installed {
        drop(removal_plan()?);
    }
    Ok(())
}
pub(crate) fn install() -> Result<bool> {
    let _serial = super::recovery::Serial::acquire()?;
    if status()?.ready {
        return Ok(false);
    }
    preflight(Operation::Install)?;
    PACKAGE.install()
}
fn removal_plan() -> Result<Removal> {
    let plan = PACKAGE.removal()?;
    if let Some(instance) = plan.instance()? {
        for target in super::topology::Topology::query(false)?
            .targets()?
            .iter()
            .filter(|t| t.available)
        {
            let path = target
                .adapter_path
                .trim_start_matches(r"\\?\")
                .trim_start_matches(r"\??\");
            let owner = path.split("#{").next().unwrap_or(path).replace('#', r"\");
            if owner.eq_ignore_ascii_case(&instance) {
                return Err(DriverInUse.into());
            }
        }
        if Driver::device_instance().is_ok() {
            drop(Driver::open().context(t().system.driver_display_busy)?);
        }
    }
    Ok(plan)
}
pub(crate) fn uninstall() -> Result<bool> {
    let _serial = super::recovery::Serial::acquire()?;
    let reboot = removal_plan()?.execute()?;
    if !reboot {
        ensure!(
            !status()?.removable,
            "{}",
            t().system.driver_uninstall_incomplete
        );
    }
    Ok(reboot)
}
