//! Channel and protocol handshake state transitions.
use super::input::{fail_cursor_request, smart_mouse_requested};
use super::settings::{apply_stream_state, refresh_active_screen};
use super::wire::SessionBody;
use super::{HelloStatus, StreamControlHandle, lock};
use crate::i18n::t;
use crate::media::VideoCodec;
use crate::protocol::peer::{self, FrameType, feature};
use anyhow::{Result, anyhow};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

static RECOVERY_DISABLED: AtomicBool = AtomicBool::new(false);

/// `dev video --no-recovery`: advertise and request keyframes only.
pub(crate) fn disable_controller_recovery() {
    RECOVERY_DISABLED.store(true, Ordering::Relaxed);
}

pub(crate) fn controller_recovery() -> bool {
    !RECOVERY_DISABLED.load(Ordering::Relaxed)
}

/// The cursor colour setting during a session: a changed colour is sent as
/// another `HELLO` request with the profile (the host applies the profile
/// of any `HELLO`; 0 returns to the colour the host gave).
pub(crate) struct ProfileWatch {
    modified: Option<std::time::SystemTime>,
    color: u32,
}

impl ProfileWatch {
    pub(crate) fn new() -> Self {
        Self {
            modified: crate::media::preferences::modified(),
            color: crate::media::preferences::load()
                .map(|options| options.pointer_color & 0x00FF_FFFF)
                .unwrap_or(0),
        }
    }

    pub(crate) fn changed(&mut self) -> Option<u32> {
        let modified = crate::media::preferences::modified();
        if modified == self.modified {
            return None;
        }
        self.modified = modified;
        let color = crate::media::preferences::load().ok()?.pointer_color & 0x00FF_FFFF;
        if color == self.color {
            return None;
        }
        self.color = color;
        Some(color)
    }
}

impl StreamControlHandle {
    pub(crate) fn hello_request(&self, color: Option<u32>) -> Option<Vec<u8>> {
        lock(&self.shared).viewer.hello_request(color)
    }

    pub(crate) fn profile_update(&self, color: u32) -> Vec<u8> {
        lock(&self.shared).viewer.handshake.request(Some(color))
    }

    pub(crate) fn transport_connected(&self) -> bool {
        lock(&self.shared).viewer.transport_connected()
    }

    pub(crate) fn set_transport_connected(&self, connected: bool) {
        let mut state = lock(&self.shared);
        state.viewer.set_transport_connected(connected);
        self.apply_input_transport(&mut state);
        drop(state);
        self.protocol_changed.notify_waiters();
    }

    pub(crate) fn poll_timeouts(&self) {
        let mut state = lock(&self.shared);
        self.expire_requests(&mut state);
        self.refresh_mouse_policy(&mut state);
    }

    pub(crate) fn set_data_channel_open(&self, label: &str, open: bool) {
        if label == peer::channel::SESSION && !open {
            self.disconnect_audio_quality();
        }
        let mut state = lock(&self.shared);
        if !state.viewer.set_channel_open(label, open) {
            return;
        }
        if !open {
            state.restore_input_pending = state.device_preferences.control_enabled
                && state.viewing_enabled
                && !state.annotation.enabled
                && !state.annotation.toggling();
            self.endpoints.microphone.disconnect();
            self.endpoints.clipboard.suspend();
            self.endpoints.files.capabilities(false);
            state.annotation.disconnect();
            for (id, waiting) in state.requests.drain() {
                self.settle(
                    &mut state,
                    id,
                    waiting,
                    Err(super::requests::Refused::local(
                        t().features.stream_display_disconnected_unconfirmed,
                    )),
                );
            }
            state.topology.disconnect();
            state
                .display_changes
                .cancel_all(t().features.stream_display_disconnected_unconfirmed);
            state.cursor_sync_needed = false;
            state.cursor_desired_capture = true;
            state.mouse_restore_point = None;
            state.cursor_capture = true;
            state.mouse.set_ready(false);
            if let Some(sequence) = state.cursor_pending {
                fail_cursor_request(
                    &mut state,
                    sequence,
                    t().features.stream_cursor_disconnected_unconfirmed.into(),
                );
            }
        }
        self.sync_stream_locked(&mut state);
        if open && state.viewer.handshake.status().ready() {
            state.mouse.set_ready(state.viewer.transport_connected());
        }
        drop(state);
        if !open {
            self.cursor.clear();
            self.participants.clear();
        }
        self.protocol_changed.notify_waiters();
    }

