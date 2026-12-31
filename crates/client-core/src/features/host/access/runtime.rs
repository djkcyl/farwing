//! Session ownership, per-participant status and owner settings.
//! Native storage and device access stay with the application.
use super::{
    AccessRequest, Authority, ConnectionInfo, Control, EndedConnection, Grants,
    Lease as AccessLease, Participant, Permissions, Registry,
};
use crate::features::file_transfer::host as files;
use crate::features::host::{
    assist, audio, clipboard, forwarding, lock, microphone,
    operations::{power, wol},
    participants, settings,
};
use crate::i18n::t;
use crate::media::{
    capture,
    publish::{ActiveEncoding, EncodingSettings},
};
use crate::session::host::{observer::RemoteAction, peer::upgrade::UpdateNotice};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
mod lease;
mod owner;
mod remote;
mod sessions;
mod status;
use sessions::*;
use status::update_media_summary;
pub use status::{Status, StreamStatus};
#[cfg(test)]
mod tests;

/// These lookups are synchronous and run on the owner thread.
#[derive(Clone, Copy)]
pub struct Hooks {
    pub managed: fn() -> bool,
    pub has_trusted: fn() -> bool,
    pub set_forwarding_mode: fn(forwarding::Mode),
}

struct Ownership<W> {
    access: Authority,
    settings_revision: u64,
    encoding: EncodingSettings,
    clipboard: clipboard::Settings,
    file_transfer: bool,
    annotation_images: bool,
    port_mapping: bool,
    remote_power: bool,
    wol: bool,
    /// How this host's picture passes the server's forwarder.
    forwarding: forwarding::Mode,
    camera: settings::CameraSettings,
    exclude_calls: bool,
    port_revision: u64,
    audio_selection: watch::Sender<audio::Selection>,
    audio_defaults: audio::DefaultDevices,
    audio_quality: crate::media::audio::encoder::Quality,
    audio_inventory: audio::Inventory,
    participants: Registry<LocalParticipant>,
    dirty: bool,
    last_controlled: Option<std::time::Instant>,
    connected_since: Option<std::time::Instant>,
    remote_action: Option<RemoteAction>,
    /// Sessions to end in the resident, one participant each.
    remote_disconnects: std::collections::VecDeque<String>,
    /// Control blocks to apply in the resident.
    remote_blocks: std::collections::VecDeque<(String, bool)>,
    update_notice: Option<Arc<UpdateNotice>>,
    status: Status<W>,
}

impl<W> Ownership<W> {
    fn changed(&mut self) {
        self.settings_revision = self.settings_revision.wrapping_add(1);
        self.dirty = true;
        self.status.saving = true;
        self.status.settings_error = None;
    }

    fn settings(&self) -> settings::HostSettings {
        let selection = self.audio_selection.borrow();
        settings::HostSettings {
            allow_control: self.access.allowed(),
            encoding: self.encoding,
            audio_device: selection.device.clone(),
            audio_apps: selection.apps.clone(),
            audio_defaults: self.audio_defaults,
            audio_quality: self.audio_quality,
            clipboard: self.clipboard,
            file_transfer: self.file_transfer,
            annotation_images: self.annotation_images,
            port_mapping: self.port_mapping,
            remote_power: self.remote_power,
            wol: self.wol,
            max_participants: self.access.max_participants,
            forwarding: self.forwarding,
            camera: self.camera.clone(),
            exclude_calls: self.exclude_calls,
        }
    }
    /// Take stored or observed settings as they are (no session effects).
    fn apply_settings(&mut self, settings: settings::HostSettings, hooks: Hooks) {
        self.access
            .restore(settings.allow_control, settings.max_participants);
        self.encoding = settings.encoding;
        self.audio_selection.send_replace(audio::Selection {
            device: settings.audio_device,
            apps: settings.audio_apps,
        });
        self.audio_defaults = settings.audio_defaults;
        self.audio_quality = settings.audio_quality;
        self.clipboard = settings.clipboard;
        self.file_transfer = settings.file_transfer;
        self.annotation_images = settings.annotation_images;
        self.port_mapping = settings.port_mapping;
        self.remote_power = settings.remote_power;
        self.wol = settings.wol;
        self.forwarding = settings.forwarding;
        (hooks.set_forwarding_mode)(settings.forwarding);
        self.camera = settings.camera;
        self.exclude_calls = settings.exclude_calls;
    }
}

