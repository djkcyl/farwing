//! The host's displays as the controller sees them (SESSION `Displays`) and
//! per-display mode and scale changes. A request is settled by its answer,
//! which carries the display list it left.
use super::*;
use super::wire::{DisplayOp, DisplayRequest, SessionBody};
use anyhow::Context;
pub(super) use farwing_client_core::features::stream_control::display::DisplayChanges;

/// A refused display request in the interface language, from its reason.
pub(super) fn refusal_text(reason: &str) -> String {
    use super::wire::display_reason as r;
    let text = &t().features;
    match reason {
        r::NOT_ALLOWED => text.stream_display_change_not_allowed,
        r::UPDATING => text.stream_host_updating_settings_locked,
        r::UNSUPPORTED_MODE => text.stream_resolution_needs_super_screen,
        r::NO_FREE_TRACK => text.stream_no_video_track,
        r::LIMIT => text.stream_display_limit,
        r::NOT_REMOVABLE => text.stream_only_farwing_virtual_screens,
        r::EXCLUSIVE => text.stream_unavailable_in_super_screen,
        r::NOT_FOUND => text.stream_display_unavailable,
        r::INVALID => text.stream_invalid_display_size,
        _ => text.stream_display_operation_failed,
    }
    .into()
}

/// Take in the host's display list (a push, or the answer to a request);
/// an older list than the one in effect is dropped.
pub(super) fn apply_displays(state: &mut StreamControlState, list: wire::Displays) {
    let Some(lost_binding) = state.viewer.apply_displays(list) else {
        return;
    };
    if lost_binding {
        state.mouse.pause_layout();
    }
    for screen in &state.viewer.screens {
        tracing::debug!(screen_id = screen.id, name = %screen.name,
            kind = ?screen.display.kind, primary = screen.primary,
            track = screen.video_track_index, width = screen.width, height = screen.height,
            preferred = ?screen.display.preferred, "remote screen mapping");
    }
    state.topology.observe(&state.viewer.screens);
    state.display_changes.observe(&state.viewer.screens);
    super::settings::refresh_active_screen(state);
}

/// The host's displays can be changed in this session: its own kind of
/// device, and the `display` capability in effect.
pub(super) fn supported(state: &StreamControlState) -> bool {
    state.features.as_ref().is_some_and(|p| p.supports(crate::account::feature_ability::Feature::Host))
        && negotiated(state)
        && state
            .viewer.handshake
            .grants()
            .is_some_and(|grants| grants.iter().any(|cap| cap == farwing_protocol::caps::DISPLAY))
}

/// How long a display request may take on the host (adding a display
/// waits for Windows to bring it up).
pub(super) const DISPLAY_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

impl StreamControlHandle {
    pub(crate) fn display_change_pending(&self, screen_id: i32) -> bool {
        lock(&self.shared)
            .display_changes
            .status
            .get(&screen_id)
            .is_some_and(|s| s.pending)
    }

    pub(crate) fn pending_display_resolution(&self, screen_id: i32) -> Option<RemoteDisplayMode> {
        let state = lock(&self.shared);
        state
            .display_changes
            .status
            .get(&screen_id)
            .filter(|s| s.pending)?
            .requested_resolution
    }

    /// Stop waiting locally. An already sent change is not rolled back.
    pub(crate) fn cancel_display_change(&self, screen_id: i32) {
        let mut state = lock(&self.shared);
        if let Some(status) = state
            .display_changes
            .status
            .get_mut(&screen_id)
            .filter(|s| s.pending)
        {
            status.pending = false;
            status.error = false;
            status.message = t().features.stream_display_wait_stopped.into();
        }
    }

    pub fn apply_display_change(
        &self,
        screen_id: i32,
        request: DisplayChangeRequest,
    ) -> Result<()> {
        let mut state = lock(&self.shared);
        ensure_ready(&state)?;
        anyhow::ensure!(
            supported(&state),
            "{}",
            t().features.stream_display_windows_only
        );
        let screen = state
            .viewer.screens
            .iter()
            .find(|s| s.id == screen_id)
            .context(t().features.stream_display_disconnected)?;
        // Tab menus address the clicked screen directly, without
        // selecting it or starting a capture track first.
        anyhow::ensure!(
            screen_id == state.viewer.current_screen_id
                || feature_supported(
                    &state,
                    crate::account::feature_ability::Feature::Host
                ),
            "{}",
            t().features.stream_multi_display_settings_unavailable
        );
        let op = match (request.resolution, request.dpi) {
            (Some(choice), None) => {
                let mode = screen
                    .display
                    .mode_of(choice)
                    .context(t().features.stream_no_initial_resolution)?;
                anyhow::ensure!(
                    screen.display.shows(choice),
                    "{}",
                    t().features.stream_resolution_needs_super_screen
                );
                DisplayOp::SetMode(wire::SetMode {
                    id: screen_id,
                    width: mode.width,
                    height: mode.height,
                })
            }
            (None, Some(dpi)) => {
                anyhow::ensure!(
                    state.peer_supports(crate::protocol::peer::feature::DISPLAY_CONFIG),
                    "{}",
                    t().features.stream_dpi_settings_unavailable
                );
                anyhow::ensure!(
                    screen.display.dpis.contains(&dpi),
                    "{}",
                    t().features.stream_dpi_unsupported
                );
                DisplayOp::SetScale(wire::SetScale {
                    id: screen_id,
                    scale: dpi,
                })
            }
            (None, None) => bail!("{}", t().features.stream_display_nothing_selected),
            (Some(_), Some(_)) => bail!("{}", t().features.stream_resolution_and_dpi_together),
        };
        let requested_resolution = match &op {
            DisplayOp::SetMode(mode) => Some(RemoteDisplayMode {
                width: mode.width,
                height: mode.height,
            }),
            _ => None,
        };
        tracing::info!(screen_id, ?op, "display setting requested");
        self.send_request(
            &mut state,
            SessionBody::Display(DisplayRequest { op: Some(op) }),
            super::requests::Waiting::Display(screen_id),
            DISPLAY_REQUEST_TIMEOUT,
        )?;
        state.display_changes.status.insert(
            screen_id,
            DisplayChangeStatus {
                pending: true,
                message: if requested_resolution.is_some() {
                    t().features.stream_changing_resolution
                } else {
                    t().features.stream_changing_dpi
                }
                .into(),
                error: false,
                requested_resolution,
                requested_resolution_choice: request.resolution,
                requested_dpi: request.dpi,
            },
        );
        Ok(())
    }
}