    pub(crate) fn set_video_stream(&self, codec: VideoCodec, video_track_index: i32) {
        let mut state = lock(&self.shared);
        tracing::debug!(?codec, video_track_index, "video stream received");
        state.active_video_track_index = video_track_index;
        refresh_active_screen(&mut state);
        self.sync_stream_locked(&mut state);
    }

    pub(crate) fn select_viewed_video_track(&self, video_track_index: i32) {
        let mut state = lock(&self.shared);
        state.active_video_track_index = video_track_index;
        refresh_active_screen(&mut state);
    }

    pub(crate) fn mark_send_failed(&self, sequence: i64, error: &str) {
        let mut state = lock(&self.shared);
        let id = super::wire::request_id(sequence);
        if let Some(waiting) = state.requests.take(id) {
            let failure = super::requests::Refused::local((t().features.stream_send_failed)(error));
            self.settle(&mut state, id, waiting, Err(failure));
            return;
        }
        fail_cursor_request(&mut state, sequence, error.to_owned());
    }

    pub(crate) fn protocol_notifications(&self) -> Arc<Notify> {
        Arc::clone(&self.protocol_changed)
    }

    pub(crate) fn set_viewing_enabled(&self, enabled: bool) {
        let mut state = lock(&self.shared);
        if enabled && !state.viewing_enabled {
            state.restore_input_pending = state.device_preferences.control_enabled;
        }
        state.viewing_enabled = enabled;
        if !enabled {
            state.restore_input_pending = false;
            self.disable_microphone_locked(&mut state);
            self.endpoints.clipboard.suspend();
        }
        if enabled {
            #[cfg(target_os = "linux")]
            self.refresh_mouse_policy(&mut state);
            self.sync_stream_locked(&mut state);
        }
    }

    pub(crate) fn handshake_status(&self) -> HelloStatus {
        lock(&self.shared).viewer.handshake.status()
    }

    pub(crate) fn mark_hello_timeout(&self) {
        let mut state = lock(&self.shared);
        if !state.viewer.handshake.status().connected {
            // Stop retrying only. Without a HELLO response no feature level is
            // negotiated, so no stream-control protocol is selected.
            state.last_error = Some(t().features.stream_handshake_timeout.to_owned());
        }
    }

