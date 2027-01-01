//! Application ownership and module boundaries.

pub mod app;
pub mod bootstrap;
pub mod viewer;
pub(crate) mod viewer_shortcuts;
pub(crate) mod wallpaper;
static INSTALLED_HANDOFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn schedule_installed_handoff() {
    INSTALLED_HANDOFF.store(true, std::sync::atomic::Ordering::Release);
}
pub fn take_installed_handoff() -> bool {
    INSTALLED_HANDOFF.swap(false, std::sync::atomic::Ordering::AcqRel)
}
pub fn launch_installed(
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> anyhow::Result<()> {
    crate::platform::windows::components::application::start_installed(arguments)
}
pub fn route_installed_gui() -> anyhow::Result<bool> {
    app::maintenance::route_gui().inspect_err(app::maintenance::report_error)
}
pub fn uninstall_application(
    parent: Option<u32>,
    elevated_worker: bool,
    removal: RemovalOptions,
) -> anyhow::Result<bool> {
    let result = app::maintenance::uninstall(parent, elevated_worker, removal);
    if !elevated_worker {
        result.inspect_err(app::maintenance::report_error)
    } else {
        result
    }
}
pub fn update_application(
    silent: bool,
    no_elevate: bool,
    relaunch_gui: bool,
    allow_downgrade: bool,
    preserve_pause: bool,
    elevated_worker: bool,
    owner: Option<String>,
) -> anyhow::Result<bool> {
    app::maintenance::update(
        silent,
        no_elevate,
        relaunch_gui,
        allow_downgrade,
        preserve_pause,
        elevated_worker,
        owner,
    )
}
pub fn apply_service_update(
    owner: String,
    stage: String,
    wait_pid: Option<u32>,
    resume: bool,
    relaunch_session: Option<u32>,
) -> anyhow::Result<bool> {
    app::maintenance::apply_service_update(owner, stage, wait_pid, resume, relaunch_session)
}
pub fn update_error_code(error: &anyhow::Error) -> i32 {
    app::maintenance::update_error_code(error)
}

pub fn host_service() -> anyhow::Result<()> {
    crate::platform::windows::host_service::service::run()
}
pub fn configure_wol(interface: String, mac: String) -> anyhow::Result<()> {
    crate::platform::windows::wol::setup::configure_elevated(interface, mac)
}
pub fn host_resident(parent: u32) -> anyhow::Result<()> {
    crate::platform::windows::host_service::resident::run(parent)
}
pub fn component_error_code(error: &anyhow::Error) -> Option<i32> {
    if error.is::<crate::platform::windows::host_service::install::ActiveSession>() {
        Some(170)
    } else if error.is::<crate::platform::windows::display::install::DriverInUse>() {
        Some(2404)
    } else {
        None
    }
}
pub fn input_agent(pipe: &str, parent: u32) -> anyhow::Result<()> {
    crate::features::host::input::broker::agent(pipe, parent)
}
pub fn capture_agent(pipe: &str, parent: u32) -> anyhow::Result<()> {
    crate::platform::windows::capture_service::agent(pipe, parent)
}
pub fn terminal_daemon(elevated: bool) -> anyhow::Result<()> {
    crate::features::terminal::host::daemon::run(elevated)
}
pub use crate::platform::windows::components::{
    Kind as ComponentKind, Operation as ComponentOperation, RemovalOptions,
};
pub fn component_operation(
    kind: ComponentKind,
    operation: ComponentOperation,
    allow_sas: bool,
    owner: Option<&str>,
    removal: RemovalOptions,
) -> anyhow::Result<bool> {
    crate::platform::windows::components::execute(kind, operation, allow_sas, owner, removal)
}
pub fn purge_machine_data() -> anyhow::Result<()> {
    crate::platform::windows::components::application::purge_machine_data()
}

/// Internal crash-recovery role of the same executable.
pub fn display_recovery(token: &str) -> anyhow::Result<()> {
    crate::features::host::displays::recovery::watch(token)
}

/// Process-isolated encoder capability probe worker (`probe-encoders`).
pub fn probe_encoders(
    adapter: u64,
    vendor: u32,
    gpu_compatibility: bool,
    software: bool,
) -> anyhow::Result<()> {
    crate::platform::windows::encoder::run_probe_worker(
        adapter,
        vendor,
        gpu_compatibility,
        software,
    )
}
