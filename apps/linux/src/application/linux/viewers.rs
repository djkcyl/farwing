use super::joins::JoinRequest;
use super::viewer::{LinuxVideo, Playback, ViewerWindow, viewport_builder};
use super::{Event, device_switch};
use crate::account::api::DeviceList;
use crate::account::client::AuthenticatedClient;
use crate::features::remote_upgrade::progress_prompt;
use crate::i18n::t;
use crate::media::ConnectionMediaOptions;
use crate::transport::rtc::NativePeer;
use anyhow::Result;
use egui::{ViewportCommand, ViewportId};
use farwing_client_core::session::controller::{
    connection::VideoInput,
    progress::{ConnectionProgress, ConnectionProgressReporter, ConnectionProgressState},
    viewing::{Presentation, SwitchRequest},
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, mpsc},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Windows {
    windows: HashMap<ViewportId, Arc<Mutex<ViewerWindow>>>,
    switches: HashMap<ViewportId, ViewportId>,
    next: u64,
}

fn window(state: &Mutex<ViewerWindow>) -> MutexGuard<'_, ViewerWindow> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn account_viewport(target: &str) -> ViewportId {
    ViewportId::from_hash_of(("account-viewer", target))
}

struct ViewerOutput {
    state: Arc<Mutex<ViewerWindow>>,
    ctx: egui::Context,
    viewport: ViewportId,
}

impl ViewerOutput {
    fn present(&self, playback: Playback) {
        let mut state = window(&self.state);
        state.playback = Some(playback);
        state.progress = ConnectionProgress::ready("");
        drop(state);
        self.ctx.request_repaint_of(self.viewport);
    }
}

impl Presentation for ViewerOutput {
    type Client = AuthenticatedClient;
    type Display = ();
    type Video = LinuxVideo;

    // Linux opens a second viewport and keeps the original until it presents.
    fn enable_switching(
        &mut self,
        _: Arc<Self::Client>,
        _: String,
        _: tokio::sync::mpsc::Sender<SwitchRequest>,
        _: CancellationToken,
    ) {
    }

    fn switch_failed(&self, message: String) {
        tracing::warn!(%message, "viewer device switch failed");
    }

    async fn replace_room(
        &self,
        alias: &str,
        _: bool,
        progress: ConnectionProgress,
        _: Option<(&str, &str)>,
        reporter: &mut ConnectionProgressReporter,
        _: &CancellationToken,
    ) -> Result<()> {
        {
            let mut state = window(&self.state);
            state.playback = None;
            state.alias = alias.to_owned();
        }
        reporter(progress);
        Ok(())
    }

    fn listening(
        &mut self,
        peer: &Arc<NativePeer>,
        alias: &str,
        error: Option<String>,
    ) -> Result<()> {
        window(&self.state).alias = alias.to_owned();
        self.present(Playback::audio(peer.stream_control_handle(), error));
        Ok(())
    }

    async fn launch_video(
        &self,
        peer: &Arc<NativePeer>,
        input: VideoInput,
        alias: &str,
        _: (),
    ) -> Result<LinuxVideo> {
        window(&self.state).alias = alias.to_owned();
        LinuxVideo::launch(peer, input, self.ctx.clone(), self.viewport).await
    }

    fn playing(&mut self, video: LinuxVideo) -> Result<()> {
        self.present(video.into_playback());
        Ok(())
    }

    fn close_video(&mut self) {
        window(&self.state).playback = None;
    }
}