    /// Handle a peer frame received on the control or session channel.
    pub(crate) fn handle_protocol_message(&self, payload: &[u8]) -> Result<()> {
        let (header, body) = peer::decode(payload)?;
        match header.frame_type() {
            Some(FrameType::Annotation) => return self.handle_annotation(payload).map(drop),
            Some(FrameType::Audio) => return self.handle_audio_quality(payload).map(drop),
            Some(FrameType::Hello) => return self.handle_hello(payload),
            Some(FrameType::Cursor) => return self.handle_cursor(body),
            Some(FrameType::HostEvent) => return self.handle_host_event(body),
            Some(FrameType::Permissions) => return self.handle_permissions(body),
            Some(FrameType::Participants) => {
                let list = crate::protocol::participants::decode_participants(body)?;
                // The host sends this only when the list or the turn changes.
                tracing::info!(
                    participants = list.participants.len(),
                    controlling = list.controlling,
                    "session participants received"
                );
                let held = self.participants.holds_control();
                self.participants.receive_list(list);
                let mut state = lock(&self.shared);
                if held && !self.participants.holds_control() {
                    self.turn_lost_locked(&mut state);
                }
                self.apply_playout_locked(&state);
                #[cfg(target_os = "linux")]
                self.refresh_mouse_policy(&mut state);
                return Ok(());
            }
            Some(FrameType::Session) => {}
            other => {
                tracing::debug!(kind = header.kind, known = ?other.map(FrameType::name), "ignored peer frame on a control channel");
                return Ok(());
            }
        }
        let Some(received) = super::wire::decode(payload)? else {
            return Ok(());
        };
        if let Some(error) = &received.error {
            tracing::warn!(code = %error.code, reason = %error.reason, "host refused a session request");
            let mut state = lock(&self.shared);
            if let Some(waiting) = state.requests.take(received.request_id) {
                let refusal = self.refusal(&waiting, &error.reason);
                self.settle(&mut state, received.request_id, waiting, Err(refusal));
                return Ok(());
            }
            drop(state);
            // A failed reply settles the request exactly like a lost send.
            self.mark_send_failed(received.sequence(), t().features.stream_host_refused_request);
            return Ok(());
        }
        let response = received.response;
        let mut state = lock(&self.shared);
        if response
            && let Some(waiting) = state.requests.take(received.request_id)
        {
            // The answer carries the display list or the stream state the
            // request left, or nothing.
            match received.body {
                Some(SessionBody::Displays(list)) => {
                    super::display_settings::apply_displays(&mut state, list);
                    self.protocol_changed.notify_waiters();
                }
                Some(SessionBody::Stream(stream)) => apply_stream_state(&mut state, stream),
                Some(SessionBody::Cameras(list)) => state.cameras.list = list.cameras,
                _ => {}
            }
            self.settle(&mut state, received.request_id, waiting, Ok(()));
            self.refresh_mouse_policy(&mut state);
            return Ok(());
        }
        let Some(body) = received.body else {
            return Ok(());
        };
        match body {
            SessionBody::Microphone(event) => self.endpoints.microphone.event(event.state),
            SessionBody::Forward(forward) => {
                tracing::info!(room = %forward.room, generation = forward.generation,
                    tracks = forward.tracks.len(), "host forwarding instruction");
                self.forward.send_replace(Some(forward));
            }
            SessionBody::ClipboardFiles(permission) => {
                state.clipboard_files_allowed = permission.enabled;
            }
            SessionBody::Stream(stream) => apply_stream_state(&mut state, stream),
            SessionBody::Displays(list) => {
                super::display_settings::apply_displays(&mut state, list);
                self.protocol_changed.notify_waiters();
            }
            SessionBody::Cameras(list) => state.cameras.list = list.cameras,
            other if response => {
                tracing::debug!(message = other.name(), "unmatched session response")
            }
            other => tracing::debug!(message = other.name(), "ignored session message"),
        }
        self.sync_stream_locked(&mut state);
        self.refresh_mouse_policy(&mut state);
        Ok(())
    }

