//! Windows devices and layout operations used by the shared screen pool.
use crate::features::host::{
    Lease, cameras, capture, desktop, displays::{Session, fallback}, forwarding, listen::Listen,
};
use crate::features::stream_control::{publisher, wire::DisplayKind};
use crate::platform::display::topology::{self, SavedTopology, Target, Topology};
use anyhow::Result;
use farwing_client_core::features::host::screens::{self, Inventory, Scale};
use farwing_client_core::media::publish::{EncodingSettings, encoder::Prepared};
use std::sync::Arc;
use std::time::Duration;

pub(crate) struct Windows;

pub(super) mod shared {
    use super::*;
    use std::sync::LazyLock;
    static MONITOR: LazyLock<Arc<screens::Monitor<Windows>>> = LazyLock::new(screens::Monitor::new);
    pub(in crate::features::host::peer) fn subscribe()
    -> tokio::sync::watch::Receiver<Option<Arc<Inventory<Target>>>> {
        MONITOR.subscribe()
    }
}

impl screens::Backend for Windows {
    type Lease = Lease;
    type Target = Target;
    type Layout = Session;
    type Listen = Listen;

    fn hello() -> crate::protocol::peer::Hello {
        publisher::host_hello()
    }
    fn inventory(initial: bool) -> Result<Inventory<Target>> {
        // The first periodic refresh replaces the older modes reused at startup.
        let max_age = if initial {
            topology::INVENTORY_KEEP
        } else {
            topology::INVENTORY_REUSE
        };
        let read_at = std::time::Instant::now();
        let topology = Topology::query(false)?;
        Ok(Inventory {
            read_at,
            targets: topology.targets_within(max_age)?,
            screens: capture::screens()?,
            layout: Topology::query(true)
                .and_then(|topology| topology.snapshot())
                .inspect_err(|error| tracing::debug!(error = %format!("{error:#}"), "display layout not read"))
                .ok(),
        })
    }

    fn screens() -> Result<Vec<capture::Screen>> {
        capture::screens()
    }
    fn probe(screen: &capture::Screen, active: impl Fn() -> bool) -> Result<capture::Screen> {
        fallback::probe(screen, Duration::from_secs(2), active)
    }
    fn cameras() -> &'static Arc<farwing_client_core::features::host::cameras::Devices> {
        &cameras::DEVICES
    }
    fn listening(listen: &Listen) -> bool {
        listen.active()
    }
    async fn set_listening(
        listen: &mut Listen,
        start: bool,
        device: Option<&str>,
        using: Option<Arc<cameras::Use>>,
    ) -> Result<()> {
        listen.set(start, device, using).await
    }
}

impl screens::Access for Lease {
    fn nickname(&self) -> String {
        self.shared().profile().nickname
    }
    fn updating(&self) -> bool {
        self.shared().updating()
    }
    fn display_allowed(&self) -> bool {
        self.shared().display_allowed()
    }
    fn display_expansion_allowed(&self) -> bool {
        self.shared().display_expansion_allowed()
    }
    fn listen_access(&self) -> Option<Option<String>> {
        self.shared().listen_access()
    }
    fn camera_access(&self) -> bool {
        self.shared().camera_access()
    }
    fn camera_defaults(&self, id: &str) -> Option<crate::media::camera::Params> {
        self.shared().camera_defaults(id)
    }
    fn record_camera(&self) {
        self.shared().record_camera()
    }
    fn set_eligible(&self, participant: u64, watching: bool) {
        forwarding::set_eligible(participant, watching)
    }
    async fn capabilities(
        &self,
        screen: capture::Screen,
        gpu_compatibility: bool,
    ) -> Result<Arc<desktop::Capabilities>> {
        Lease::prepare_media(self, screen, gpu_compatibility).await
    }
    fn negotiate(
        options: &publisher::ConnectOptions,
        screen: capture::Screen,
        capabilities: &desktop::Capabilities,
        settings: EncodingSettings,
    ) -> Result<Prepared> {
        desktop::prepare(options, screen, &capabilities.codecs, settings)
    }
    fn begin_stream(&self, index: usize) -> Result<Self> {
        Lease::begin_stream(self, index)
    }
    fn clear_stream(&self) {
        self.shared().clear_stream()
    }
    fn preparing_fallback(&self) {
        self.shared().update(
            true,
            true,
            crate::i18n::t().features.screen_preparing_persistent,
        )
    }
    fn recovery_failed(&self, message: String) {
        self.shared().recovery_failed(message)
    }
}

impl screens::Target for Target {
    fn source(&self) -> &str {
        &self.source
    }
    fn identity(&self) -> &str {
        &self.identity
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn fallback_role(&self) -> farwing_client_core::features::host::displays::fallback::Role {
        fallback::role(self)
    }
    fn available(&self) -> bool {
        self.active && self.available
    }
    fn modes(&self) -> impl Iterator<Item = (u32, u32)> {
        self.modes.iter().map(|m| (m.width, m.height))
    }
    fn preferred_mode(&self) -> Option<(u32, u32)> {
        self.preferred_mode
    }
    fn scale(&self) -> Option<Scale<'_>> {
        self.dpi.as_ref().map(|dpi| Scale {
            current: dpi.current,
            recommended: dpi.recommended,
            supported: &dpi.supported,
        })
    }
    fn hdr_supported(&self) -> bool {
        self.hdr_supported
    }
}

impl screens::Layout<Lease, Target> for Session {
    fn annotate(
        &self,
        screen: &mut capture::Screen,
        target: &mut Option<Target>,
    ) -> Result<DisplayKind> {
        self.annotate(screen, target)
    }
    fn initial_size(&self, screen: &capture::Screen) -> Option<(u32, u32)> {
        self.initial_size(screen)
    }
    fn observe_layout(&self, layout: &SavedTopology) -> Result<()> {
        self.observe_layout(layout)
    }
    fn owns(&self, identity: &str) -> bool {
        self.owns(identity)
    }
    fn fallback_screen(&self) -> Result<screens::Fallback> {
        self.fallback_screen()
    }
    fn allows_fallback_retirement(&self) -> bool {
        self.allows_fallback_retirement()
    }
    async fn prepare(&self, options: publisher::ConnectOptions) -> Result<capture::Screen> {
        self.prepare(options).await
    }
    async fn rollback_preparation(&self) -> Result<()> {
        self.rollback_preparation().await
    }
    async fn ensure_fallback(&self, screen: capture::Screen) -> Result<Option<capture::Screen>> {
        self.ensure_fallback(screen).await
    }
    async fn retire_fallback(&self, identity: String) -> Result<bool> {
        self.retire_fallback(identity).await
    }
    async fn create(&self, lease: &Lease, size: (u32, u32), scale: u32) -> Result<capture::Screen> {
        self.create(lease, size, scale).await
    }
    async fn remove(&self, identity: String) -> Result<()> {
        self.remove(identity).await
    }
    async fn enter_super(&self, width: u32, height: u32, scale: u32) -> Result<capture::Screen> {
        self.enter_super(width, height, scale).await
    }
    async fn quit_super(&self) -> Result<()> {
        self.quit_super().await
    }
    async fn set_resolution(
        &self,
        target: Target,
        width: u32,
        height: u32,
    ) -> Result<capture::Screen> {
        self.set_resolution(target, width, height).await
    }
    async fn set_dpi(&self, target: Target, scale: u32) -> Result<()> {
        self.set_dpi(target, scale).await
    }
    async fn close(&self) -> Result<()> {
        self.close().await
    }
}
