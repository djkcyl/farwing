//! One connection's lease on the host: grants, control, streams, reports.
use super::*;

impl<W: Clone + Default> std::ops::Deref for SessionLease<W> {
    type Target = Lease<W>;
    fn deref(&self) -> &Lease<W> {
        &self.0
    }
}
impl<W: Clone + Default> Drop for SessionLease<W> {
    fn drop(&mut self) {
        self.0.finish();
    }
}
impl<W: Clone + Default> Lease<W> {
    pub async fn prepare_media<B: crate::media::publish::encoder::Provider>(
        &self,
        media: Arc<crate::media::publish::encoder::Cache<B>>,
        screen: capture::Screen,
        gpu_compatibility: bool,
    ) -> anyhow::Result<Arc<crate::media::publish::encoder::Capabilities>>
    where
        W: Send + 'static,
    {
        // A cold encoder probe can outlast the controller's connect deadline.
        // It runs for the host, not this participant, so a controller that
        // gives up and retries finds the result instead of a new probe.
        let host = self.handle.clone();
        let probe = tokio::spawn(async move {
            media
                .prepare(screen, gpu_compatibility, move || host.active())
                .await
        });
        let lease = self.clone();
        tokio::select! {
            result = probe => anyhow::Context::context(result, t().features.host_media_interrupted)?,
            _ = async move {
                while lease.requested() {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            } => anyhow::bail!("{}", t().features.host_media_cancelled),
        }
    }

    pub fn controller(&self, device_id: &str, client_id: &str, public_key: &str) {
        let participant = self.access.participant;
        self.modify(|state| {
            let Some(p) = participant.and_then(|key| state.participants.get_mut(&key)) else {
                return;
            };
            p.connection.device_id = if crate::account::api::validate_device_id(device_id).is_ok() {
                device_id.to_owned()
            } else {
                String::new()
            };
            p.connection.client_id = client_id.to_owned();
            p.connection.public_key = if farwing_protocol::crypto::valid_public_key(public_key) {
                public_key.to_owned()
            } else {
                String::new()
            };
            refresh_connections(state);
        });
    }
    /// Capabilities this host gives an assisting participant.
    pub fn assist_grants(&self) -> Vec<String> {
        self.handle.assistance.settings().grants()
    }
    /// The controller device of this participant, empty when unknown.
    pub fn controller_device(&self) -> String {
        let state = lock(&self.handle.ownership);
        self.access
            .participant
            .and_then(|key| state.participants.get(&key))
            .map(|p| p.connection.device_id.clone())
            .unwrap_or_default()
    }
    /// The participant this lease belongs to.
    pub fn participant(&self) -> Option<u64> {
        self.access.participant
    }
    /// The connection record this participant's summary goes to: the
    /// controller's visit and device; a direct connection's details.
    pub fn set_record(
        &self,
        visit: &str,
        controller_device_id: &str,
        direct: Option<farwing_protocol::api::DirectRecord>,
    ) {
        let participant = self.access.participant;
        self.modify(|state| {
            if let Some(p) = participant.and_then(|key| state.participants.get_mut(&key)) {
                visit.clone_into(&mut p.local.record.visit);
                controller_device_id.clone_into(&mut p.local.record.controller_device_id);
                p.local.record.direct = direct;
            }
        });
    }
    /// The participant used the keyboard and mouse.
    pub fn record_control(&self) {
        let participant = self.access.participant;
        self.modify(|state| {
            if let Some(p) = participant.and_then(|key| state.participants.get_mut(&key)) {
                p.local.record.controlled = true;
            }
        });
    }
    /// The participant watched a camera.
    pub fn record_camera(&self) {
        let participant = self.access.participant;
        self.modify(|state| {
            if let Some(p) = participant.and_then(|key| state.participants.get_mut(&key)) {
                p.local.record.camera = true;
            }
        });
    }
    /// The participant forwarded a port to `target` (`tcp 127.0.0.1:3389`).
    pub fn record_port(&self, target: String) {
        let participant = self.access.participant;
        self.modify(|state| {
            if let Some(p) = participant.and_then(|key| state.participants.get_mut(&key))
                && !p.local.record.ports.contains(&target)
                && p.local.record.ports.len() < farwing_protocol::api::HostReport::MAX_PORTS
            {
                p.local.record.ports.push(target);
            }
        });
    }
    /// How the participant is shown on this host.
    pub fn set_profile(&self, profile: &participants::Profile) {
        let participant = self.access.participant;
        self.modify(|state| {
            if let Some(p) = participant.and_then(|key| state.participants.get_mut(&key)) {
                p.connection.nickname.clone_from(&profile.nickname);
                p.connection.device_name.clone_from(&profile.device_name);
                p.connection.relation.clone_from(&profile.relation);
                refresh_connections(state);
            }
        });
    }
    /// The participant's profile as recorded by [`Self::set_profile`].
    pub fn profile(&self) -> participants::Profile {
        let state = lock(&self.handle.ownership);
        self.access
            .participant
            .and_then(|key| state.participants.get(&key))
            .map(|p| participants::Profile {
                nickname: p.connection.nickname.clone(),
                device_name: p.connection.device_name.clone(),
                relation: p.connection.relation.clone(),
            })
            .unwrap_or_default()
    }
    /// The server session this participant belongs to (for disconnects).
    pub fn bind_session(&self, session_id: &str) {
        let participant = self.access.participant;
        self.modify(|state| {
            if let Some(p) = participant.and_then(|key| state.participants.get_mut(&key)) {
                p.connection.session_id = session_id.to_owned();
                refresh_connections(state);
            }
        });
    }
    pub fn for_assistance(&self) -> Self {
        let mut lease = self.clone();
        lease.assistance = Some(self.handle.assistance.admission());
        lease
    }
    pub fn is_assistance(&self) -> bool {
        self.assistance.is_some()
    }
    pub fn with_grants(&self, grants: Vec<String>) -> Self {
        let mut lease = self.clone();
        lease.grants.bind(&grants);
        lease
    }
    pub fn with_limit(&self, limit: Option<&[String]>) -> Self {
        let mut lease = self.clone();
        lease.grants.set_limit(limit);
        lease
    }
    pub fn control_limited(&self) -> bool {
        self.grants.control_limited()
    }
    pub fn set_grants(&self, grants: Vec<String>) {
        self.grants.replace(&grants);
        participants::touch();
    }
    pub fn annotation_images_allowed(&self) -> bool {
        self.handle.annotation_images_allowed() && self.granted(farwing_protocol::caps::ANNOTATION)
    }
    pub fn grants(&self) -> Vec<String> {
        self.grants.effective(self.control())
    }
    fn control(&self) -> Control {
        let state = lock(&self.handle.ownership);
        self.access
            .participant
            .and_then(|key| state.participants.get(&key))
            .map(|p| p.control)
            .unwrap_or_default()
    }
    pub fn granted(&self, cap: &str) -> bool {
        self.grants.granted(cap, || self.control())
    }
    /// Ask the host's user to let this participant control for this
    /// session only. True once allowed.
    pub async fn ask_control(&self) -> bool {
        let Some(key) = self.access.participant.filter(|_| !self.control_limited()) else {
            return false;
        };
        let profile = self.profile();
        let name = if profile.nickname.trim().is_empty() {
            profile.device_name.clone()
        } else {
            profile.nickname.clone()
        };
        let device_id = {
            let state = lock(&self.handle.ownership);
            state
                .participants
                .get(&key)
                .map(|p| p.connection.device_id.clone())
                .unwrap_or_default()
        };
        let decision = self
            .handle
            .assistance
            .confirm_control(name, device_id)
            .await;
        if !matches!(decision, assist::Decision::Allow | assist::Decision::Trust) {
            return false;
        }
        self.modify(|state| {
            if let Some(p) = state.participants.get_mut(&key) {
                p.control = Control {
                    temporary: true,
                    blocked: false,
                };
                refresh_connections(state);
            }
        });
        participants::touch();
        tracing::info!(
            participant = key,
            "host user allowed control for this session"
        );
        true
    }
    /// Changing the host's displays: `display` together with `control`
    /// (changing them is operating the host).
    pub fn display_allowed(&self) -> bool {
        self.grants.display(|| self.control())
    }
    /// Explicit extra-display requests need [`Self::display_allowed`]. This
    /// is separate from resolution conversion, headless recovery and
    /// releasing a screen.
    pub fn display_expansion_allowed(&self) -> bool {
        self.requested() && self.display_allowed()
    }
    pub fn set_update_notice(&self, notice: Arc<UpdateNotice>) {
        let mut state = lock(&self.handle.ownership);
        if self.current(&state) {
            match self
                .access
                .participant
                .and_then(|key| state.participants.get_mut(&key))
            {
                Some(p) => p.local.update_notice = Some(notice),
                None => state.update_notice = Some(notice),
            }
        }
    }
    pub fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        self.handle.audio_quality()
    }
    pub fn audio_defaults(&self) -> audio::DefaultDevices {
        self.handle.audio_defaults()
    }
    pub fn audio_selection_changes(&self) -> watch::Receiver<audio::Selection> {
        self.handle.audio_selection_changes()
    }
    pub fn with_cancellation(&self, stop: tokio_util::sync::CancellationToken) -> Self {
        let mut lease = self.clone();
        lease.stop = Some(stop);
        lease
    }
    pub fn display_scope(&self) -> &str {
        &self.handle.scope
    }
    pub fn begin_stream(&self, track: usize) -> anyhow::Result<Self> {
        let mut state = lock(&self.handle.ownership);
        anyhow::ensure!(
            self.current(&state),
            "{}",
            t().features.host_permission_expired
        );
        let generations = state
            .participants
            .streams_mut(self.access)
            .ok_or_else(|| anyhow::anyhow!(t().features.host_participant_left))?;
        let mut lease = self.clone();
        lease.access = self.access.begin_stream(generations, track);
        Ok(lease)
    }
    pub fn clear_stream(&self) {
        let mut state = lock(&self.handle.ownership);
        if self.current_owner(&state) {
            if self.primary(&state) {
                state.status.streams.remove(&self.access.track);
                update_media_summary(&mut state.status);
            }
            if let Some(p) = self
                .access
                .participant
                .and_then(|key| state.participants.get_mut(&key))
            {
                p.local.streams.remove(&self.access.track);
            }
            if let Some(generations) = state.participants.streams_mut(self.access) {
                self.access.invalidate_stream(generations);
            }
        }
    }
    /// The first participant owns the single-connection status fields.
    pub(super) fn primary(&self, state: &Ownership<W>) -> bool {
        state.participants.primary_lease(self.access)
    }
    /// Update this stream's status for the participant, and in the
    /// single-connection status when this is the first participant.
    pub(super) fn modify_stream(&self, update: impl Fn(&mut StreamStatus)) {
        let mut state = lock(&self.handle.ownership);
        if !self.current(&state) {
            return;
        }
        if let Some(p) = self
            .access
            .participant
            .and_then(|key| state.participants.get_mut(&key))
        {
            update(p.local.streams.entry(self.access.track).or_default());
        }
        if self.primary(&state) {
            update(state.status.streams.entry(self.access.track).or_default());
            update_media_summary(&mut state.status);
        }
    }
    pub fn video(&self, encoding: Option<ActiveEncoding>) {
        self.modify_stream(|stream| stream.video = encoding);
    }
    fn uncancelled(&self) -> bool {
        self.stop.as_ref().is_none_or(|stop| !stop.is_cancelled())
            && self
                .assistance
                .as_ref()
                .is_none_or(|stop| !stop.is_cancelled())
    }
    pub(super) fn current(&self, state: &Ownership<W>) -> bool {
        self.current_owner(state) && self.uncancelled()
    }
    pub(super) fn current_owner(&self, state: &Ownership<W>) -> bool {
        state.participants.current(&state.access, self.access)
    }
    pub(super) fn modify(&self, update: impl FnOnce(&mut Ownership<W>)) {
        let mut state = lock(&self.handle.ownership);
        if self.current(&state) {
            update(&mut state);
        }
    }
    /// Status fields that describe one session: written by the first participant.
    pub(super) fn modify_primary(&self, update: impl FnOnce(&mut Ownership<W>)) {
        let mut state = lock(&self.handle.ownership);
        if self.current(&state) && self.primary(&state) {
            update(&mut state);
        }
    }
    /// Admit one participant. Other participants keep their sessions.
    pub fn peer_lease(&self) -> anyhow::Result<SessionLease<W>> {
        let mut state = lock(&self.handle.ownership);
        anyhow::ensure!(self.uncancelled(), "{}", t().features.peer_lease_expired);
        let first = state.participants.is_empty();
        let Ownership {
            access: authority,
            participants,
            ..
        } = &mut *state;
        let access = participants.admit(
            authority,
            self.access,
            self.is_assistance(),
            LocalParticipant::default(),
        )?;
        if first {
            state.status.ended_connection = None;
        }
        refresh_connections(&mut state);
        state.status.error = None;
        Ok(SessionLease(Self {
            handle: self.handle.clone(),
            access,
            stop: None,
            assistance: self.assistance.clone(),
            grants: self.grants.clone(),
        }))
    }
    pub fn finish(&self) {
        let mut state = lock(&self.handle.ownership);
        if !self.current_owner(&state) {
            return;
        }
        match self.access.participant {
            Some(key) => {
                if let Some(participant) = state.participants.remove(key) {
                    end_participant(&mut state, participant);
                }
            }
            None => {
                self.access.finish_media(&mut state.access);
                finish_session(&mut state);
                state.status.message = t().features.host_waiting.into();
            }
        }
    }
    /// The encoder and the source a stream of this participant uses now.
    pub fn encoder(
        &self,
        implementation: i32,
        maximum: (u32, u32),
        source: &capture::Source,
        capture: &str,
    ) {
        self.modify_stream(|stream| {
            stream.encoder = Some((implementation, maximum));
            stream.capture = Some(capture.into());
            stream.source = Some(source.clone());
        });
    }
    pub fn requested(&self) -> bool {
        self.current(&lock(&self.handle.ownership))
    }
    pub fn updating(&self) -> bool {
        lock(&self.handle.ownership).access.updating
    }
    pub fn update(&self, ready: bool, connected: bool, message: impl Into<String>) {
        let participant = self.access.participant;
        self.modify(|state| {
            let Some(p) = participant.and_then(|key| state.participants.get_mut(&key)) else {
                Handle::update_locked(state, ready, connected, message.into());
                return;
            };
            if connected || p.connected {
                state.last_controlled = Some(std::time::Instant::now());
            }
            p.set_connected(connected);
            refresh_connections(state);
            state.status.ready = ready;
            state.status.message = if state.status.connected {
                t().features.host_being_accessed.into()
            } else {
                message.into()
            };
        });
    }
    pub fn frame(&self) {
        self.modify(|state| {
            state.status.error = None;
            state.status.message = t().features.host_being_accessed.into();
        });
    }
    pub fn audio_status(&self, audio: audio::Status) {
        self.modify_primary(|state| state.status.audio = audio);
    }
    /// Clipboard sync for this participant. It writes the host clipboard,
    /// so it needs `control` besides `clipboard` (files also `files`); with
    /// several participants only the holder of the control token syncs, so
    /// a viewer neither receives the host clipboard nor overwrites it
    /// (`docs/protocol/v2-design.md` §4.2).
    pub fn clipboard_settings(&self) -> clipboard::Settings {
        self.handle.clipboard_settings().for_participant(
            &self.grants,
            || self.control(),
            true,
            self.access.participant,
        )
    }
    pub fn clipboard_pull(&self) -> clipboard::Settings {
        self.handle.clipboard_settings().for_participant(
            &self.grants,
            || self.control(),
            false,
            self.access.participant,
        )
    }
    pub fn port_changes(&self) -> watch::Receiver<u64> {
        self.handle.port_changed.subscribe()
    }
    fn permissions(&self, state: &Ownership<W>) -> Permissions<'_> {
        Permissions {
            current: self.current(state),
            guest: self.handle.guest,
            grants: &self.grants,
        }
    }
    pub fn port_policy(&self) -> (bool, u64) {
        let state = lock(&self.handle.ownership);
        (
            self.permissions(&state).ports(state.port_mapping),
            state.port_revision,
        )
    }
    pub fn port_status(&self, status: crate::features::port_mapping::host::Status) {
        self.modify_primary(|s| s.status.ports = status);
    }
    pub fn file_access(&self) -> bool {
        let state = lock(&self.handle.ownership);
        self.permissions(&state).files(state.file_transfer)
    }
    /// The participant may see this host's cameras now: granted, and the
    /// owner allows it.
    pub fn camera_access(&self) -> bool {
        let state = lock(&self.handle.ownership);
        self.permissions(&state).camera(state.camera.allowed)
    }
    /// The participant may hear the microphone now (granted, the owner
    /// allows it), and which one.
    pub fn listen_access(&self) -> Option<Option<String>> {
        let state = lock(&self.handle.ownership);
        self.permissions(&state)
            .listen(state.camera.listen)
            .then(|| state.camera.microphone.clone())
    }
    /// The owner's parameters for `camera`, if set.
    pub fn camera_defaults(&self, camera: &str) -> Option<crate::media::camera::Params> {
        lock(&self.handle.ownership)
            .camera
            .defaults
            .get(camera)
            .copied()
    }
    pub fn diagnostics_access(&self) -> bool {
        let state = lock(&self.handle.ownership);
        self.permissions(&state).diagnostics()
    }
    pub fn file_scope(&self) -> String {
        let state = lock(&self.handle.ownership);
        let device = match self
            .access
            .participant
            .and_then(|key| state.participants.get(&key))
        {
            Some(p) => p.connection.device_id.as_str(),
            None => state
                .status
                .connection
                .as_ref()
                .map_or("", |c| c.device_id.as_str()),
        };
        format!("{}:{}", self.handle.scope, device)
    }
    pub fn file_notices(
        &self,
        updates: Vec<crate::features::file_transfer::host::notices::Notice>,
    ) {
        if updates.is_empty() {
            return;
        }
        let mut state = lock(&self.handle.ownership);
        // A transfer's last report can come after its participant left (the
        // session ended as it completed): it still settles the notices shown
        // for the same account, but never resurrects an old account/session.
        let present = self
            .access
            .participant
            .is_none_or(|key| state.participants.get(&key).is_some());
        if present {
            if !self.current_owner(&state) {
                return;
            }
        } else if !self.access.same_permission(&state.access) {
            return;
        }
        if let Some(p) = self
            .access
            .participant
            .and_then(|key| state.participants.get_mut(&key))
        {
            for notice in &updates {
                p.local.record.file(notice);
            }
        }
        let notices = &mut state.status.file_transfers;
        let now = chrono::Utc::now().timestamp();
        notices.retain(|v| v.state == 0 || now.saturating_sub(v.updated) < 120);
        for value in updates {
            if let Some(old) = notices.iter_mut().find(|n| n.id == value.id) {
                *old = value;
            } else if present {
                if notices.len() >= 24 {
                    let index = notices.iter().position(|n| n.state != 0).unwrap_or(0);
                    notices.remove(index);
                }
                notices.push(value);
            }
        }
    }
    pub fn file_status(&self, status: files::Status) {
        self.modify_primary(|s| s.status.files = status);
    }
    pub fn clipboard_status(&self, status: clipboard::Status) {
        self.modify_primary(|s| s.status.clipboard = status);
    }
    /// The aggregate of every participant's microphone (the host mixer).
    pub fn microphone_status(&self, microphone: microphone::Status) {
        self.modify(|state| state.status.microphone = microphone);
    }
    pub fn input_status(&self, backend: Option<&str>, error: Option<String>) {
        self.modify_primary(|state| {
            state.status.input_backend = backend.map(str::to_owned);
            state.status.input_error = error;
        });
    }
    pub fn recovery_failed(&self, error: impl Into<String>) {
        let mut state = lock(&self.handle.ownership);
        if self.access.same_media(&state.access) {
            state.status.error = Some(error.into());
        }
    }
    pub fn fail(&self, error: impl Into<String>) {
        let error = error.into();
        self.modify(|state| {
            tracing::warn!(track = self.access.track, %error, "host media operation failed");
            state.status.error = Some(error);
        });
    }
}
