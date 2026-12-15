use super::*;

use super::wire::PolicyRequest;

impl StreamControlHandle {
    pub(crate) fn microphone(&self) -> &crate::media::microphone::Microphone {
        &self.endpoints.microphone
    }

    pub(crate) fn microphone_available(&self) -> bool {
        let state = lock(&self.shared);
        state.features.as_ref().is_some_and(|p| {
            p.supports(crate::account::feature_ability::Feature::Host)
        }) && self.endpoints.microphone.configured()
    }

    pub(crate) fn set_microphone_enabled(&self, enabled: bool) -> Result<()> {
        let mut state = lock(&self.shared);
        if enabled {
            ensure_ready(&state)?;
            if !state.features.as_ref().is_some_and(|p| {
                p.supports(crate::account::feature_ability::Feature::Host)
            }) {
                bail!("{}", t().features.stream_microphone_unavailable);
            }
            if !state.viewing_enabled {
                bail!("{}", t().features.stream_viewing_off);
            }
            if !self.endpoints.microphone.configured() {
                bail!("{}", t().features.stream_microphone_not_accepted);
            }
            self.endpoints.microphone.start()?;
        }
        self.request_microphone_locked(&mut state, enabled)
    }

    fn request_microphone_locked(
        &self,
        state: &mut StreamControlState,
        enabled: bool,
    ) -> Result<()> {
        if !state.viewer.handshake.status().session_ready() {
            self.endpoints.microphone.disconnect();
            if enabled {
                bail!("{}", t().features.stream_microphone_channel_not_ready);
            }
            return Ok(());
        }
        // The microphone waits for this request's answer.
        self.endpoints.microphone.request(state.viewer.next_sequence, enabled);
        if let Err(error) = self.send_request(
            state,
            super::wire::SessionBody::MicrophonePolicy(PolicyRequest { enabled }),
            super::requests::Waiting::Microphone,
            std::time::Duration::from_secs(10),
        ) {
            self.endpoints.microphone
                .answered(state.viewer.next_sequence - 1, Err(error.to_string()));
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn disable_microphone_locked(&self, state: &mut StreamControlState) {
        if self.endpoints.microphone.snapshot().enabled
            || (self.endpoints.microphone.needs_cleanup()
                && state.viewer.transport_connected()
                && state.viewer.handshake.status().session_ready())
        {
            if let Err(e) = self.request_microphone_locked(state, false) {
                tracing::debug!(%e,"microphone revoked locally");
            }
        }
    }
}
