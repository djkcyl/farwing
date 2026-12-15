//! Independent optional HID driver; does not deploy or modify the host service.
use crate::platform::windows::components::{Status, device, driver::Package};
use anyhow::Result;
include!(concat!(env!("OUT_DIR"), "/input_driver.rs"));

const PACKAGE: Package = Package {
    device: device::INPUT,
    node: "FarwingInput",
    description: "Farwing Input",
    inf: "FarwingInput.inf",
    catalog: "FarwingInput.cat",
    files: FILES,
    repair: true,
};
pub(crate) fn bundled() -> bool {
    PACKAGE.bundled()
}
pub(crate) fn status() -> Result<Status> {
    PACKAGE.status()
}
pub(crate) fn install() -> Result<bool> {
    PACKAGE.install()
}
pub(crate) fn uninstall() -> Result<bool> {
    let plan = PACKAGE.removal()?;
    plan.execute()
}
