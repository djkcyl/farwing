//! Connect native media preparation to the shared host startup deadline.
pub(crate) use farwing_client_core::session::host::startup::Probe;

pub(crate) fn start(host: &crate::features::host::Handle) -> Probe {
    let host = host.clone();
    Probe::start(move |token| async move { host.prepare_startup(token).await })
}
