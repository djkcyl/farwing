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
pub fn disable_controller_recovery() {
    RECOVERY_DISABLED.store(true, Ordering::Relaxed);
}

pub fn controller_recovery() -> bool {
    !RECOVERY_DISABLED.load(Ordering::Relaxed)
}

impl farwing_net::rtc::recovery::RecoveryFeedback for StreamControlHandle {
    fn enabled(&self) -> bool {
        controller_recovery() && self.peer_supports(crate::protocol::peer::feature::VIDEO_RECOVERY)
    }

    fn send(
        &self,
        ssrc: u32,
        snapshot: &farwing_net::rtc::recovery::RecoverySnapshot,
        request: Option<u32>,
    ) -> bool {
        self.video_feedback(crate::features::stream_control::wire::VideoFeedback {
            ssrc,
            epoch: u32::from(snapshot.epoch),
            decoded: u32::from(snapshot.decoded),
            ltr: snapshot.held.iter().take(4).map(|id| u32::from(*id)).collect(),
            recover: request.is_some(),
            request: request.unwrap_or_default(),
            rtp_timestamp: None,
        })
    }
}

impl StreamControlHandle {
    pub fn hello_request(&self, color: Option<u32>) -> Option<Vec<u8>> {
        lock(&self.shared).viewer.hello_request(color)
    }

    pub fn profile_update(&self, color: u32) -> Vec<u8> {
        lock(&self.shared).viewer.handshake.request(Some(color))
    }

    pub fn transport_connected(&self) -> bool {
        lock(&self.shared).viewer.transport_connected()
    }

    pub fn set_transport_connected(&self, connected: bool) {
        let mut state = lock(&self.shared);
        state.viewer.set_transport_connected(connected);
        self.apply_input_transport(&mut state);
        drop(state);
        self.protocol_changed.notify_waiters();
    }

    pub fn poll_timeouts(&self) {
        let mut state = lock(&self.shared);
        self.expire_requests(&mut state);
        self.refresh_mouse_policy(&mut state);
    }

    pub fn set_data_channel_open(&self, label: &str, open: bool) {
        if label == peer::channel::SESSION && !open {
            self.disconnect_audio_quality();
        }
        let mut state = lock(&self.shared);
        if !state.viewer.set_channel_open(label, open) {
            return;
        }
        if !open {
            if label == peer::channel::SESSION {
                state.clipboard_files_allowed = false;
            }
            state.restore_input_pending = state.device_preferences.control_enabled
                && state.viewing_enabled
                && !state.annotation.enabled
                && !state.annotation.toggling();
            self.endpoints.microphone.disconnect();
            self.endpoints.clipboard.policy(false, false, false);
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
            state.arm_super_screen_restore();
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

    pub fn set_video_stream(&self, codec: VideoCodec, video_track_index: i32) {
        let mut state = lock(&self.shared);
        tracing::debug!(?codec, video_track_index, "video stream received");
        state.active_video_track_index = video_track_index;
        refresh_active_screen(&mut state);
        self.sync_stream_locked(&mut state);
    }

    pub fn select_viewed_video_track(&self, video_track_index: i32) {
        let mut state = lock(&self.shared);
        state.active_video_track_index = video_track_index;
        refresh_active_screen(&mut state);
    }

    pub fn mark_send_failed(&self, sequence: i64, error: &str) {
        let mut state = lock(&self.shared);
        let id = super::wire::request_id(sequence);
        if let Some(waiting) = state.requests.take(id) {
            let failure = super::requests::Refused::local((t().features.stream_send_failed)(error));
            self.settle(&mut state, id, waiting, Err(failure));
            return;
        }
        fail_cursor_request(&mut state, sequence, error.to_owned());
    }

    pub fn protocol_notifications(&self) -> Arc<Notify> {
        Arc::clone(&self.protocol_changed)
    }

    pub fn set_viewing_enabled(&self, enabled: bool) {
        let mut state = lock(&self.shared);
        if enabled && !state.viewing_enabled {
            state.restore_input_pending = state.device_preferences.control_enabled;
        }
        state.viewing_enabled = enabled;
        if !enabled {
            state.desktop_viewing = false;
            state.topology.status.restore_pending = false;
            state.restore_input_pending = false;
            self.disable_microphone_locked(&mut state);
            self.endpoints.clipboard.suspend();
        }
        if enabled {
            self.sync_stream_locked(&mut state);
        }
    }

    pub fn handshake_status(&self) -> HelloStatus {
        lock(&self.shared).viewer.handshake.status()
    }

    pub fn mark_hello_timeout(&self) {
        let mut state = lock(&self.shared);
        if !state.viewer.handshake.status().connected {
            // Stop retrying only. Without a HELLO response no feature level is
            // negotiated, so no stream-control protocol is selected.
            state.last_error = Some(t().features.stream_handshake_timeout.to_owned());
        }
    }

    /// Handle a peer frame received on the control or session channel.
    pub fn handle_protocol_message(&self, payload: &[u8]) -> Result<()> {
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
                    super::display_settings::apply_displays(self, &mut state, list);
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
                super::display_settings::apply_displays(self, &mut state, list);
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
                if let Some(upgrade) = &state.upgrade {
                    upgrade.host_updating(std::time::Instant::now());
                }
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
        let crate::protocol::host_event::Permissions {
            grants,
            annotation_images,
        } = crate::protocol::host_event::decode_permissions(body)?;
        tracing::info!(?grants, "session capabilities received");
        self.endpoints.files
            .permit(grants.iter().any(|cap| cap == farwing_protocol::caps::FILES));
        let mut state = lock(&self.shared);
        let annotation = grants
            .iter()
            .any(|cap| cap == farwing_protocol::caps::ANNOTATION);
        let images = annotation && annotation_images;
        if state.viewer.handshake.annotation_images && !images {
            state.annotation.forget_pictures();
        }
        state.viewer.handshake.annotation_images = images;
        if state.annotation.enabled && !annotation {
            // The host drops the overlay on revocation. Invalidate queued ink
            // immediately, including any remaining automated strokes.
            state.annotation.disconnect();
        }
        let controlling = state.mouse.mode() != crate::features::remote_input::MouseMode::View;
        if let Some(notice) = state.viewer.handshake.permissions(grants, controlling, |cap| self.endpoints.local.capability_label(cap)) {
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
            profile, PerformanceMonitor::new(""), ControlEndpoints::watching(),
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
