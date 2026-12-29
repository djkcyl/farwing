use super::joins::JoinRequest;
use super::viewer::{LinuxVideo, Playback, ViewerWindow, viewport_builder};
use super::{Event, device_switch};
use crate::account::api::DeviceList;
use crate::account::client::AuthenticatedClient;
use crate::features::remote_upgrade::progress_prompt;
use crate::i18n::t;
use crate::media::ConnectionMediaOptions;
use crate::transport::rtc::NativePeer;
use crate::ui::controls;
use anyhow::Result;
use egui::{ViewportCommand, ViewportId};
use farwing_client_core::session::controller::{
    connection::VideoInput,
    progress::{ConnectionProgress, ConnectionProgressReporter, ConnectionProgressState},
    viewing::{Presentation, SwitchRequest, ViewerTarget},
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, mpsc},
    time::Duration,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Windows {
    windows: HashMap<ViewportId, Arc<Mutex<Window>>>,
    switches: HashMap<ViewportId, ViewportId>,
    owners: tokio::task::JoinSet<()>,
    next: u64,
}

struct Window {
    viewer: ViewerWindow,
    account_view: bool,
    picker: device_switch::Picker,
    target: watch::Receiver<Option<ViewerTarget>>,
}

impl Window {
    fn targets(&self, id: &str) -> bool {
        self.picker.current == id
            || self
                .target
                .borrow()
                .as_ref()
                .is_some_and(|target| target.device_id == id)
    }

    fn active(&self) -> bool {
        !self.viewer.cancel.is_cancelled()
            && !matches!(self.viewer.progress.state, ConnectionProgressState::Failed)
    }
}

fn window(state: &Mutex<Window>) -> MutexGuard<'_, Window> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct ViewerOutput {
    state: Arc<Mutex<Window>>,
    ctx: egui::Context,
    viewport: ViewportId,
}

impl ViewerOutput {
    fn present(&self, playback: Playback) {
        let mut state = window(&self.state);
        if state.viewer.cancel.is_cancelled() {
            return;
        }
        if state.picker.requests.is_none() {
            let id = state.target.borrow().as_ref().map(|t| t.device_id.clone());
            state.picker.current = id.unwrap_or_default();
        }
        state.viewer.playback = Some(playback);
        state.viewer.progress = ConnectionProgress::ready("");
        drop(state);
        self.ctx.request_repaint_of(self.viewport);
        self.ctx.request_repaint_of(ViewportId::ROOT);
    }
}

impl Presentation for ViewerOutput {
    type Client = AuthenticatedClient;
    type Display = ();
    type Video = LinuxVideo;

    fn enable_switching(
        &mut self,
        _: Arc<Self::Client>,
        current: String,
        requests: tokio::sync::mpsc::Sender<SwitchRequest>,
        _: CancellationToken,
    ) {
        let mut state = window(&self.state);
        state.picker.current = current;
        state.picker.requests = Some(requests);
    }

    fn open_switch_window(&self, target: &ViewerTarget) -> bool {
        window(&self.state).picker.open = Some(target.clone());
        self.ctx.request_repaint_of(ViewportId::ROOT);
        true
    }

    fn switch_failed(&self, message: String) {
        let mut state = window(&self.state);
        state.picker.switching = false;
        state.picker.error = Some(message);
        drop(state);
        self.ctx.request_repaint_of(self.viewport);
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
            state.viewer.playback = None;
            state.viewer.alias = alias.to_owned();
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
        window(&self.state).viewer.alias = alias.to_owned();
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
        window(&self.state).viewer.alias = alias.to_owned();
        LinuxVideo::launch(peer, input, self.ctx.clone(), self.viewport).await
    }

    fn playing(&mut self, video: LinuxVideo) -> Result<()> {
        self.present(video.into_playback());
        Ok(())
    }

