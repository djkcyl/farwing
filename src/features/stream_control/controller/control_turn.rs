//! Local control-token requests and refusals.
use super::super::control_turn::{TurnRequest, refusal};
use super::*;

/// Why a take is refused while `holder` (a nickname) controls.
pub(crate) fn held_by(holder: &str) -> String {
    let holder = holder.trim();
    let holder = if holder.is_empty() {
        t().features.stream_another_participant
    } else {
        holder
    };
    (t().features.stream_held_by)(holder)
}

impl StreamControlHandle {
    /// Ask the host for the token or give it back. Without a session the
    /// host has nothing to arbitrate (a new session starts without a holder).
    pub(super) fn request_turn_locked(
        &self,
        state: &mut StreamControlState,
        take: bool,
        automatic: bool,
        ask: bool,
    ) {
        if !state.viewer.handshake.status().session_ready() {
            return;
        }
        // Asking the host's user waits for an answer from a person.
        let timeout = std::time::Duration::from_secs(if ask { 75 } else { 15 });
        match self.send_request(
            state,
            super::wire::SessionBody::ControlTurn(TurnRequest { take, automatic, ask }),
            super::requests::Waiting::Turn { take },
            timeout,
        ) {
            Ok(sequence) => {
                if take {
                    state.turn_request = Some((sequence, automatic, ask));
                }
                tracing::info!(take, automatic, ask, sequence, "control token requested");
            }
            Err(error) => tracing::debug!(%error, "control token request not sent"),
        }
    }

    /// The host answered a take: a refusal turns control off again. An
    /// automatic take (restoring control) is refused without a notice: the
    /// user did not ask for control and turns it on by hand.
    pub(super) fn turn_settled(
        &self,
        state: &mut StreamControlState,
        sequence: i64,
        result: std::result::Result<(), super::requests::Refused>,
    ) {
        let Some((pending, automatic, ask)) = state.turn_request else {
            return;
        };
        if pending != sequence {
            return;
        }
        state.turn_request = None;
        let Err(refused) = result else {
            return;
        };
        tracing::info!(automatic, ask, reason = %refused.reason, "control token refused");
        let notice = (!automatic).then(|| refused.text.clone());
        // Without the grant, the notice offers to ask the host's user.
        let offer = !automatic && !ask && refused.reason == refusal::NOT_ALLOWED.1;
        self.leave_control_locked(state, notice, offer);
    }

    /// A refused take in this device's language.
    pub(super) fn turn_refusal_text(&self, reason: &str) -> String {
        let text = &t().features;
        match reason {
            r if r == refusal::UNAVAILABLE.1 => text.peer_control_not_available.to_owned(),
            r if r == refusal::NOT_ALLOWED.1 => text.peer_no_control_permission.to_owned(),
            r if r == refusal::HELD.1 => held_by(
                &self
                    .participants
                    .controlled_by_other()
                    .map(|m| m.nickname)
                    .unwrap_or_default(),
            ),
            r if r == refusal::SHARED.1 => text.peer_control_not_automatic_shared.to_owned(),
            r if r == refusal::DECLINED.1 => text.peer_control_declined.to_owned(),
            _ => text.stream_control_refused.to_owned(),
        }
    }

    /// `PARTICIPANTS` moved the token away from this participant while it
    /// was controlling (the host owner blocked it, the grant was withdrawn).
    pub(super) fn turn_lost_locked(&self, state: &mut StreamControlState) {
        if state.turn_request.is_some() {
            // Our take is still on its way; the list predates it.
            return;
        }
        self.leave_control_locked(
            state,
            Some(t().features.stream_control_withdrawn.to_owned()),
            false,
        );
    }

    fn leave_control_locked(&self, state: &mut StreamControlState, notice: Option<String>, offer: bool) {
        if state.mouse.mode() == MouseMode::View {
            return;
        }
        tracing::info!(?notice, "keyboard and mouse control turned off by the host");
        state.mouse.disable();
        state.restore_input_pending = false;
        state.cursor_sync_needed = true;
        if let Some(notice) = notice {
            state.notify_remote_with(notice, offer);
        }
        self.refresh_mouse_policy(state);
        self.endpoints.mouse.repaint();
    }

    /// Cinema playout follows the preference, and is always on while this
    /// participant watches the shared viewer stream.
    /// Cinema playout: chosen for this device, or a shared viewing stream.
    pub(crate) fn cinema_playout(&self) -> bool {
        let state = lock(&self.shared);
        self.playout(&state)
    }

    pub(super) fn apply_playout_locked(&self, state: &StreamControlState) {
        self.endpoints.audio.set_cinema(self.playout(state));
    }

    /// `connect --dev-cinema` decides alone (measurements).
    fn playout(&self, state: &StreamControlState) -> bool {
        super::dev_cinema()
            .unwrap_or_else(|| state.device_preferences.cinema || self.participants.shared_view())
    }
}
