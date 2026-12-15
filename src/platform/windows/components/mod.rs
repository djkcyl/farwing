//! Runtime component checks. Only the desktop application manages installations.
#[cfg(feature = "desktop")]
pub(crate) mod application;
pub(crate) mod device;
#[cfg(feature = "desktop")]
pub(crate) mod driver;
pub(crate) mod files;
pub(crate) mod location;
#[cfg(feature = "desktop")]
mod maintenance;
#[cfg(feature = "desktop")]
mod profile;
#[cfg(feature = "desktop")]
pub(crate) mod suite;
#[cfg(feature = "desktop")]
use maintenance::elevate;
#[cfg(feature = "desktop")]
pub use maintenance::{Operation, RemovalOptions};
#[cfg(feature = "desktop")]
pub(crate) use maintenance::{
    UpdateCancelled, await_update, execute, prepare_update, request, status, trust_certificate,
};

use crate::i18n::t;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::{Foundation::HANDLE, System::Threading::*};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Kind {
    #[cfg(feature = "desktop")]
    Application,
    #[cfg(feature = "desktop")]
    Suite,
    #[value(skip)]
    HostService,
    #[value(skip)]
    InputDriver,
    #[value(skip)]
    DisplayDriver,
    AudioDriver,
}

static MAINTENANCE: AtomicBool = AtomicBool::new(false);
pub(crate) fn maintaining() -> bool {
    MAINTENANCE.load(Ordering::Acquire)
}
pub(crate) fn elevated() -> Result<bool> {
    use windows::Win32::Security::*;
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let token = super::host_service::pipe::Handle(token);
        let mut elevation = TOKEN_ELEVATION::default();
        let mut length = 0;
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of_val(&elevation) as u32,
            &mut length,
        )?;
        Ok(elevation.TokenIsElevated != 0)
    }
}

pub(crate) struct Status {
    pub label: String,
    pub installed: bool,
    pub removable: bool,
    pub ready: bool,
}

impl Kind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            #[cfg(feature = "desktop")]
            Self::Application => t().system.component_application,
            #[cfg(feature = "desktop")]
            Self::Suite => t().system.component_suite,
            Self::HostService => t().system.component_host_service,
            Self::InputDriver => t().system.component_input_driver,
            Self::DisplayDriver => t().system.component_display_driver,
            Self::AudioDriver => t().system.component_audio_driver,
        }
    }
}

#[cfg(not(feature = "desktop"))]
pub(crate) fn status(kind: Kind) -> Result<Status> {
    match kind {
        Kind::HostService => super::host_service::install::status(),
        Kind::InputDriver => device::INPUT.status(),
        Kind::DisplayDriver => Ok(device::display_status(device::DISPLAY.status()?)),
        Kind::AudioDriver => device::AUDIO.status(),
    }
}