    fn close_video(&mut self) {
        window(&self.state).viewer.playback = None;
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
        let initial = request.account_target().map(|id| ViewerTarget {
            device_id: id.to_owned(),
            alias: request.title(),
        });
        if let Some(target) = &initial
            && let Some((&viewport, _)) = self.windows.iter().find(|(_, state)| {
                let state = window(state);
                state.account_view && state.active() && state.targets(&target.device_id)
            })
        {
            ctx.send_viewport_cmd_to(viewport, ViewportCommand::Focus);
            return viewport;
        }
        // A reopened device must not inherit the old window's pending switch.
        self.next += 1;
        let viewport = ViewportId::from_hash_of(("viewer", self.next));
        let cancel = CancellationToken::new();
        let account_view = initial.is_some();
        let (target, receiver) = watch::channel(initial);
        let state = Arc::new(Mutex::new(Window {
            account_view,
            viewer: ViewerWindow {
                alias: request.title(),
                cancel: cancel.clone(),
                playback: None,
                progress: ConnectionProgress::working(
                    1,
                    t().viewer.preparing_connection,
                    t().viewer.reading_local_settings,
                ),
            },
            picker: device_switch::Picker::default(),
            target: receiver,
        }));
        self.windows.insert(viewport, Arc::clone(&state));
        let ctx = ctx.clone();
        self.owners.spawn_on(
            async move {
                let mut progress: ConnectionProgressReporter = {
                    let ctx = ctx.clone();
                    let state = Arc::clone(&state);
                    Arc::new(move |progress| {
                        let mut state = window(&state);
                        // Keep one update prompt through the new room's handshake and media startup.
                        if matches!(
                            state.viewer.progress.state,
                            ConnectionProgressState::Updating(_)
                        ) && !matches!(progress.state, ConnectionProgressState::Updating(_))
                        {
                            return;
                        }
                        state.viewer.progress = progress;
                        drop(state);
                        ctx.request_repaint_of(viewport);
                    })
                };
                let output = ViewerOutput {
                    state: Arc::clone(&state),
                    ctx: ctx.clone(),
                    viewport,
                };
                let result = request
                    .run(client, options, output, target, &mut progress, &cancel)
                    .await;
                if !cancel.is_cancelled() {
                    let mut state = window(&state);
                    state.viewer.playback = None;
                    state.viewer.progress = match result {
                        Ok(()) => ConnectionProgress::ended(t().session.connection_ended),
                        Err(error) => ConnectionProgress::from_error(&error),
                    };
                }
                ctx.request_repaint_of(viewport);
                ctx.request_repaint_of(ViewportId::ROOT);
            },
            runtime,
        );
        viewport
    }

    pub(super) fn activity(&self, id: &str) -> Option<(bool, bool)> {
        self.windows.values().find_map(|state| {
            let state = window(state);
            let viewer = &state.viewer;
            if state.targets(id)
                && !matches!(viewer.progress.state, ConnectionProgressState::Failed)
            {
                Some((viewer.is_presenting(), viewer.cancel.is_cancelled()))
            } else {
                None
            }
        })
    }

    fn handoffs(
        &mut self,
        ctx: &egui::Context,
        runtime: &tokio::runtime::Handle,
        client: &Arc<AuthenticatedClient>,
        list: &DeviceList,
        options: ConnectionMediaOptions,
    ) {
        let mut requests = Vec::new();
        for (&id, state) in &self.windows {
            let mut state = window(state);
            if state.active()
                && let Some(target) = state.picker.open.take()
            {
                match farwing_client_core::session::controller::target::resolve(
                    list,
                    &target.alias,
                    Some(&target.device_id),
                    None,
                ) {
                    Ok(device) => requests.push((id, device.clone())),
                    Err(error) => {
                        state.picker.switching = false;
                        state.picker.error = Some(error.to_string());
                        ctx.request_repaint_of(id);
                    }
                }
            }
        }
        for (source, device) in requests {
            let target = self.open(
                ctx,
                runtime,
                Some(client.clone()),
                JoinRequest::account(device),
                options,
            );
            if source != target {
                self.switches.insert(source, target);
            }
        }
    }

