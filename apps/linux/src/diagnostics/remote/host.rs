//! Keep the resident active until its diagnostic worker has returned.
use crate::diagnostics::bundle;
use crate::features::host::Lease;
use crate::platform::windows::host_service::activity::Work;
use farwing_client_core::diagnostics::{
    bundle::export::Export,
    remote::host::{Backend, Host},
};
use std::sync::{Arc, atomic::AtomicBool};
use tokio_util::sync::CancellationToken;

struct Windows {
    lease: Lease,
    _activity: Work,
}
impl Backend for Windows {
    fn diagnostics_access(&self) -> bool {
        self.lease.diagnostics_access()
    }
    fn export(&self) -> anyhow::Result<impl Export> {
        bundle::Task::remote(self.lease.diagnostic_input())
    }
}

pub(crate) fn start(lease: Lease, connected: Arc<AtomicBool>, stop: CancellationToken) -> Host {
    Host::start(
        Windows {
            lease,
            _activity: Work::new(),
        },
        connected,
        stop,
    )
}
