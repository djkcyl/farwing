//! Local permission prompts for the shared control channels.
use crate::features::host::Lease;
use farwing_client_core::session::host::peer::channels;

impl channels::Access for Lease {
    fn control_limited(&self) -> bool {
        self.shared().control_limited()
    }
    async fn ask_control(&self) -> bool {
        self.shared().ask_control().await
    }
    fn annotation_images_allowed(&self) -> bool {
        self.shared().annotation_images_allowed()
    }
    fn grants(&self) -> Vec<String> {
        self.shared().grants()
    }
}
