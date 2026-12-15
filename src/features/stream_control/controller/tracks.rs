//! Capture activation: `Capture` requests and their answers.
use super::requests::Waiting;
use super::{StreamControlHandle, ViewerControl, feature_supported, lock};
use crate::i18n::t;
use anyhow::{Result, anyhow, bail};

/// How long the host may take to start a capture.
const CAPTURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

impl StreamControlHandle {
    pub(crate) async fn set_video_enabled(&self, enabled: bool) -> Result<()> {
        if !enabled {
            // Control goes back to the host too: another participant may
            // take it while this one only listens.
            let _ = self.suspend_mouse_control();
            self.set_viewing_enabled(false);
        } else {
            self.set_viewing_enabled(true);
        }
        {
            let state = lock(&self.shared);
            anyhow::ensure!(
                state.viewer.handshake.status().session_ready(),
                "{}",
                t().features.stream_media_control_not_ready
            );
        }
        self.capture(None, enabled).await?;
        if enabled {
            self.set_viewing_enabled(true);
        }
        Ok(())
    }
    async fn wait_for_control<T>(&self, ready: impl Fn(&ViewerControl) -> Option<T>) -> T {
        loop {
            let changed = self.protocol_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(value) = ready(&lock(&self.shared).viewer) {
                return value;
            }
            changed.await;
        }
    }

    pub(crate) async fn wait_media_control(&self) -> Result<()> {
        let ready = self.wait_for_control(|viewer| viewer.handshake.status().session_ready().then_some(()));
        tokio::time::timeout(std::time::Duration::from_secs(30), ready)
            .await
            .map_err(|_| anyhow!("{}", t().features.stream_media_control_handshake_timeout))
    }

    pub(crate) async fn wait_initial_screen(&self) -> Result<i32> {
        self.wait_media_control().await?;
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.wait_for_control(ViewerControl::first_screen),
        )
        .await
        .map_err(|_| anyhow!("{}", t().session.error_no_display_list))
    }

    pub async fn set_screen_capture(&self, screen_id: i32, active: bool) -> Result<()> {
        self.capture(Some(screen_id), active).await
    }

    /// Only an audio-mode transition passes None to affect all screens.
    async fn capture(&self, screen: Option<i32>, start: bool) -> Result<()> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        {
            let mut state = lock(&self.shared);
            let request = if let Some(id) = screen {
                if start && id != state.viewer.current_screen_id
                    && !feature_supported(&state, crate::account::feature_ability::Feature::Host)
                {
                    bail!("{}", t().features.stream_multi_screen_unavailable);
                }
                state.viewer.capture(id, start)?
            } else {
                state.viewer.capture_all(start)?
            };
            self.send_prepared(&mut state, request, Waiting::Capture(answer), CAPTURE_TIMEOUT)?;
        }
        answered
            .await
            .map_err(|_| anyhow!("{}", t().features.stream_viewing_connection_closed))?
            .map_err(anyhow::Error::msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::features::stream_control::{ControlEndpoints, wire};
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    use crate::protocol::peer::{self, channel};
    use std::time::Duration;

    #[tokio::test]
    async fn viewing_uses_the_session_channels_without_a_port_tunnel() -> Result<()> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let (control, mut outgoing, _replies) = StreamControlHandle::new(
            profile, PerformanceMonitor::new(""), ControlEndpoints::native(), peer::hello(&[]),
        );
        control.set_viewing_enabled(false);
        control.set_data_channel_open(channel::CONTROL, true);
        control.set_data_channel_open(channel::SESSION, true);
        assert!(control.hello_request(None).is_none());
        control.set_transport_connected(true);
        let request = peer::decode_hello(&control.hello_request(None).unwrap())?.unwrap();
        control.handle_protocol_message(&peer::hello_response(&peer::hello(&[]), request.request_id))?;
        let viewer = async {
            let id = control.wait_initial_screen().await?;
            assert_eq!(id, 7);
            control.set_screen_capture(id, true).await
        };
        let host = async {
            tokio::task::yield_now().await;
            control.handle_protocol_message(&wire::push(wire::SessionBody::Displays(wire::Displays {
                revision: 1,
                active: 7,
                displays: vec![wire::Display { id: 7, width: 1280, height: 720, ..Default::default() }],
            })))?;
            let request = outgoing.recv().await.unwrap();
            let capture = wire::decode(&request.payload)?.unwrap();
            assert!(matches!(capture.body, Some(wire::SessionBody::Capture(wire::CaptureControl {
                screen_id: 7, start: true, ..
            }))));
            control.handle_protocol_message(&wire::answer(capture.request_id, Ok(())))
        };
        tokio::time::timeout(Duration::from_secs(2), async { tokio::try_join!(viewer, host) }).await??;
        Ok(())
    }
}
