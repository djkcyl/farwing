//! Windows host resources for the shared session driver.
use super::host_client::HostClient;
use crate::account::api::{ClientIdentity, DevicePolicy};
use crate::features::host::{self, AccessRequest, Lease, peer::Peer};
use crate::transport::direct::store;
use anyhow::Result;
use farwing_client_core::session::host::{Access, Backend, Preparation, preparation};
use std::sync::Arc;
use tokio::sync::watch;

impl Backend for HostClient {
    type Access = Lease;
    type Peer = Peer;
    type Layout = Arc<host::displays::Session>;

    fn subscribe(&self) -> watch::Receiver<Option<AccessRequest>> {
        self.host.subscribe()
    }
    fn lease(&self, request: &AccessRequest) -> Lease {
        self.host.lease(request)
    }
    fn requested(&self) -> bool {
        self.host.requested()
    }
    fn end_reason(&self) -> &'static str {
        self.host.end_reason()
    }
    fn disabled(&self, message: String) {
        self.host.update(false, false, message);
    }
    fn status_message(&self) -> String {
        self.host.status().message
    }
    fn media_error(&self) -> Option<String> {
        self.host.status().error
    }
    async fn invalidate_media(&self) {
        self.host.invalidate_media().await
    }
    fn room_closed(&self) {
        self.host.room_closed();
    }

    fn is_active(&self) -> bool {
        self.identity.is_active()
    }
    fn offline(&self) -> bool {
        HostClient::offline(self)
    }
    fn is_guest(&self) -> bool {
        self.identity.is_guest()
    }
    fn client_identity(&self) -> Result<ClientIdentity> {
        self.identity.client_identity()
    }
    fn take_admission(&self, device: &str) -> Option<Option<[u8; 32]>> {
        self.host.assistance.take_admission(device)
    }
    fn accepting_direct(&self) -> bool {
        crate::transport::direct::host::accepting()
    }
    fn trusted_grants(&self, id: &str, key: &str) -> Option<Vec<String>> {
        let device = store::find_trusted(key).filter(|d| d.device_id == id)?;
        store::touch_trusted(&device.public_key);
        Some(store::with_view(&device.grants))
    }
    fn no_longer_trusted(&self, key: &str) -> bool {
        store::no_longer_trusted(key)
    }

    fn desired_policy(&self) -> DevicePolicy {
        self.identity.desired_policy()
    }
    fn published_policy(&self) -> DevicePolicy {
        self.identity.published_policy()
    }
    async fn publish(&self, policy: DevicePolicy) -> Result<()> {
        self.identity.publish(policy).await
    }

    fn prepare(
        &self,
        authorization: &Lease,
        request: Preparation<'_>,
        layout: &mut Option<Self::Layout>,
    ) -> Result<impl Future<Output = Result<Peer>> + Send + 'static> {
        preparation::prepare(self, authorization, request, layout)
    }
}

impl preparation::Backend for HostClient {
    type Screens = host::peer::screens::Windows;
    type Owner = host::SessionLease;

    fn encoding_settings(&self) -> farwing_client_core::media::publish::EncodingSettings {
        self.host.encoding_settings()
    }
    fn reserve(authorization: &Lease) -> Result<Self::Owner> {
        authorization.peer_lease()
    }
    fn bind(
        owner: &Self::Owner,
        incoming: &farwing_client_core::session::host::Incoming,
        direct: Option<farwing_protocol::api::DirectRecord>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Lease {
        owner.controller(
            &incoming.options.device_id,
            &incoming.attempt.participant_id,
            &incoming.controller.public_key,
        );
        owner.bind_session(incoming.attempt.session_id());
        owner.set_record(&incoming.visit, &incoming.controller.device_id, direct);
        owner.set_profile(&incoming.profile());
        owner.with_cancellation(cancel)
    }
    fn attach(layout: &Self::Layout) -> Option<Self::Layout> {
        layout.is_open().then(|| layout.attach()).flatten()
    }
    fn create_layout(authorization: &Lease, device: &str) -> Result<Self::Layout> {
        host::displays::Session::new(authorization.clone(), device)
    }
    fn warm_up(adapters: [u64; 2]) {
        crate::platform::capture::warm_up(&adapters);
    }
    fn prepare_delay() -> Option<std::time::Duration> {
        std::env::var("FARWING_DEV_HOST_PREPARE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(|ms| std::time::Duration::from_millis(ms.min(60_000)))
    }
    async fn start(start: preparation::Start<Self>) -> Result<Peer> {
        Peer::new(start).await
    }
}

impl Access for Lease {
    fn requested(&self) -> bool {
        self.shared().requested()
    }
    fn update(&self, ready: bool, message: &str) {
        self.shared().update(ready, false, message);
    }
    fn fail(&self, message: String) {
        self.shared().fail(message);
    }
    fn for_assistance(&self) -> Self {
        Lease::for_assistance(self)
    }
    fn assist_grants(&self) -> Vec<String> {
        self.shared().assist_grants()
    }
    fn camera_allowed(&self) -> bool {
        self.host().camera_settings().allowed
    }
    fn bind(&self, grants: Vec<String>, limit: Option<&[String]>) -> Self {
        self.with_grants(grants).with_limit(limit)
    }
    fn files_allowed(&self) -> bool {
        self.shared().file_access()
    }
    fn ports_allowed(&self) -> bool {
        self.shared().port_policy().0
    }
    fn grants(&self) -> Vec<String> {
        self.shared().grants()
    }
    fn set_grants(&self, grants: Vec<String>) {
        self.shared().set_grants(grants)
    }
    fn granted(&self, capability: &str) -> bool {
        self.shared().granted(capability)
    }
}

impl farwing_client_core::features::host::operations::Account for HostClient {
    fn is_guest(&self) -> bool {
        self.identity.is_guest()
    }

    fn ended(&self) -> tokio_util::sync::CancellationToken {
        self.identity.ended()
    }
}