    fn finish_handoffs(&mut self, ctx: &egui::Context) {
        self.switches.retain(|from, to| {
            let Some(source) = self.windows.get(from) else {
                return false;
            };
            let mut source = window(source);
            if !source.active() {
                return false;
            }
            let destination = self.windows.get(to).map(|state| window(state));
            let Some(destination) = destination.filter(|state| state.active()) else {
                source.picker.switching = false;
                ctx.request_repaint_of(*from);
                return false;
            };
            if destination.viewer.is_presenting() {
                tracing::info!(
                    viewport = ?from,
                    replacement = ?to,
                    reason = "device_switch",
                    "Linux viewer close requested"
                );
                source.viewer.cancel.cancel();
                source.viewer.playback = None;
                ctx.send_viewport_cmd_to(*to, ViewportCommand::Focus);
                return false;
            }
            true
        });
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        runtime: &tokio::runtime::Handle,
        account: Option<&(Arc<AuthenticatedClient>, Arc<DeviceList>)>,
        events: &mpsc::Sender<Event>,
        generation: u64,
        options: ConnectionMediaOptions,
        refreshing: bool,
    ) {
        let parent = ctx.viewport_id();
        while let Some(result) = self.owners.try_join_next() {
            if let Err(error) = result {
                tracing::warn!(%error, "viewer owner stopped unexpectedly");
            }
        }
        if let Some((client, list)) = account {
            self.handoffs(ctx, runtime, client, list, options);
            self.finish_handoffs(ctx);
        }
        // The owner drops its target sender after closing the room. Keep a
        // closing entry for status, but no longer draw its viewport.
        self.windows.retain(|_, state| {
            let state = window(state);
            !state.viewer.cancel.is_cancelled() || state.target.has_changed().is_ok()
        });
        for (&id, state) in &self.windows {
            let title = {
                let state = window(state);
                if state.viewer.cancel.is_cancelled() {
                    continue;
                }
                format!("{}{}", crate::VIEWER_TITLE_PREFIX, state.viewer.alias)
            };
            let state = Arc::clone(state);
            let devices = account.map(|(_, list)| list.clone());
            let events = events.clone();
            ctx.show_viewport_deferred(id, viewport_builder(title), move |ui, _| {
                let mut state = window(&state);
                let Window { viewer, picker, .. } = &mut *state;
                if let Some(error) = picker.error.take() {
                    controls::notice(
                        ui.ctx(),
                        "device-switch",
                        t().viewer.switch_device_failed,
                        controls::DialogIcon::Error,
                        error,
                    );
                }
                let playing = viewer.playback.is_some();
                viewer.show(ui, parent, |ui| {
                    if playing && let Some(devices) = &devices {
                        let ctx = ui.ctx().clone();
                        device_switch::show(ui, devices, picker, refreshing, || {
                            let _ = events.send(Event::RefreshDevices(generation));
                            ctx.request_repaint_of(parent);
                        });
                    }
                });
                if !viewer.cancel.is_cancelled()
                    && let ConnectionProgressState::Updating(started) = viewer.progress.state
                {
                    let ctx = ui.ctx();
                    if progress_prompt(ctx, started) {
                        tracing::info!(
                            viewport = ?id,
                            reason = "update_prompt",
                            "Linux viewer close requested"
                        );
                        viewer.cancel.cancel();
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
            let mut state = window(&state);
            state.viewer.cancel.cancel();
            state.viewer.playback = None;
        }
    }

    pub(super) async fn shutdown(&mut self) {
        while let Some(result) = self.owners.join_next().await {
            if let Err(error) = result {
                tracing::warn!(%error, "viewer owner stopped unexpectedly");
            }
        }
    }
}

#[tokio::test]
async fn handoff_waits_for_playback_and_only_closes_the_source() {
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::features::stream_control::{NativeEndpoints, StreamControlHandle};
    use crate::media::LocalDisplayInfo;

    let ctx = egui::Context::default();
    let mut windows = Windows::default();
    let [source, destination, other] = [1, 2, 3].map(ViewportId::from_hash_of);
    for id in [source, destination, other] {
        windows.windows.insert(
            id,
            Arc::new(Mutex::new(Window {
                account_view: true,
                viewer: ViewerWindow {
                    alias: String::new(),
                    cancel: CancellationToken::new(),
                    playback: None,
                    progress: ConnectionProgress::ready(""),
                },
                picker: device_switch::Picker::default(),
                target: watch::channel(None).1,
            })),
        );
    }
    let original = windows.windows[&source].clone();
    let replacement = windows.windows[&destination].clone();
    window(&original).picker.switching = true;
    windows.switches.insert(source, destination);

    // Ready is reported before the window has a player.
    windows.finish_handoffs(&ctx);
    assert!(window(&original).active());
    window(&replacement).viewer.progress = ConnectionProgress::failed("cannot connect");
    windows.finish_handoffs(&ctx);
    assert!(window(&original).active());
    assert!(!window(&original).picker.switching);

    let (control, _outgoing, _echo) = StreamControlHandle::new(
        ConnectionMediaOptions::default()
            .resolve(LocalDisplayInfo::FALLBACK)
            .unwrap(),
        PerformanceMonitor::new(""),
        NativeEndpoints::native(),
        crate::protocol::peer::hello(&[]),
    );
    let output = ViewerOutput {
        state: replacement.clone(),
        ctx: ctx.clone(),
        viewport: destination,
    };
    output.present(Playback::audio(control, None));
    windows.finish_handoffs(&ctx);
    assert!(
        window(&original).active(),
        "a failed switch must not be resumed"
    );
    windows.switches.insert(source, destination);
    windows.finish_handoffs(&ctx);
    assert!(window(&original).viewer.cancel.is_cancelled());
    assert!(window(&replacement).active());
    assert!(window(&windows.windows[&other]).active());
}