/// What a participant did, for its connection record
/// (`docs/connection-records.md`).
#[derive(Default)]
struct Record {
    /// The controller's visit (empty: nothing is reported).
    visit: String,
    controller_device_id: String,
    /// A connection without the server: what the record needs.
    direct: Option<farwing_protocol::api::DirectRecord>,
    controlled: bool,
    camera: bool,
    /// File transfers in order, by notice ID, and whether each has ended.
    files: Vec<(String, farwing_protocol::api::FileRecord, bool)>,
    more_files: u32,
    ports: Vec<String>,
}

/// Application-owned resources for one participant.
#[derive(Default)]
struct LocalParticipant {
    streams: std::collections::BTreeMap<usize, StreamStatus>,
    update_notice: Option<Arc<UpdateNotice>>,
    record: Record,
}

#[derive(Clone)]
pub struct Handle<W> {
    hooks: Hooks,
    pub wol: wol::Handle,
    pub power: power::Handle,
    pub assistance: assist::Handle,
    desired: watch::Sender<Option<AccessRequest>>,
    port_changed: watch::Sender<u64>,
    ownership: Arc<Mutex<Ownership<W>>>,
    saving: Arc<tokio::sync::Mutex<()>>,
    scope: String,
    guest: bool,
    /// Signalled when an action for the background host is queued.
    remote_actions: Arc<tokio::sync::Notify>,
}

impl<W: Clone + Default> Handle<W> {
    pub fn new(scope: String, guest: bool, assistance: assist::Handle, hooks: Hooks) -> Self {
        Self {
            hooks,
            wol: Default::default(),
            power: Default::default(),
            assistance,
            desired: watch::channel(None).0,
            port_changed: watch::channel(0).0,
            ownership: Arc::new(Mutex::new(Ownership {
                access: Authority::default(),
                settings_revision: 0,
                encoding: Default::default(),
                clipboard: Default::default(),
                file_transfer: true,
                annotation_images: false,
                port_mapping: false,
                remote_power: false,
                wol: false,
                forwarding: Default::default(),
                camera: Default::default(),
                exclude_calls: true,
                port_revision: 0,
                audio_selection: watch::channel(audio::Selection::default()).0,
                audio_defaults: Default::default(),
                audio_quality: Default::default(),
                audio_inventory: Default::default(),
                participants: Default::default(),
                dirty: false,
                last_controlled: None,
                connected_since: None,
                remote_action: None,
                remote_disconnects: Default::default(),
                remote_blocks: Default::default(),
                update_notice: None,
                status: Status::default(),
            })),
            saving: Arc::new(tokio::sync::Mutex::new(())),
            scope,
            guest,
            remote_actions: Default::default(),
        }
    }

