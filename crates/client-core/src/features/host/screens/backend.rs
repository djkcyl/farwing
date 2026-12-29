//! Interfaces used by the shared display pool. An output keeps its native
//! identity and supported modes from enumeration to the requested change.
use super::Inventory;
use crate::features::host::cameras;
use crate::features::host::displays::SavedTopology;
use crate::features::stream_control::{publisher::ConnectOptions, wire::DisplayKind};
use crate::media::{
    camera::Params,
    capture::Screen,
    publish::{
        EncodingSettings,
        encoder::{Capabilities, Prepared},
    },
};
use crate::session::host::peer::{channels, media};
use anyhow::Result;
use std::sync::Arc;

pub struct Scale<'a> {
    pub current: u32,
    pub recommended: u32,
    pub supported: &'a [u32],
}

pub trait Target: Clone + Eq + Send + Sync + 'static {
    fn source(&self) -> &str;
    fn identity(&self) -> &str;
    fn name(&self) -> &str;
    fn fallback_role(&self) -> crate::features::host::displays::fallback::Role;
    fn available(&self) -> bool;
    fn modes(&self) -> impl Iterator<Item = (u32, u32)>;
    fn preferred_mode(&self) -> Option<(u32, u32)>;
    fn scale(&self) -> Option<Scale<'_>>;
    fn hdr_supported(&self) -> bool;
}

pub trait Access: channels::Access + media::Access {
    fn nickname(&self) -> String;
    fn updating(&self) -> bool;
    fn display_allowed(&self) -> bool;
    fn display_expansion_allowed(&self) -> bool;
    fn listen_access(&self) -> Option<Option<String>>;
    fn camera_access(&self) -> bool;
    fn camera_defaults(&self, id: &str) -> Option<Params>;
    fn record_camera(&self);
    fn set_eligible(&self, participant: u64, watching: bool);
    fn capabilities(
        &self,
        screen: Screen,
        gpu_compatibility: bool,
    ) -> impl Future<Output = Result<Arc<Capabilities>>> + Send;
    fn negotiate(
        options: &ConnectOptions,
        screen: Screen,
        capabilities: &Capabilities,
        settings: EncodingSettings,
    ) -> Result<Prepared>;
    fn begin_stream(&self, index: usize) -> Result<Self>;
    fn clear_stream(&self);
    fn preparing_fallback(&self);
    fn recovery_failed(&self, message: String);
}

/// A monitor can remain in the driver after it left the active desktop.
pub enum Fallback {
    Absent,
    Detached,
    Active(Screen),
}

pub trait Layout<L: Access, T: Target>: Send + Sync + 'static {
    fn annotate(&self, screen: &mut Screen, target: &mut Option<T>) -> Result<DisplayKind>;
    fn initial_size(&self, screen: &Screen) -> Option<(u32, u32)>;
    fn observe_layout(&self, layout: &SavedTopology) -> Result<()>;
    fn owns(&self, identity: &str) -> bool;
    fn fallback_screen(&self) -> Result<Fallback>;
    fn allows_fallback_retirement(&self) -> bool;
    fn prepare(&self, options: ConnectOptions) -> impl Future<Output = Result<Screen>> + Send;
    fn rollback_preparation(&self) -> impl Future<Output = Result<()>> + Send;
    fn ensure_fallback(
        &self,
        screen: Screen,
    ) -> impl Future<Output = Result<Option<Screen>>> + Send;
    fn retire_fallback(&self, identity: String) -> impl Future<Output = Result<bool>> + Send;
    fn create(
        &self,
        lease: &L,
        size: (u32, u32),
        scale: u32,
    ) -> impl Future<Output = Result<Screen>> + Send;
    fn remove(&self, identity: String) -> impl Future<Output = Result<()>> + Send;
    fn enter_super(
        &self,
        width: u32,
        height: u32,
        scale: u32,
    ) -> impl Future<Output = Result<Screen>> + Send;
    fn quit_super(&self) -> impl Future<Output = Result<()>> + Send;
    fn set_resolution(
        &self,
        target: T,
        width: u32,
        height: u32,
    ) -> impl Future<Output = Result<Screen>> + Send;
    fn set_dpi(&self, target: T, scale: u32) -> impl Future<Output = Result<()>> + Send;
    fn close(&self) -> impl Future<Output = Result<()>> + Send;
}

pub trait Backend: Send + Sync + 'static {
    type Lease: Access;
    type Target: Target;
    type Layout: Layout<Self::Lease, Self::Target>;
    type Listen: Send + 'static;
    fn hello() -> crate::protocol::peer::Hello;
    fn inventory(initial: bool) -> Result<Inventory<Self::Target>>;
    fn screens() -> Result<Vec<Screen>>;
    /// Open the returning output and confirm an available frame on a blocking thread.
    fn probe(screen: &Screen, active: impl Fn() -> bool) -> Result<Screen>;
    fn cameras() -> &'static Arc<cameras::Devices>;
    fn listening(listen: &Self::Listen) -> bool;
    fn set_listening(
        listen: &mut Self::Listen,
        start: bool,
        device: Option<&str>,
        using: Option<Arc<cameras::Use>>,
    ) -> impl Future<Output = Result<()>> + Send;
}