impl Windows {
    pub(super) fn open(
        &mut self,
        ctx: &egui::Context,
        runtime: &tokio::runtime::Handle,
        client: Option<Arc<AuthenticatedClient>>,
        request: JoinRequest,
        options: ConnectionMediaOptions,
    ) -> ViewportId {
        let viewport = if let Some(target) = request.account_target() {
            account_viewport(target)
        } else {
            self.next += 1;
            ViewportId::from_hash_of(("viewer", self.next))
        };
        if self.windows.get(&viewport).is_some_and(|state| {
            let state = window(state);
            !state.cancel.is_cancelled()
                && !matches!(state.progress.state, ConnectionProgressState::Failed)
        }) {
            ctx.send_viewport_cmd_to(viewport, ViewportCommand::Focus);
            return viewport;
        }
        let cancel = CancellationToken::new();
        let state = Arc::new(Mutex::new(ViewerWindow {
            alias: request.title(),
            cancel: cancel.clone(),
            playback: None,
            progress: ConnectionProgress::working(
                1,
                t().viewer.preparing_connection,
                t().viewer.reading_local_settings,
            ),
        }));
        self.windows.insert(viewport, Arc::clone(&state));
        let ctx = ctx.clone();
        runtime.spawn(async move {
            let mut progress: ConnectionProgressReporter = {
                let ctx = ctx.clone();
                let state = Arc::clone(&state);
                Arc::new(move |progress| {
                    let mut state = window(&state);
                    // Keep one update prompt through the new room's handshake and media startup.
                    if matches!(state.progress.state, ConnectionProgressState::Updating(_))
                        && !matches!(progress.state, ConnectionProgressState::Updating(_))
                    {
                        return;
                    }
                    state.progress = progress;
                    drop(state);
                    ctx.request_repaint_of(viewport);
                })
            };
            let output = ViewerOutput {
                state: Arc::clone(&state),
                ctx: ctx.clone(),
                viewport,
            };
            let result = request.run(client, options, output, &mut progress, &cancel).await;
            if !cancel.is_cancelled() {
                let mut state = window(&state);
                state.playback = None;
                state.progress = match result {
                    Ok(()) => ConnectionProgress::ended(t().session.connection_ended),
                    Err(error) => ConnectionProgress::from_error(&error),
                };
                ctx.request_repaint_of(viewport);
                ctx.request_repaint_of(ViewportId::ROOT);
            }
        });
        viewport
    }

    pub(super) fn contains(&self, viewport: ViewportId) -> bool {
        self.windows.get(&viewport).is_some_and(|state| !window(state).cancel.is_cancelled())
    }

    pub(super) fn switch_when_ready(&mut self, from: ViewportId, to: ViewportId) {
        if from != to {
            self.switches.insert(from, to);
        }
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        devices: Option<&DeviceList>,
        events: &mpsc::Sender<Event>,
        busy: bool,
    ) {
        let parent = ctx.viewport_id();
        self.switches.retain(|from, to| {
            let Some(destination) = self.windows.get(to) else { return false };
            let destination = window(destination);
            if destination.cancel.is_cancelled()
                || matches!(destination.progress.state, ConnectionProgressState::Failed)
            {
                return false;
            }
            if destination.is_presenting() {
                if let Some(source) = self.windows.get(from) {
                    tracing::info!(
                        viewport = ?from,
                        replacement = ?to,
                        reason = "device_switch",
                        "Linux viewer close requested"
                    );
                    window(source).cancel.cancel();
                }
                ctx.send_viewport_cmd_to(*to, ViewportCommand::Focus);
                return false;
            }
            self.windows.get(from).is_some_and(|source| !window(source).cancel.is_cancelled())
        });
        self.windows
            .retain(|_, state| !window(state).cancel.is_cancelled());
        let devices = devices.cloned().map(Arc::new);
        for (&id, state) in &self.windows {
            let title = format!("{}{}", crate::VIEWER_TITLE_PREFIX, window(state).alias);
            let state = Arc::clone(state);
            let devices = devices.clone();
            let events = events.clone();
            ctx.show_viewport_deferred(id, viewport_builder(title), move |ui, _| {
                let mut state = window(&state);
                state.show(ui, parent, |ui| {
                    if let Some(devices) = &devices {
                        device_switch::show(ui, devices, &events, parent, id, busy);
                    }
                });
                if !state.cancel.is_cancelled()
                    && let ConnectionProgressState::Updating(started) = state.progress.state
                {
                    let ctx = ui.ctx();
                    if progress_prompt(ctx, started) {
                        tracing::info!(
                            viewport = ?id,
                            reason = "update_prompt",
                            "Linux viewer close requested"
                        );
                        state.cancel.cancel();
                        ctx.request_repaint_of(parent);
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(200));
                    }
                }
            });
        }
    }

    pub(super) fn close_all(&mut self, reason: &'static str) {
        self.switches.clear();
        for (viewport, state) in self.windows.drain() {
            tracing::info!(?viewport, reason, "Linux viewer close requested");
            window(&state).cancel.cancel();
        }
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        self.close_all("device_center_dropped");
    }
}