    pub fn audio_selection_changes(&self) -> watch::Receiver<audio::Selection> {
        lock(&self.ownership).audio_selection.subscribe()
    }
    pub async fn prepare_update(&self) -> anyhow::Result<()> {
        let notices: Vec<_> = {
            let mut state = lock(&self.ownership);
            state.access.updating = true;
            state
                .participants
                .values()
                .filter(|p| p.connected)
                .filter_map(|p| p.local.update_notice.clone())
                .collect()
        };
        let mut result = Ok(());
        for notice in notices {
            if let Err(error) = notice.send().await {
                result = Err(error);
            }
        }
        if let Err(error) = result {
            // PrepareUpdate closes admission, not a remote-consent gate. A
            // controller that cannot acknowledge must not veto a local update.
            // Pause/deployment still owns and verifies actual process exit.
            tracing::warn!(error=%format!("{error:#}"), "update notification unavailable; continuing local shutdown");
        }
        Ok(())
    }
    pub fn cancel_update(&self) {
        lock(&self.ownership).access.updating = false;
    }
    pub fn active(&self) -> bool {
        lock(&self.ownership).access.active()
    }
    pub fn retry(&self) {
        if (self.hooks.managed)() {
            lock(&self.ownership).remote_action = Some(RemoteAction::Retry);
            self.remote_actions.notify_one();
            return;
        }
        let mut state = lock(&self.ownership);
        if state.access.request().is_none() {
            return;
        }
        state.access.invalidate();
        finish_session(&mut state);
        state.status.ready = false;
        state.status.error = None;
        state.status.message = t().features.host_enabling.into();
        self.desired.send_replace(state.access.request());
    }
    pub fn retire(&self) {
        {
            let mut state = lock(&self.ownership);
            if !state.access.retire() {
                return;
            }
            finish_session(&mut state);
            state.status.ready = false;
            state.status.message = t().features.host_offline.into();
            self.desired.send_replace(None);
        }
        self.wol.online(false);
        self.power.invalidate();
        self.assistance.unavailable();
    }
    pub fn room_closed(&self) {
        self.assistance.unavailable();
        let mut state = lock(&self.ownership);
        state.access.invalidate();
        finish_session(&mut state);
        state.status.ready = false;
        state.status.message = t().features.host_offline.into();
        self.desired.send_replace(state.access.request());
    }
    pub fn disconnect(&self) {
        let session = lock(&self.ownership)
            .status
            .connection
            .as_ref()
            .map(|c| c.session_id.clone());
        if let Some(session) = session {
            self.disconnect_session(&session);
        }
    }
    pub fn disconnect_session(&self, session: &str) -> bool {
        let managed = (self.hooks.managed)();
        let done = disconnect_session(&mut lock(&self.ownership), session, managed);
        if managed {
            self.remote_actions.notify_one();
        }
        done
    }
    /// Withdraw (`blocked`) or restore `control` for one participant.
    pub fn block_control(&self, session: &str, blocked: bool) -> bool {
        let managed = (self.hooks.managed)();
        let done = block_control(&mut lock(&self.ownership), session, blocked, managed);
        if managed {
            self.remote_actions.notify_one();
        }
        done
    }
    /// Signalled when an action for the background host is queued
    /// ([`Self::take_remote_action`]).
    pub fn remote_actions(&self) -> Arc<tokio::sync::Notify> {
        self.remote_actions.clone()
    }
    /// Why this host's sessions end now: the host leaving (its process
    /// stopping, a Windows session change) comes back by itself; access
    /// turned off doesn't.
    pub fn end_reason(&self) -> &'static str {
        lock(&self.ownership).access.end_reason()
    }
    pub fn requested(&self) -> bool {
        lock(&self.ownership).access.requested()
    }
    pub fn subscribe(&self) -> watch::Receiver<Option<AccessRequest>> {
        self.desired.subscribe()
    }
    pub fn status(&self) -> Status<W> {
        let state = lock(&self.ownership);
        let mut status = state.status.clone();
        if let (Some(connection), Some(since)) = (&mut status.connection, state.connected_since) {
            connection.elapsed_seconds = Some(since.elapsed().as_secs());
        }
        for (connection, participant) in status
            .connections
            .iter_mut()
            .zip(state.participants.values())
        {
            connection.elapsed_seconds =
                participant.connected_since.map(|at| at.elapsed().as_secs());
        }
        status
    }
    pub fn update(&self, ready: bool, connected: bool, message: impl Into<String>) {
        Self::update_locked(&mut lock(&self.ownership), ready, connected, message.into());
    }
    fn update_locked(state: &mut Ownership<W>, ready: bool, connected: bool, message: String) {
        if !state.participants.is_empty() {
            // Participants report their own connection state.
            state.status.ready = ready;
            if !state.status.connected {
                state.status.message = message;
            }
            return;
        }
        if connected && state.status.connection.is_some() && state.connected_since.is_none() {
            state.connected_since = Some(std::time::Instant::now());
        }
        if connected || state.status.connected {
            state.last_controlled = Some(std::time::Instant::now());
        }
        state.status.ready = ready;
        state.status.connected = connected;
        state.status.message = message;
    }
    pub fn lease(&self, request: &AccessRequest) -> Lease<W> {
        Lease {
            handle: self.clone(),
            access: request.lease(),
            stop: None,
            assistance: None,
            grants: Grants::default(),
        }
    }
}

#[derive(Clone)]
pub struct Lease<W> {
    handle: Handle<W>,
    access: AccessLease,
    stop: Option<tokio_util::sync::CancellationToken>,
    assistance: Option<tokio_util::sync::CancellationToken>,
    grants: Grants,
}

/// Unique connection owner. Callback clones only hold the checked lease.
pub struct SessionLease<W: Clone + Default>(Lease<W>);
