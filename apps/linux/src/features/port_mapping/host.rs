//! Bind the shared port receiver to the participant's live permissions.
use crate::features::host::Lease;
use farwing_client_core::features::port_mapping::host;
pub(crate) use host::Status;

impl host::Access for Lease {
    fn requested(&self) -> bool {
        self.shared().requested()
    }
    fn port_policy(&self) -> (bool, u64) {
        self.shared().port_policy()
    }
    fn port_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.shared().port_changes()
    }
    fn port_status(&self, status: Status) {
        self.shared().port_status(status);
    }
    fn record_port(&self, target: String) {
        self.shared().record_port(target);
    }
}
