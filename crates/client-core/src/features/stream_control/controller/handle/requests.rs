//! Apply settled SESSION requests to the corresponding local resource.
use super::wire::SessionBody;
use super::{OutgoingControlMessage, StreamControlHandle, StreamControlState};
use crate::i18n::t;
use anyhow::{Result, anyhow};
pub(super) use crate::features::stream_control::controller::requests::{
    Refused, Requests, Waiting,
};
use std::time::Duration;

impl StreamControlHandle {
    /// The host's refusal `reason` of `waiting`, worded here.
    pub(super) fn refusal(&self, waiting: &Waiting, reason: &str) -> Refused {
        let text = match waiting {
            Waiting::Stream { .. } => super::settings::refusal_text(reason),
            Waiting::Microphone => crate::protocol::microphone::failure_message(reason),
            Waiting::Turn { .. } => self.turn_refusal_text(reason),
            Waiting::Camera if reason == super::wire::display_reason::CAMERA_NOT_ALLOWED => {
                crate::i18n::t().camera.not_allowed.to_owned()
            }
            Waiting::Listen => crate::i18n::t().camera.listen_not_allowed.to_owned(),
            _ => super::display_settings::refusal_text(reason),
        };
        Refused {
            reason: reason.to_owned(),
            text,
        }
    }

    /// Send `body` as a request; `waiting` is settled by its answer, or
    /// with an error after `timeout`.
    pub(super) fn send_request(
        &self,
        state: &mut StreamControlState,
        body: SessionBody,
        waiting: Waiting,
        timeout: Duration,
    ) -> Result<i64> {
        let prepared = state.viewer.request(body);
        self.send_prepared(state, prepared, waiting, timeout)
    }

    pub(super) fn send_prepared(
        &self,
        state: &mut StreamControlState,
        (sequence, payload): (i64, Vec<u8>),
        waiting: Waiting,
        timeout: Duration,
    ) -> Result<i64> {
        self.outgoing
            .send(OutgoingControlMessage {
                annotation_generation: None,
                sequence,
                payload,
                completion: None,
            })
            .map_err(|_| anyhow!("{}", t().features.stream_settings_sender_stopped))?;
        state
            .requests
            .insert(super::wire::request_id(sequence), waiting, timeout);
        Ok(sequence)
    }

    /// Settle request `id` with the answer (`Ok`) or why it failed.
    pub(super) fn settle(
        &self,
        state: &mut StreamControlState,
        id: u32,
        waiting: Waiting,
        result: std::result::Result<(), Refused>,
    ) {
        let sequence = i64::from(id);
        let text = || result.clone().map_err(|refused| refused.text);
        match waiting {
            Waiting::Capture(caller) => {
                let _ = caller.send(text());
            }
            Waiting::Display(screen) => state.display_changes.settle(screen, text().err()),
            Waiting::Topology => {
                if state.topology.status.sequence.map(super::wire::request_id) == Some(id) {
                    self.topology_settled(state, text());
                }
            }
            Waiting::Stream {
                settings,
                persist,
                before,
            } => self.stream_settled(state, sequence, settings, persist, before, text()),
            Waiting::Microphone => self.endpoints.microphone.answered(sequence, text()),
            Waiting::Turn { take, .. } => {
                if take {
                    self.turn_settled(state, sequence, result);
                }
            }
            Waiting::Camera => state.cameras.error = text().err(),
            Waiting::Listen => {
                if let Err(error) = text() {
                    state.cameras.listening = false;
                    state.cameras.error = Some(error);
                }
            }
        }
    }

    /// Settle the requests whose deadline passed.
    pub(super) fn expire_requests(&self, state: &mut StreamControlState) {
        for (id, waiting) in state.requests.expired() {
            self.settle(state, id, waiting, Err(Refused::local(t().features.stream_request_timeout)));
        }
    }
}