    /// Host cursor shape (`CURSOR`).
    fn handle_cursor(&self, body: &[u8]) -> Result<()> {
        let was_hidden = self.cursor.hidden();
        let result = match self.cursor.receive(body) {
            Ok(Some(pointers)) => {
                self.participants.receive_pointers(pointers);
                return Ok(());
            }
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        let mut state = lock(&self.shared);
        if was_hidden
            && !self.cursor.hidden()
            && smart_mouse_requested(&state)
            && let Some(cursor) = self.cursor.snapshot()
            && let Some(point) = cursor.sampled_position
        {
            state.mouse_restore_point = Some((cursor.screen_id, point));
        }
        self.refresh_mouse_policy(&mut state);
        drop(state);
        self.endpoints.mouse.repaint();
        result
    }

    /// Host lifecycle event (`HOST_EVENT`).
    fn handle_host_event(&self, body: &[u8]) -> Result<()> {
        use crate::protocol::host_event::kind;
        let event = crate::protocol::host_event::decode(body)?;
        tracing::info!(kind = event.kind, "host event received");
        let mut state = lock(&self.shared);
        match event.kind {
            kind::UPDATING => {
                // The host installs a locally confirmed update and comes back.
                #[cfg(windows)]
                if let Some(upgrade) = &state.remote_upgrade {
                    upgrade.host_updating();
                }
                #[cfg(target_os = "linux")]
                state.remote_upgrade.host_updating();
                state.mouse.disable();
                state.annotation.disconnect();
            }
            kind::SESSION_SWITCH => {
                state.notify_remote(t().features.stream_host_session_switched.into());
            }
            kind::RESTARTING | kind::SLEEPING | kind::SHUTTING_DOWN => {
                state.notify_remote(t().features.stream_host_going_offline.into());
            }
            kind::DISPLAY_CHANGING => {
                let actor: String = event.actor.trim().chars().take(40).collect();
                state.notify_remote(if actor.is_empty() {
                    t().features.stream_host_display_changing.into()
                } else {
                    (t().features.host_display_changed_by)(&actor)
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// Capabilities in effect for this participant (`PERMISSIONS`).
    fn handle_permissions(&self, body: &[u8]) -> Result<()> {
        let grants = crate::protocol::host_event::decode_permissions(body)?;
        tracing::info!(?grants, "session capabilities received");
        self.endpoints.files
            .permit(grants.iter().any(|cap| cap == farwing_protocol::caps::FILES));
        let mut state = lock(&self.shared);
        let controlling = state.mouse.mode() != crate::features::remote_input::MouseMode::View;
        if let Some(notice) = state.viewer.handshake.permissions(grants, controlling, crate::i18n::cap_label) {
            state.notify_remote(notice);
        }
        self.refresh_mouse_policy(&mut state);
        drop(state);
        self.protocol_changed.notify_waiters();
        Ok(())
    }

    /// Peer `HELLO`: record the host's feature levels; answer a request, or
    /// complete the handshake on the response to our own request.
    fn handle_hello(&self, payload: &[u8]) -> Result<()> {
        let Some(received) = peer::decode_hello(payload)? else {
            return Ok(());
        };
        let hello = &received.hello;
        let mut state = lock(&self.shared);
        self.endpoints.files.capabilities(hello.has(feature::FILES));
        if !received.response {
            tracing::debug!(
                features = ?hello.features.keys().collect::<Vec<_>>(),
                peer_version = %hello.client_version,
                "peer HELLO received"
            );
        } else {
            tracing::info!(
                features = hello.features.len(),
                peer_version = %hello.client_version,
                "peer feature negotiation completed"
            );
        }
        let response = state.viewer.receive_hello(received);
        if response.is_none() {
            state.mouse.set_ready(
                state.viewer.transport_connected() && state.viewer.handshake.status().ready(),
            );
            state.last_error = None;
        }
        self.sync_stream_locked(&mut state);
        self.refresh_mouse_policy(&mut state);
        drop(state);
        if let Some(response) = response {
            self.echo_responses
                .send(response)
                .map_err(|_| anyhow!("peer HELLO response sender has stopped"))?;
        } else {
            self.protocol_changed.notify_waiters();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{ControlEndpoints, negotiated};
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};

    #[test]
    fn an_empty_hello_is_known_but_only_the_reply_completes_negotiation() -> Result<()> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let (control, _outgoing, mut replies) = StreamControlHandle::new(
            profile, PerformanceMonitor::new(""), ControlEndpoints::native(),
            peer::hello(&[feature::FILES]),
        );
        control.set_data_channel_open(peer::channel::CONTROL, true);
        control.set_data_channel_open(peer::channel::SESSION, true);
        assert!(lock(&control.shared).viewer.handshake.peer().is_none());

        let empty = peer::hello(&[]);
        control.handle_protocol_message(&peer::framed(FrameType::Hello, 0, 7, &empty))?;
        assert!(lock(&control.shared).viewer.handshake.peer().is_some());
        assert!(!control.handshake_status().connected);
        let reply = peer::decode_hello(&replies.try_recv()?)?.unwrap();
        assert!(reply.response && reply.request_id == 7);
        assert!(reply.hello.has(feature::FILES));

        let host = peer::hello(&[feature::FILES]);
        for label in [peer::channel::SESSION, peer::channel::CONTROL] {
            control.handle_protocol_message(&peer::hello_response(&host, 8))?;
            assert!(control.file_transfer().supported());
            let generation = control.handshake_status().generation;
            control.set_data_channel_open(label, false);
            assert!(!control.handshake_status().connected);
            assert!(!control.file_transfer().supported());
            assert!(lock(&control.shared).viewer.handshake.peer().is_none());
            control.set_data_channel_open(label, true);
            assert_ne!(control.handshake_status().generation, generation);
            control.handle_protocol_message(&peer::hello_response(&empty, 9))?;
            assert!(negotiated(&lock(&control.shared)));
            assert!(!control.peer_supports(feature::FILES));
            assert!(!control.file_transfer().supported());
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::super::{ControlEndpoints, StreamControlHandle};
    use crate::protocol::peer::{self, feature};
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    use crate::protocol::host_event::{self, kind};
    use std::task::{Context, Poll, Waker};

    #[test]
    fn host_update_frame_wakes_linux_viewer() {
        let profile = ConnectionMediaOptions::default()
            .resolve(LocalDisplayInfo::FALLBACK)
            .unwrap();
        let (control, _outgoing, _echo) = StreamControlHandle::new(
            profile, PerformanceMonitor::new(""), ControlEndpoints::native(), peer::hello(&[]),
        );
        let upgrade = control.remote_upgrade();
        let mut announced = std::pin::pin!(upgrade.wait_for_announcement());
        let mut cx = Context::from_waker(Waker::noop());

        control
            .handle_protocol_message(&host_event::encode(kind::RESTARTING, ""))
            .unwrap();
        assert_eq!(announced.as_mut().poll(&mut cx), Poll::Pending);

        control
            .handle_protocol_message(&host_event::encode(kind::UPDATING, ""))
            .unwrap();
        let Poll::Ready(started) = announced.as_mut().poll(&mut cx) else {
            panic!("the Linux viewer did not observe the host update");
        };
        assert_eq!(upgrade.started_at(), Some(started));
    }

    #[test]
    fn clipboard_pull_is_independent_of_the_control_turn() {
        use crate::features::remote_input::MouseMode;
        use crate::features::stream_control::wire::{self, Display, Displays, SessionBody};
        use crate::protocol::participants as members;
        use farwing_protocol::caps::{CLIPBOARD, CONTROL};

        let profile = ConnectionMediaOptions::default()
            .resolve(LocalDisplayInfo::FALLBACK)
            .unwrap();
        let hello = peer::hello(&[feature::CLIPBOARD, feature::CLIPBOARD_FILES]);
        let (handle, _outgoing, _echo) = StreamControlHandle::new(
            profile, PerformanceMonitor::new(""), ControlEndpoints::native(), hello.clone(),
        );
        let receive = |frame: Vec<u8>| handle.handle_protocol_message(&frame).unwrap();
        handle.set_data_channel_open(peer::channel::CONTROL, true);
        handle.set_data_channel_open(peer::channel::SESSION, true);
        handle.set_transport_connected(true);
        handle.mouse().set_host_input_allowed(true);
        receive(peer::hello_response(&hello, 1));
        receive(wire::push(SessionBody::Displays(Displays {
            revision: 1,
            active: 1,
            displays: vec![Display { id: 1, width: 1920, height: 1080, primary: true, ..Default::default() }],
        })));
        handle.set_clipboard_enabled(true).unwrap();
        assert!(!handle.clipboard().snapshot().active);

        receive(host_event::encode_permissions(vec![CLIPBOARD.into()]));
        assert!(handle.clipboard().snapshot().active);
        assert!(!handle.clipboard().snapshot().auto);

        receive(host_event::encode_permissions(vec![CLIPBOARD.into(), CONTROL.into()]));
        handle.set_mouse_mode(MouseMode::Local).unwrap();
        assert!(handle.clipboard().snapshot().auto);

        let mut participants = members::Participants {
            participants: vec![
                members::Participant { id: 1, you: true, control: true, ..Default::default() },
                members::Participant { id: 2, listening: true, ..Default::default() },
            ],
            controlling: 0,
        };
        receive(members::encode_participants(&participants));
        assert!(handle.clipboard().snapshot().active);
        assert!(!handle.clipboard().snapshot().auto);
        participants.controlling = 1;
        receive(members::encode_participants(&participants));
        assert!(handle.clipboard().snapshot().auto);
        participants.controlling = 0;
        receive(members::encode_participants(&participants));
        assert!(handle.clipboard().snapshot().active);
        assert!(!handle.clipboard().snapshot().auto);

        receive(host_event::encode_permissions(vec![CONTROL.into()]));
        assert!(!handle.clipboard().snapshot().active);
    }
}
