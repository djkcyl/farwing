//! What the owner set: permissions and per-feature settings, loaded and saved.
use super::*;

impl<W: Clone + Default> Handle<W> {
    pub fn is_guest(&self) -> bool {
        self.guest
    }

    /// Load once before starting the session. Resident updates use apply_remote.
    pub fn restore(&self, result: anyhow::Result<(settings::HostSettings, assist::Settings)>) {
        match result {
            Ok((settings, assistance)) => {
                let _ = self.assistance.configure(assistance);
                self.set_allowed(settings.allow_control);
                let mut state = lock(&self.ownership);
                // An unavailable encoder choice must remain editable without
                // discarding unrelated saved permissions and device settings.
                state.status.settings_error = settings
                    .encoding
                    .validate()
                    .err()
                    .map(|error| error.to_string());
                state.apply_settings(settings, self.hooks);
                state.dirty = false;
                state.status.saving = false;
            }
            Err(error) => lock(&self.ownership).status.settings_error = Some(error.to_string()),
        }
    }
    pub fn allowed(&self) -> bool {
        lock(&self.ownership).access.allowed()
    }
    /// What the local settings allow, as published to the server. `wol`
    /// (remote boot of this device) is owned by the Wake-on-LAN setup.
    pub fn device_policy(&self) -> crate::account::api::DevicePolicy {
        let state = lock(&self.ownership);
        crate::account::api::DevicePolicy {
            control: state.access.allowed(),
            files: state.file_transfer,
            ports: state.port_mapping,
            power: state.remote_power,
            wol: false,
            // Visitors (access code) or trusted devices may connect through
            // the server (`docs/access-model.md` §2.2).
            assist: self.assistance.settings().enabled || (self.hooks.has_trusted)(),
            max_participants: state.access.max_participants,
            camera: state.camera.allowed,
            listen: state.camera.listen,
        }
    }
    pub fn camera_settings(&self) -> settings::CameraSettings {
        lock(&self.ownership).camera.clone()
    }
    /// Whether others may see the cameras and hear the microphone, which
    /// microphone, and the owner's camera parameters.
    pub fn set_camera_settings(&self, camera: settings::CameraSettings) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.camera != camera {
            state.camera = camera;
            state.changed();
        }
        Ok(())
    }
    pub fn max_participants(&self) -> u32 {
        lock(&self.ownership).access.max_participants
    }
    /// Concurrent participants (1..=16). Connected participants beyond a
    /// lowered limit stay; only new ones are refused.
    pub fn set_max_participants(&self, limit: u32) -> anyhow::Result<()> {
        let limit = limit.clamp(1, farwing_protocol::limits::MAX_PARTICIPANTS);
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.access.max_participants != limit {
            state.access.max_participants = limit;
            state.changed();
        }
        Ok(())
    }
    pub fn forwarding_mode(&self) -> forwarding::Mode {
        lock(&self.ownership).forwarding
    }
    /// How this host's picture passes the server's forwarder; a change
    /// applies to the next forwarding room.
    pub fn set_forwarding_mode(&self, mode: forwarding::Mode) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.forwarding != mode {
            state.forwarding = mode;
            (self.hooks.set_forwarding_mode)(mode);
            state.changed();
        }
        Ok(())
    }
    pub fn audio_selection(&self) -> audio::Selection {
        lock(&self.ownership).audio_selection.borrow().clone()
    }
    pub fn audio_defaults(&self) -> audio::DefaultDevices {
        lock(&self.ownership).audio_defaults
    }
    /// The desktop's sound leaves out this device's calls.
    pub fn exclude_calls(&self) -> bool {
        lock(&self.ownership).exclude_calls
    }
    pub fn set_exclude_calls(&self, on: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.exclude_calls != on {
            state.exclude_calls = on;
            state.changed();
        }
        Ok(())
    }
    pub fn file_transfer_allowed(&self) -> bool {
        lock(&self.ownership).file_transfer
    }
    pub fn set_file_transfer_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.file_transfer != allowed {
            state.file_transfer = allowed;
            state.changed();
        }
        Ok(())
    }
    pub fn wol_allowed(&self) -> bool {
        lock(&self.ownership).wol
    }
    pub fn wol_setup_status(&self, status: W) {
        let mut s = lock(&self.ownership);
        if s.access.active() {
            s.status.wol_setup = status;
        }
    }
    pub fn wol_access<K: wol::setup::Key>(&self, setup: &wol::setup::Handle<K>) -> wol::Access {
        let s = lock(&self.ownership);
        wol::Access::new(&s.access, self.guest, s.wol, setup.enabled())
    }
    pub fn set_wol_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut s = lock(&self.ownership);
        anyhow::ensure!(
            s.access.active() && (!allowed || !self.guest),
            "{}",
            t().features.wol_assistance_not_allowed
        );
        if s.wol != allowed {
            s.wol = allowed;
            s.changed();
            self.wol.change();
        }
        Ok(())
    }
    pub fn wol_status(&self, revision: u64, status: wol::Status) {
        let mut s = lock(&self.ownership);
        if s.access.active() && self.wol.revision() == revision {
            s.status.wol = status;
        }
    }
    pub fn power_allowed(&self) -> bool {
        lock(&self.ownership).remote_power
    }
    pub fn power_permitted(&self) -> bool {
        let state = lock(&self.ownership);
        state.access.power_permitted(self.guest, state.remote_power)
    }
    pub fn set_power_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active() && (!allowed || !self.guest),
            "{}",
            t().features.power_not_allowed_for_account
        );
        if state.remote_power != allowed {
            state.remote_power = allowed;
            state.access.power_executing = false;
            state.status.power_message = None;
            state.changed();
            self.power.invalidate();
        }
        Ok(())
    }
    pub fn begin_power(&self) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.power_permitted(self.guest, state.remote_power),
            "{}",
            t().features.power_permission_revoked
        );
        state.access.power_executing = true;
        state.status.power_message = Some(t().features.power_executing.into());
        Ok(())
    }
    pub fn power_result(&self, result: Result<(), String>) {
        let mut state = lock(&self.ownership);
        // Windows may allow the user to cancel shutdown for unsaved applications.
        // Do not leave remote access permanently disabled after API acceptance.
        state.access.power_executing = false;
        match result {
            Ok(()) => state.status.power_message = Some(t().features.power_accepted.into()),
            Err(error) => {
                state.access.power_executing = false;
                state.status.power_message = Some(error);
            }
        }
    }
    pub fn annotation_images_allowed(&self) -> bool {
        lock(&self.ownership).annotation_images
    }
    pub fn set_annotation_images_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.annotation_images != allowed {
            state.annotation_images = allowed;
            state.changed();
        }
        Ok(())
    }
    pub fn port_mapping_allowed(&self) -> bool {
        lock(&self.ownership).port_mapping
    }
    pub fn set_port_mapping_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.port_mapping != allowed {
            state.port_mapping = allowed;
            state.port_revision = state.port_revision.wrapping_add(1);
            self.port_changed.send_replace(state.port_revision);
            state.changed();
        }
        Ok(())
    }
    pub fn clipboard_settings(&self) -> clipboard::Settings {
        lock(&self.ownership).clipboard
    }
    pub fn set_clipboard_settings(&self, settings: clipboard::Settings) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.clipboard != settings {
            state.clipboard = settings;
            state.changed();
        }
        Ok(())
    }
    pub fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        lock(&self.ownership).audio_quality
    }
    pub fn set_audio_quality(
        &self,
        quality: crate::media::audio::encoder::Quality,
    ) -> anyhow::Result<()> {
        quality.validate()?;
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.audio_quality != quality {
            state.audio_quality = quality;
            state.changed();
        }
        Ok(())
    }
    pub fn set_audio_defaults(&self, selected: audio::DefaultDevices) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.audio_defaults != selected {
            state.audio_defaults = selected;
            state.changed();
        }
        Ok(())
    }
    pub fn set_audio_selection(&self, selected: audio::Selection) -> anyhow::Result<()> {
        if let Some(device) = &selected.device {
            device.validate()?;
        }
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        let changed = *state.audio_selection.borrow() != selected;
        if changed {
            state.audio_selection.send_replace(selected);
            state.changed();
        }
        Ok(())
    }
    pub fn audio_devices(&self) -> audio::Inventory {
        lock(&self.ownership).audio_inventory.clone()
    }
    pub fn request_audio_devices(&self) -> bool {
        let mut state = lock(&self.ownership);
        let list = &mut state.audio_inventory;
        if list.pending
            || list
                .updated
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(2))
        {
            return false;
        }
        list.pending = true;
        true
    }
    pub fn audio_devices_failed(&self) {
        let mut state = lock(&self.ownership);
        state.audio_inventory.pending = false;
        state.audio_inventory.updated = Some(std::time::Instant::now());
        state.audio_inventory.error = Some(t().features.audio_devices_read_failed.into());
    }
    pub async fn refresh_audio_devices(
        &self,
        read: impl FnOnce() -> anyhow::Result<(Vec<audio::Device>, Option<Vec<audio::Application>>)>
        + Send
        + 'static,
    ) {
        let result = tokio::task::spawn_blocking(move || {
            let (mut devices, applications) = read()?;
            devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
            anyhow::Ok((devices, applications))
        })
        .await;
        let mut state = lock(&self.ownership);
        let list = &mut state.audio_inventory;
        list.pending = false;
        list.updated = Some(std::time::Instant::now());
        match result {
            Ok(Ok((devices, applications))) => {
                list.devices = devices;
                list.applications = applications.map(Into::into);
                list.error = None;
            }
            Ok(Err(error)) => {
                list.error = Some((t().features.audio_devices_read_error)(&format!(
                    "{error:#}"
                )))
            }
            Err(_) => list.error = Some(t().features.audio_devices_read_interrupted.into()),
        }
    }
    pub fn encoding_settings(&self) -> EncodingSettings {
        lock(&self.ownership).encoding
    }
    pub fn set_encoding_settings(&self, encoding: EncodingSettings) -> anyhow::Result<()> {
        encoding.validate()?;
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        if state.encoding != encoding {
            state.encoding = encoding;
            state.changed();
        }
        Ok(())
    }
    pub fn set_allowed(&self, allowed: bool) {
        if !allowed {
            self.power.invalidate();
        }

        let mut state = lock(&self.ownership);
        if !state.access.set_allowed(allowed) {
            return;
        }
        self.wol.change();
        state.settings_revision = state.settings_revision.wrapping_add(1);
        state.dirty = true;
        finish_session(&mut state);
        state.status.ready = false;
        state.status.error = None;
        state.status.settings_error = None;
        state.status.saving = true;
        state.status.message = if allowed {
            t().features.host_enabling
        } else {
            t().features.host_disabled
        }
        .into();
        self.desired.send_replace(state.access.request());
    }
    /// Whether the last visitor left since the previous call.
    pub fn take_visit_ended(&self) -> bool {
        lock(&self.ownership).participants.take_visit_ended()
    }
    pub fn set_assistance(&self, settings: assist::Settings) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.access.active(),
            "{}",
            t().features.host_account_session_ended
        );
        let was_on = self.assistance.snapshot().settings.enabled;
        let on = settings.enabled;
        if self.assistance.configure(settings)? {
            if on != was_on {
                use farwing_protocol::api::device_event::{ACCESS_CODE_OFF, ACCESS_CODE_ON};
                crate::account::records::device_event(
                    if on { ACCESS_CODE_ON } else { ACCESS_CODE_OFF },
                    "",
                    "",
                );
            }
            state.changed();
        }
        Ok(())
    }
    /// The owner's settings as they stand.
    pub fn host_settings(&self) -> settings::HostSettings {
        lock(&self.ownership).settings()
    }
    /// Change every setting as the owner did, each with its effects on
    /// running sessions. As before, exclude_calls has its own setter and is
    /// not changed by a bulk settings update.
    pub fn set_host_settings(&self, settings: settings::HostSettings) -> anyhow::Result<()> {
        settings.encoding.validate()?;
        if let Some(device) = &settings.audio_device {
            device.validate()?;
        }
        self.set_encoding_settings(settings.encoding)?;
        self.set_audio_selection(audio::Selection {
            device: settings.audio_device,
            apps: settings.audio_apps,
        })?;
        self.set_audio_defaults(settings.audio_defaults)?;
        self.set_audio_quality(settings.audio_quality)?;
        self.set_clipboard_settings(settings.clipboard)?;
        self.set_file_transfer_allowed(settings.file_transfer)?;
        self.set_annotation_images_allowed(settings.annotation_images)?;
        self.set_port_mapping_allowed(settings.port_mapping)?;
        self.set_power_allowed(settings.remote_power)?;
        self.set_wol_allowed(settings.wol)?;
        self.set_max_participants(settings.max_participants)?;
        self.set_forwarding_mode(settings.forwarding)?;
        self.set_camera_settings(settings.camera)?;
        self.set_allowed(settings.allow_control);
        Ok(())
    }
    pub async fn persist_settings<F: Future<Output = anyhow::Result<()>>>(
        &self,
        save: impl Fn(settings::HostSettings, assist::Settings) -> F,
    ) {
        let _saving = self.saving.lock().await;
        loop {
            let (revision, settings, assistance) = {
                let state = lock(&self.ownership);
                if !state.dirty {
                    return;
                }
                (
                    state.settings_revision,
                    state.settings(),
                    self.assistance.settings(),
                )
            };
            let result = save(settings, assistance).await;
            let mut state = lock(&self.ownership);
            if state.settings_revision != revision {
                continue;
            }
            state.dirty = false;
            state.status.saving = false;
            state.status.settings_error = result.err().map(|e| e.to_string());
            return;
        }
    }
}
