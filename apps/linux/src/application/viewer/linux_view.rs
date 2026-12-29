use super::{
    Decoder, LinuxDecoder, ScreenStreams, VideoPicture, annotation::AnnotationUi,
    audio_view::AudioView, frames::mutex_lock, hud, key_usage, participants, stream_menu, waiting,
};
use crate::application::viewer_shortcuts::{self, Action, WindowShortcuts};
use crate::features::stream_control::{
    CursorImage, DisplayTopologyAction, MouseMode, RemoteScreen, StreamControlHandle,
};
use crate::i18n::t;
use crate::ui::controls::{ViewerCaptionIcon as Icon, viewer_caption_button as button};
use crate::ui::{branding, controls, theme};
use anyhow::Result;
use egui::{
    Align, Event, Layout, MouseWheelUnit, PointerButton, Rect, RichText, Sense,
    ViewportCommand as WindowCommand, ViewportId, vec2,
};
use farwing_client_core::session::controller::progress::{
    ConnectionProgress, ConnectionProgressState,
};
use farwing_ui::viewer::fullscreen::{FullscreenChrome, Toolbar};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::desktop::viewer::room_notices::RoomNotices;

pub(crate) enum Playback {
    Video(Box<Screens>),
    Audio(AudioView),
}

impl Playback {
    pub(super) fn video(streams: ScreenStreams, picture: VideoPicture) -> Self {
        let mut main = Pane::new(
            streams.control(),
            &picture.decoder.wake.context,
            picture.viewport,
            picture.decoder.screen_id(),
        );
        main.picture = Some(picture);
        Self::Video(Box::new(Screens {
            streams,
            main,
            extras: BTreeMap::new(),
            topology_sequence: None,
        }))
    }

    pub(crate) fn audio(control: StreamControlHandle, error: Option<String>) -> Self {
        Self::Audio(AudioView::new(control, error))
    }
}

pub(crate) struct ViewerWindow {
    pub(crate) alias: String,
    pub(crate) cancel: CancellationToken,
    pub(crate) playback: Option<Playback>,
    pub(crate) progress: ConnectionProgress,
}

impl ViewerWindow {
    pub(crate) fn is_presenting(&self) -> bool {
        match &self.playback {
            Some(Playback::Video(screens)) => screens
                .main
                .picture
                .as_ref()
                .is_some_and(|picture| picture.native_size(screens.streams.control()).is_some()),
            Some(Playback::Audio(_)) => true,
            None => false,
        }
    }

    pub(crate) fn show(
        &mut self,
        root: &mut egui::Ui,
        parent: ViewportId,
        switcher: impl FnOnce(&mut egui::Ui),
    ) {
        if root.input(|i| i.viewport().close_requested()) {
            tracing::info!(
                viewport = ?root.ctx().viewport_id(),
                reason = "os_close_request",
                "Linux viewer close requested"
            );
            self.cancel.cancel();
        }
        if self.cancel.is_cancelled() {
            self.playback = None;
            root.ctx().request_repaint_of(parent);
            return;
        }
        let waiting_for_picture = !self.is_presenting();
        let close = match self.playback.as_mut() {
            Some(Playback::Video(screens)) => screens.show(root, &self.alias, switcher),
            Some(Playback::Audio(audio)) => {
                let close = caption(root, &self.alias, switcher);
                let disconnect = audio.show(root);
                if disconnect {
                    tracing::info!(
                        viewport = ?root.ctx().viewport_id(),
                        reason = "audio_disconnect_button",
                        "Linux viewer close requested"
                    );
                }
                if let Some(compact) = audio.take_layout_change() {
                    let min = if compact {
                        vec2(365.0, 135.0)
                    } else {
                        vec2(460.0, 320.0)
                    };
                    root.ctx()
                        .send_viewport_cmd(WindowCommand::MinInnerSize(min));
                    root.ctx()
                        .send_viewport_cmd(WindowCommand::InnerSize(if compact {
                            min
                        } else {
                            vec2(560.0, 490.0)
                        }));
                }
                close || disconnect
            }
            None => {
                let close = caption(root, &self.alias, switcher);
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().fill(theme::BG))
                    .show(root, |ui| {
                        waiting(ui, &self.progress.title);
                        if !self.progress.detail.is_empty() {
                            let failed =
                                matches!(self.progress.state, ConnectionProgressState::Failed);
                            ui.colored_label(
                                if failed { theme::RED } else { theme::MUTED },
                                &self.progress.detail,
                            );
                        }
                        if let Some(retry) = &self.progress.retry
                            && ui.button(t().viewer.retry_now).clicked()
                        {
                            retry.trigger();
                        }
                    });
                close
            }
        };
        controls::show_notices(root.ctx());
        if waiting_for_picture && self.is_presenting() {
            root.ctx().request_repaint_of(parent);
        }
        if close {
            self.cancel.cancel();
            self.playback = None;
            root.ctx().request_repaint_of(parent);
        }
    }
}

pub(crate) struct Screens {
    streams: ScreenStreams,
    main: Pane,
    extras: BTreeMap<i32, Arc<Mutex<Pane>>>,
    topology_sequence: Option<i64>,
}

impl Screens {
    fn show(
        &mut self,
        root: &mut egui::Ui,
        alias: &str,
        switcher: impl FnOnce(&mut egui::Ui),
    ) -> bool {
        let ctx = root.ctx().clone();
        let snapshot = self.streams.control().snapshot();
        let displays = &snapshot.screens;
        let main_id = ctx.viewport_id();
        self.extras
            .retain(|id, pane| !mutex_lock(pane).closed && displays.iter().any(|s| s.id == *id));
        let topology = snapshot.topology;
        if topology.reported && !topology.dismissed && topology.sequence != self.topology_sequence {
            self.topology_sequence = topology.sequence;
            if let Some(id) = topology
                .selected_screen
                .filter(|id| displays.iter().any(|s| s.id == *id))
            {
                self.extras.remove(&id);
                self.main.select(id, self.streams.control());
            }
        }
        if !displays.iter().any(|s| s.id == self.main.screen)
            && let Some(screen) = displays
                .iter()
                .filter(|s| s.id >= 0)
                .min_by_key(|s| !s.primary)
        {
            self.extras.remove(&screen.id);
            self.main.select(screen.id, self.streams.control());
        }

        // A pane can start loading on a worker as soon as it is shown.
        self.streams.playback.set_visible(
            std::iter::once(self.main.screen)
                .chain(self.extras.keys().copied())
                .collect(),
        );

        let mut action = None;
        let close = self.main.show(root, alias, &self.streams, |ui, selected| {
            switcher(ui);
            if displays.len() <= 1 && !snapshot.topology_support.create_visible {
                return;
            }
            let title = displays
                .iter()
                .find(|s| s.id == selected)
                .map(|s| s.label(displays))
                .unwrap_or_else(|| t().viewer.display.to_owned());
            ui.menu_button(title, |ui| {
                for screen in displays {
                    ui.push_id(screen.id, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(selected == screen.id, screen.label(displays))
                                .clicked()
                            {
                                action = Some((screen.id, false));
                                ui.close();
                            }
                            if selected != screen.id
                                && ui.small_button(t().viewer.open_in_window).clicked()
                            {
                                action = Some((screen.id, true));
                                ui.close();
                            }
                        });
                    });
                }
                if snapshot.topology_support.create_visible {
                    let enabled =
                        snapshot.ready && !topology.pending && snapshot.topology_support.create;
                    let add = ui.add_enabled(
                        enabled,
                        egui::Button::new(t().features.stream_add_virtual_screen),
                    );
                    if let Some(reason) = snapshot.topology_support.create_unavailable {
                        add.clone().on_disabled_hover_text(reason);
                    }
                    if add.clicked() {
                        let (width, height, _) = stream_menu::topology_menu::local_parameters(
                            &ctx,
                            self.streams.control(),
                            local_monitor_size(&ctx),
                        );
                        stream_menu::topology_menu::request(
                            &ctx,
                            self.streams.control(),
                            selected,
                            DisplayTopologyAction::Create { width, height },
                        );
                        ui.close();
                    }
                }
            });
        });
        for (id, pane) in &self.extras {
            let pane = Arc::clone(pane);
            let viewport = mutex_lock(&pane).viewport;
            let streams = self.streams.clone();
            let title = displays
                .iter()
                .find(|screen| screen.id == *id)
                .map(|screen| screen.label(displays))
                .unwrap_or_default();
            ctx.show_viewport_deferred(
                viewport,
                viewport_builder(format!("{alias} — {title}")),
                move |root, _| {
                    let mut pane = mutex_lock(&pane);
                    if !pane.closed
                        && (root.input(|i| i.viewport().close_requested())
                            || pane.show(root, &title, &streams, |_, _| {}))
                    {
                        pane.closed = true;
                        streams.control().mouse().pause_owner(pane.owner());
                        root.ctx().request_repaint_of(main_id);
                    }
                    controls::show_notices(root.ctx());
                },
            );
        }
        if let Some((id, open_window)) = action {
            if let Some(pane) = self.extras.get(&id) {
                ctx.send_viewport_cmd_to(mutex_lock(pane).viewport, WindowCommand::Focus);
            } else if open_window {
                let viewport = ViewportId::from_hash_of((main_id, "display", id));
                self.extras.insert(
                    id,
                    Arc::new(Mutex::new(Pane::new(
                        self.streams.control(),
                        &ctx,
                        viewport,
                        id,
                    ))),
                );
            } else {
                self.main.select(id, self.streams.control());
            }
            ctx.request_repaint();
        }

        close
    }
}

pub(crate) fn viewport_builder(title: String) -> egui::ViewportBuilder {
    egui::ViewportBuilder::default()
        .with_decorations(false)
        .with_title(title)
        .with_icon(branding::icon())
        .with_app_id("farwing")
        .with_inner_size([1000.0, 680.0])
        .with_min_inner_size([520.0, 320.0])
}

fn isolate_remote_keyboard(ctx: &egui::Context, region: Option<Rect>) {
    if let Some(rect) = region
        && ctx.input(|i| i.focused && i.pointer.hover_pos().is_some_and(|p| rect.contains(p)))
    {
        // egui queues navigation before drawing widgets. Leave the key events for Pane::input.
        ctx.memory_mut(|memory| {
            memory.move_focus(egui::FocusDirection::None);
            if let Some(id) = memory.focused() {
                memory.surrender_focus(id);
            }
        });
    }
}

fn caption(root: &mut egui::Ui, title: &str, toolbar: impl FnOnce(&mut egui::Ui)) -> bool {
    egui::Panel::top("viewer-caption")
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(theme::SIDEBAR)
                .inner_margin(theme::WINDOW_TITLE_MARGIN),
        )
        .show(root, |ui| caption_contents(ui, title, toolbar))
        .inner
}

fn caption_contents(ui: &mut egui::Ui, title: &str, toolbar: impl FnOnce(&mut egui::Ui)) -> bool {
    let ctx = ui.ctx().clone();
    let expanded = ctx.input(|i| i.viewport().maximized == Some(true));
    let fullscreen = ctx.input(|i| i.viewport().fullscreen == Some(true));
    let text = t();
    let mut close = false;
    ui.set_height(theme::WINDOW_TITLE_CONTENT_HEIGHT);
    ui.horizontal_centered(|ui| {
        let (rect, _) =
            ui.allocate_exact_size(egui::Vec2::splat(theme::WINDOW_LOGO_SIZE), Sense::hover());
        branding::paint(ui.painter(), rect, branding::Art::App, egui::Color32::WHITE);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            close = button(ui, Icon::Close, false, text.common.disconnect).clicked();
            if button(
                ui,
                if expanded || fullscreen {
                    Icon::Restore
                } else {
                    Icon::Maximize
                },
                false,
                if expanded || fullscreen {
                    text.controls.restore
                } else {
                    text.controls.maximize
                },
            )
            .clicked()
            {
                ctx.send_viewport_cmd(if fullscreen {
                    WindowCommand::Fullscreen(false)
                } else {
                    WindowCommand::Maximized(!expanded)
                });
            }
            if !fullscreen && button(ui, Icon::Minimize, false, text.controls.minimize).clicked() {
                ctx.send_viewport_cmd(WindowCommand::Minimized(true));
            }
            toolbar(ui);
            let (rect, drag) = ui.allocate_exact_size(
                vec2(ui.available_width(), theme::WINDOW_TITLE_CONTENT_HEIGHT),
                Sense::click_and_drag(),
            );
            ui.place(
                rect,
                egui::Label::new(RichText::new(title).strong())
                    .halign(Align::Min)
                    .truncate()
                    .sense(Sense::hover()),
            );
            if !fullscreen && drag.double_clicked() {
                ctx.send_viewport_cmd(WindowCommand::Maximized(!expanded));
            } else if !fullscreen
                && drag.is_pointer_button_down_on()
                && ui.input(|i| i.pointer.primary_pressed())
            {
                ctx.send_viewport_cmd(WindowCommand::StartDrag);
            }
        });
    });
    if close {
        tracing::info!(
            viewport = ?ctx.viewport_id(),
            reason = "title_bar_disconnect_button",
            "Linux viewer close requested"
        );
    }
    close
}

struct NormalWindow {
    ctx: egui::Context,
    viewport: ViewportId,
    size: egui::Vec2,
    maximized: bool,
    fullscreen: bool,
}

impl Drop for NormalWindow {
    fn drop(&mut self) {
        for command in [
            WindowCommand::WindowLevel(egui::WindowLevel::Normal),
            WindowCommand::MinInnerSize(vec2(520.0, 320.0)),
            WindowCommand::InnerSize(self.size),
            WindowCommand::Maximized(self.maximized),
            WindowCommand::Fullscreen(self.fullscreen),
        ] {
            self.ctx.send_viewport_cmd_to(self.viewport, command);
        }
    }
}

struct Pane {
    viewport: ViewportId,
    screen: i32,
    picture: Option<VideoPicture>,
    opening: Option<(
        tokio::task::JoinHandle<()>,
        oneshot::Receiver<Result<Arc<LinuxDecoder>>>,
    )>,
    error: Option<String>,
    closed: bool,
    menu: stream_menu::StreamControlUi,
    fullscreen: FullscreenChrome,
    annotation: AnnotationUi,
    control: StreamControlHandle,
    remote_input_region: Arc<Mutex<Option<egui_winit::RemoteInputRegion>>>,
    annotating: bool,
    presence: participants::Presence,
    room_notices: RoomNotices,
    modifiers: [bool; 3],
    shortcuts: WindowShortcuts,
    mini: Option<NormalWindow>,
    cursor: Option<(Arc<CursorImage>, Option<egui::TextureHandle>)>,
    _repaint: Arc<dyn Fn() + Send + Sync>,
}

impl Pane {
    fn new(
        control: &StreamControlHandle,
        ctx: &egui::Context,
        viewport: ViewportId,
        screen: i32,
    ) -> Self {
        let context = ctx.clone();
        let owner = viewport.0.value();
        Self {
            viewport,
            screen,
            picture: None,
            opening: None,
            error: None,
            closed: false,
            control: control.clone(),
            remote_input_region: egui_winit::remote_input_region(ctx, viewport),
            menu: Default::default(),
            fullscreen: FullscreenChrome::default(),
            annotation: AnnotationUi::new(control.clone(), owner),
            annotating: false,
            presence: participants::Presence::new(control, ctx),
            room_notices: RoomNotices::new(Some(egui::LayerId::background())),
            modifiers: [false; 3],
            shortcuts: WindowShortcuts::default(),
            mini: None,
            cursor: None,
            _repaint: control
                .mouse()
                .subscribe(move || context.request_repaint_of(viewport)),
        }
    }

    fn toggle_mini(&mut self, ctx: &egui::Context) {
        if self.mini.take().is_some() {
            return;
        }
        self.menu.open = false;
        self.annotation.finish();
        self.annotating = false;
        self.control.mouse().pause_owner(self.owner());
        self.modifiers = [false; 3];
        *mutex_lock(&self.remote_input_region) = None;
        let (normal, width) = ctx.input(|input| {
            let viewport = input.viewport();
            let normal = NormalWindow {
                ctx: ctx.clone(),
                viewport: self.viewport,
                size: input.content_rect().size(),
                maximized: viewport.maximized == Some(true),
                fullscreen: viewport.fullscreen == Some(true),
            };
            (
                normal,
                viewport
                    .monitor_size
                    .map_or(400.0, |s| s.x / 4.0)
                    .max(240.0),
            )
        });
        self.mini = Some(normal);
        let (w, h) = self
            .picture
            .as_ref()
            .and_then(|picture| picture.native_size(&self.control))
            .unwrap_or((16, 9));
        ctx.send_viewport_cmd(WindowCommand::Fullscreen(false));
        ctx.send_viewport_cmd(WindowCommand::Maximized(false));
        ctx.send_viewport_cmd(WindowCommand::MinInnerSize(vec2(240.0, 135.0)));
        ctx.send_viewport_cmd(WindowCommand::InnerSize(vec2(
            width,
            width * h as f32 / w as f32,
        )));
        ctx.send_viewport_cmd(WindowCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
    }

    fn show_mini(&mut self, root: &mut egui::Ui) -> bool {
        let ctx = root.ctx().clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(egui::Color32::BLACK))
            .show(root, |ui| {
                if let Some(picture) = &mut self.picture {
                    match picture.paint(ui, &self.control, self.screen) {
                        Ok(Some(_)) => {
                            self.room_notices.show(
                                &ctx,
                                &self.control,
                                &picture.decoder.performance,
                                ui.max_rect(),
                            );
                        }
                        Ok(None) => {}
                        Err(error) => self.error = Some(format!("{error:#}")),
                    }
                }
                if let Some(error) = &self.error {
                    ui.colored_label(theme::RED, error);
                }
                let drag = ui.interact(
                    ui.max_rect(),
                    ui.id().with("mini-drag"),
                    Sense::click_and_drag(),
                );
                if drag.double_clicked() {
                    self.mini = None;
                } else if drag.drag_started() {
                    ctx.send_viewport_cmd(WindowCommand::StartDrag);
                }
            });
        let mut close = false;
        if ctx.input(|i| i.pointer.hover_pos().is_some()) {
            egui::Area::new(egui::Id::new(("mini-controls", self.viewport)))
                .anchor(egui::Align2::RIGHT_TOP, vec2(-8.0, 8.0))
                .order(egui::Order::Foreground)
                .show(&ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if button(ui, Icon::Restore, false, t().viewer.exit_mini_window)
                                .clicked()
                            {
                                self.mini = None;
                            }
                            close = button(ui, Icon::Close, false, t().common.disconnect).clicked();
                        });
                    });
                });
        }
        close
    }

    fn owner(&self) -> u64 {
        self.viewport.0.value()
    }

    fn select(&mut self, screen: i32, control: &StreamControlHandle) {
        if self.screen != screen {
            control.mouse().pause_owner(self.owner());
            self.modifiers = [false; 3];
            self.annotation.finish();
            self.reset_picture();
            self.error = None;
            self.screen = screen;
        }
    }

    fn reset_picture(&mut self) {
        if let Some((task, _)) = self.opening.take() {
            task.abort();
        }
        self.picture = None;
        self.room_notices.reset_picture();
    }

    fn load(
        &mut self,
        ctx: &egui::Context,
        streams: &ScreenStreams,
        screen: Option<&RemoteScreen>,
    ) {
        if let Some((_, result)) = self.opening.as_mut() {
            match result.try_recv() {
                Ok(Ok(decoder)) => {
                    self.picture = Some(VideoPicture::new(decoder, self.viewport));
                    self.opening = None;
                }
                Ok(Err(error)) => {
                    self.error = Some(format!("{error:#}"));
                    self.opening = None;
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.error = Some(t().viewer.screen_load_cancelled.into());
                    self.opening = None;
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        if self.picture.as_ref().is_some_and(|p| {
            screen
                .is_none_or(|s| p.decoder.track != s.video_track_index || p.binding != s.binding())
        }) {
            self.reset_picture();
        }
        if self.picture.is_none()
            && self.opening.is_none()
            && self.error.is_none()
            && screen.is_some()
        {
            self.opening = Some(streams.open(ctx.clone(), self.viewport, self.screen));
        }
    }

    fn show(
        &mut self,
        root: &mut egui::Ui,
        title: &str,
        streams: &ScreenStreams,
        selectors: impl FnOnce(&mut egui::Ui, i32),
    ) -> bool {
        let ctx = root.ctx().clone();
        let control = streams.control();
        let text = t();
        let focused = ctx.input(|i| i.focused);
        let fullscreen = ctx.input(|i| i.viewport().fullscreen == Some(true));
        self.fullscreen.sync(fullscreen);
        let relative_mouse = control.mouse().relative_mode();
        if !self.fullscreen.owns_pointer(&ctx, relative_mouse) {
            let region = *mutex_lock(&self.remote_input_region);
            isolate_remote_keyboard(&ctx, region.map(|r| r.rect));
        }
        let mut toggle_performance = false;
        for action in self.shortcuts.take(&ctx) {
            match action {
                Action::ReleaseMouse => {
                    control.mouse().pause_owner(self.owner());
                    self.modifiers = [false; 3];
                    self.menu.local_error = control
                        .set_mouse_mode(MouseMode::View)
                        .err()
                        .map(|e| format!("{e:#}"));
                }
                Action::MiniWindow => self.toggle_mini(&ctx),
                Action::Fullscreen => {
                    self.mini = None;
                    self.menu.open = false;
                    ctx.send_viewport_cmd(WindowCommand::Fullscreen(!fullscreen));
                }
                Action::Close => {
                    tracing::info!(
                        viewport = ?ctx.viewport_id(),
                        reason = "disconnect_shortcut",
                        "Linux viewer close requested"
                    );
                    return true;
                }
                Action::Performance => toggle_performance = !toggle_performance,
            }
        }
        let screen = streams.screen(self.screen);
        let camera = screen
            .as_ref()
            .is_some_and(|screen| screen.display.is_camera());
        self.load(&ctx, streams, screen.as_ref());
        if self.mini.is_some() {
            return self.show_mini(root);
        }
        if focused && self.picture.is_some() {
            streams.playback.focus(self.screen);
        }
        let state = control.snapshot();
        let preferences = control.device_preferences();
        let toolbar = Toolbar {
            relative_mouse,
            menu_open: self.menu.open,
            pending: state.topology.pending,
            handle_label: text.controls.show_fullscreen_toolbar,
        };
        let size = self
            .picture
            .as_ref()
            .and_then(|picture| picture.native_size(control));
        let mut toggle_mini = false;
        let actions = |ui: &mut egui::Ui| {
            if button(
                ui,
                Icon::Quality,
                self.menu.open,
                text.viewer.quality_and_stream_settings,
            )
            .clicked()
            {
                self.menu.open = !self.menu.open;
            }
            toggle_mini = button(ui, Icon::MiniWindow, false, text.viewer.mini_window).clicked();
            if let Some(size) = size
                && button(ui, Icon::OneToOne, false, text.viewer.one_to_one).clicked()
            {
                let pixels = ctx.pixels_per_point();
                ctx.send_viewport_cmd(WindowCommand::Fullscreen(false));
                ctx.send_viewport_cmd(WindowCommand::Maximized(false));
                ctx.send_viewport_cmd(WindowCommand::InnerSize(vec2(
                    size.0 as f32 / pixels,
                    size.1 as f32 / pixels
                        + theme::WINDOW_TITLE_CONTENT_HEIGHT
                        + 2.0 * f32::from(theme::WINDOW_TITLE_MARGIN.top),
                )));
            }
            if !camera {
                let annotation = control.annotation_snapshot();
                if ui
                    .add_enabled_ui(annotation.supported || annotation.enabled, |ui| {
                        button(
                            ui,
                            Icon::Annotation,
                            self.annotating,
                            text.controls.annotation,
                        )
                    })
                    .inner
                    .clicked()
                {
                    self.annotation.toggle();
                    self.annotating = !self.annotating;
                }
                let active = state.mouse_mode != MouseMode::View;
                let hint = if active {
                    viewer_shortcuts::bound(Action::ReleaseMouse).map_or_else(
                        || Action::ReleaseMouse.label().to_owned(),
                        |key| format!("{} ({key})", Action::ReleaseMouse.label()),
                    )
                } else if control.mouse().keyboard_supported() {
                    text.viewer.control_keyboard_mouse.to_owned()
                } else {
                    text.viewer.control_mouse.to_owned()
                };
                if ui
                    .add_enabled_ui(size.is_some() && !state.mouse_pending, |ui| {
                        button(ui, Icon::Mouse, active, &hint)
                    })
                    .inner
                    .clicked()
                {
                    self.menu.local_error = control
                        .set_mouse_mode(if active {
                            MouseMode::View
                        } else {
                            MouseMode::Local
                        })
                        .err()
                        .map(|e| format!("{e:#}"));
                } else if !active
                    && state.remote_notice.as_ref().is_some_and(|(_, _, ask)| *ask)
                    && ui.small_button(text.viewer.ask_control).clicked()
                {
                    self.menu.local_error = control.ask_control().err().map(|e| format!("{e:#}"));
                }
            }
            let audio = control.audio();
            let mut settings = audio.settings();
            let mute = farwing_ui::controls::audio_output_button(
                ui,
                if settings.muted {
                    text.viewer.unmute
                } else {
                    text.viewer.mute
                },
                farwing_ui::theme::VIEWER_CAPTION_BUTTON,
            );
            if settings.muted {
                let center = mute.rect.center();
                let slash = vec2(8.0, 8.0);
                ui.painter().line_segment(
                    [center - slash, center + slash],
                    egui::Stroke::new(theme::ICON_STROKE, theme::ACCENT),
                );
            }
            if mute.clicked() {
                settings.muted = !settings.muted;
                audio.set_settings(settings);
            }
            let members = control.participants().members();
            if !members.is_empty() {
                let response = controls::viewer_participants_button(
                    ui,
                    members.len(),
                    &participants::button_hint(&members),
                );
                participants::menu(&response, &members, control.forwarded_e2ee());
            }
            selectors(ui, self.screen);
        };
        let close = if fullscreen {
            self.fullscreen
                .show(&ctx, toolbar, || viewer_shortcuts::fullscreen_hint(viewer_shortcuts::bound), |ui| {
                    caption_contents(ui, title, actions)
                })
        } else {
            caption(root, title, actions)
        };
        if toggle_mini {
            self.toggle_mini(&ctx);
            return close;
        }
        let mut options = stream_menu::LocalViewSettings {
            performance_mode: preferences.performance_mode,
            performance_always_visible: preferences.performance_always_visible ^ toggle_performance,
            intercept_shortcuts: preferences.intercept_shortcuts,
            system_command: None,
        };
        let local_size = local_monitor_size(&ctx);
        stream_menu::show_stream_control_window::<crate::application::viewer::stream_options::Options>(
            &ctx,
            control,
            &mut self.menu,
            &mut options,
            self.screen,
            local_size,
            vec2(
                -12.0 - self.fullscreen.menu_inset(&ctx),
                theme::WINDOW_TITLE_CONTENT_HEIGHT + 8.0,
            ),
        );
        if options.intercept_shortcuts != preferences.intercept_shortcuts {
            control.set_intercept_shortcuts(options.intercept_shortcuts);
        }
        control.set_performance_mode(options.performance_mode);
        control.set_performance_always_visible(options.performance_always_visible);
        if let Some(command) = options.system_command {
            self.menu.local_error = control
                .mouse()
                .system_command(self.owner(), command)
                .err()
                .map(|e| format!("{e:#}"));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(egui::Color32::BLACK))
            .show(root, |ui| {
                let mut blocked = true;
                let mut hint_top = ui.max_rect().top();
                let rect = if let Some(picture) = &mut self.picture {
                    blocked = control.display_input_blocked(picture.decoder.track, picture.binding);
                    let rect = picture
                        .paint(ui, control, self.screen)
                        .unwrap_or_else(|error| {
                            self.error = Some(format!("{error:#}"));
                            None
                        });
                    if let Some(rect) = rect {
                        let performance = &picture.decoder.performance;
                        hint_top = self
                            .room_notices
                            .show(&ctx, control, performance, ui.max_rect());
                        if !camera {
                            hud::show_performance_overlay(
                                &ctx,
                                performance,
                                &control.audio(),
                                options.performance_mode,
                                options.performance_always_visible,
                                rect,
                                "linux-performance",
                            );
                        }
                    }
                    rect
                } else if self.error.is_none() {
                    waiting(
                        ui,
                        if state.topology.blocks(self.screen) {
                            &state.topology.message
                        } else {
                            text.session.progress_waiting_picture
                        },
                    );
                    None
                } else {
                    None
                };
                if let Some(error) = &self.error {
                    ui.colored_label(theme::RED, error);
                    if ui.button(text.common.retry).clicked() {
                        self.reset_picture();
                        self.error = None;
                    }
                }
                let overlay = self.menu.open
                    || self.fullscreen.owns_pointer(&ctx, relative_mouse)
                    || stream_menu::topology_menu::owns_input(&ctx)
                    || ctx.any_popup_open()
                    || ctx.memory(|memory| memory.top_modal_layer().is_some());
                if !camera {
                    self.annotation
                        .draw(ui, self.screen, rect, blocked || overlay, focused);
                    self.presence.share(
                        &ctx,
                        control,
                        self.screen,
                        rect,
                        focused && !blocked && !overlay,
                    );
                    if let Some(mut rect) = rect {
                        participants::paint_pointers(&ctx, control, self.screen, rect);
                        rect.min.y = rect.top().max(hint_top);
                        participants::paint_turn_hint(&ctx, control, rect);
                    }
                }
                self.input(
                    ui,
                    control,
                    rect.filter(|_| !camera && !blocked && !overlay && !self.annotating),
                    focused,
                    options.intercept_shortcuts,
                );
            });
        close
    }

    fn input(
        &mut self,
        ui: &egui::Ui,
        control: &StreamControlHandle,
        rect: Option<Rect>,
        focused: bool,
        intercept_shortcuts: bool,
    ) {
        let mouse = control.mouse();
        let owner = self.owner();
        let rect = rect.filter(|_| focused && !ui.ctx().text_edit_focused());
        // Transport recovery temporarily puts the mouse in view-only mode.
        if rect.is_some()
            && mouse.transport_recovering()
            && let Err(error) = control.restore_input_control()
        {
            mouse.fail(error.to_string());
        }
        let rect = rect.filter(|_| mouse.mode() != MouseMode::View);
        *mutex_lock(&self.remote_input_region) = rect.map(|rect| egui_winit::RemoteInputRegion {
            rect,
            intercept_shortcuts: intercept_shortcuts && mouse.keyboard_supported(),
        });
        let Some(rect) = rect else {
            mouse.pause_owner(owner);
            self.modifiers = [false; 3];
            return;
        };
        let (mods, pointer, neutral, events) = ui.input(|i| {
            (
                i.modifiers,
                i.pointer.hover_pos(),
                i.keys_down.is_empty() && !i.pointer.any_down() && i.modifiers.is_none(),
                i.events.clone(),
            )
        });
        if let Some(pos) = pointer.filter(|_| ui.rect_contains_pointer(rect)) {
            self.paint_cursor(ui, control, rect, pos);
        }
        if mouse.waiting_for_neutral() {
            if neutral {
                mouse.confirm_neutral(mouse.activation_generation());
            }
            return;
        }
        let in_picture = pointer.is_some_and(|pos| rect.contains(pos));
        let move_to = |pos: egui::Pos2| {
            let p = (pos - rect.min) / rect.size();
            mouse.absolute(
                owner,
                self.screen,
                f64::from(p.x.clamp(0.0, 0.999_999)),
                f64::from(p.y.clamp(0.0, 0.999_999)),
            );
        };
        let mut sync_modifiers = |mods: egui::Modifiers| {
            for (i, (held, next)) in self
                .modifiers
                .iter_mut()
                .zip([mods.ctrl, mods.shift, mods.alt])
                .enumerate()
            {
                if *held != next && (!next || in_picture) {
                    mouse.key(owner, 0x0007_00e0 + i as u32, next);
                    *held = next;
                }
            }
        };
        for event in events {
            match event {
                Event::ModifiersChanged(modifiers) => sync_modifiers(modifiers),
                Event::PointerMoved(pos) if rect.contains(pos) => move_to(pos),
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } if !pressed || rect.contains(pos) => {
                    if rect.contains(pos) {
                        move_to(pos);
                    }
                    mouse.button(
                        owner,
                        match button {
                            PointerButton::Primary => 1,
                            PointerButton::Secondary => 2,
                            PointerButton::Middle => 16,
                            PointerButton::Extra1 => 32,
                            PointerButton::Extra2 => 64,
                        },
                        pressed,
                    );
                }
                Event::Key {
                    physical_key: Some(key),
                    pressed,
                    modifiers,
                    ..
                } if !pressed || in_picture => {
                    if let Some(usage) = key_usage(key) {
                        sync_modifiers(modifiers);
                        mouse.key(owner, usage, pressed);
                    }
                }
                Event::MouseWheel { unit, delta, .. } if in_picture => {
                    let scale = match unit {
                        MouseWheelUnit::Point => 1.0,
                        MouseWheelUnit::Line => 120.0,
                        MouseWheelUnit::Page => 360.0,
                    };
                    mouse.wheel(
                        owner,
                        (delta.x * scale).round() as i32,
                        (delta.y * scale).round() as i32,
                    );
                }
                _ => {}
            }
        }
        sync_modifiers(mods);
        mouse.heartbeat();
        if !neutral {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
    }

    fn paint_cursor(
        &mut self,
        ui: &egui::Ui,
        control: &StreamControlHandle,
        rect: Rect,
        pos: egui::Pos2,
    ) {
        use egui::CursorIcon;

        let ctx = ui.ctx();
        if control.remote_cursor_hidden() {
            ctx.set_cursor_icon(CursorIcon::None);
            return;
        }
        let Some(cursor) = control.remote_cursor() else {
            return;
        };
        if self
            .cursor
            .as_ref()
            .is_none_or(|(image, _)| !Arc::ptr_eq(image, &cursor.image))
        {
            let texture = load_cursor_texture(ctx, &cursor.image)
                .inspect_err(|error| tracing::warn!(%error, "remote cursor image unavailable"))
                .ok()
                .flatten();
            self.cursor = Some((cursor.image.clone(), texture));
        }
        if let Some((image, Some(texture))) = &self.cursor {
            let pixels = ctx.pixels_per_point();
            let hotspot = vec2(image.hotspot[0] as f32, image.hotspot[1] as f32) / pixels;
            let size = vec2(image.width as f32, image.height as f32) / pixels;
            ctx.set_cursor_icon(CursorIcon::None);
            ui.painter().with_clip_rect(rect).image(
                texture.id(),
                Rect::from_min_size(pos - hotspot, size),
                Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        } else {
            ctx.set_cursor_icon(match cursor.image.system_type {
                32513 => CursorIcon::Text,
                32514 => CursorIcon::Wait,
                32515 => CursorIcon::Crosshair,
                32642 => CursorIcon::ResizeNwSe,
                32643 => CursorIcon::ResizeNeSw,
                32644 => CursorIcon::ResizeHorizontal,
                32645 => CursorIcon::ResizeVertical,
                32646 => CursorIcon::Move,
                32648 => CursorIcon::NotAllowed,
                32649 => CursorIcon::PointingHand,
                32650 => CursorIcon::Progress,
                32651 => CursorIcon::Help,
                _ => CursorIcon::Default,
            });
        }
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        *mutex_lock(&self.remote_input_region) = None;
        self.control.mouse().pause_owner(self.owner());
        self.reset_picture();
    }
}

fn load_cursor_texture(
    ctx: &egui::Context,
    cursor: &CursorImage,
) -> Result<Option<egui::TextureHandle>> {
    if cursor.png.is_empty() {
        return Ok(None);
    }
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(&cursor.png), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(cursor.width);
    limits.max_image_height = Some(cursor.height);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let pixels = reader.decode()?.into_rgba8();
    anyhow::ensure!(
        pixels.dimensions() == (cursor.width, cursor.height),
        "remote cursor dimensions mismatch"
    );
    Ok(Some(ctx.load_texture(
        "remote-cursor",
        egui::ColorImage::from_rgba_unmultiplied(
            [cursor.width as usize, cursor.height as usize],
            pixels.as_raw(),
        ),
        egui::TextureOptions::LINEAR,
    )))
}

fn local_monitor_size(ctx: &egui::Context) -> Option<(u32, u32)> {
    ctx.input(|i| {
        let monitor = i.viewport().monitor_size?;
        let scale = i.viewport().native_pixels_per_point?;
        Some((
            (monitor.x * scale).round() as u32,
            (monitor.y * scale).round() as u32,
        ))
    })
}

#[test]
fn remote_typing_does_not_activate_caption() {
    use egui::{Key, Modifiers, RawInput};

    let ctx = egui::Context::default();
    let frame = |key: Key, remote: bool| {
        let mut input = RawInput::default();
        input
            .events
            .push(Event::PointerMoved(egui::pos2(300.0, 200.0)));
        for pressed in [true, false] {
            input.events.push(Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
        }
        let mut closed = false;
        let mut output = ctx.run_ui(input, |ui| {
            isolate_remote_keyboard(&ctx, remote.then_some(ui.max_rect()));
            closed = caption(ui, "Desktop", |_| {});
            if remote {
                assert!(ui.input(|i| i.key_pressed(key)));
            }
        });
        output.textures_delta.clear();
        closed
    };
    for key in [Key::Space, Key::Enter] {
        assert!(!frame(Key::Tab, true));
        assert!(!frame(key, true));
    }
    assert!(!frame(Key::Tab, false));
    assert!(frame(Key::Enter, false));
    assert!(!frame(Key::Space, true));
}

#[tokio::test]
async fn room_changes_follow_the_pane_across_screen_switches() {
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::features::stream_control::NativeEndpoints;
    use crate::features::stream_control::wire::{self, MediaForward, SessionBody};
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    use crate::protocol::participants::{Participant, Participants, encode_participants};
    use crate::protocol::peer;

    let performance = PerformanceMonitor::new("");
    let (control, _outgoing, _echo) = StreamControlHandle::new(
        ConnectionMediaOptions::default()
            .resolve(LocalDisplayInfo::FALLBACK)
            .unwrap(),
        performance.clone(),
        NativeEndpoints::native(),
        peer::hello(&[]),
    );
    let ctx = egui::Context::default();
    let mut pane = Pane::new(&control, &ctx, ViewportId::ROOT, 1);
    let draw = |pane: &mut Pane| {
        let mut output = ctx.run_ui(Default::default(), |ui| {
            pane.room_notices
                .show(&ctx, &control, &performance, ui.max_rect());
        });
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let mut list = Participants {
        participants: vec![Participant {
            id: 1,
            you: true,
            ..Default::default()
        }],
        controlling: 0,
    };
    let receive = |frame: Vec<u8>| control.handle_protocol_message(&frame).unwrap();
    receive(encode_participants(&list));
    assert!(draw(&mut pane).is_empty());
    list.participants.push(Participant {
        id: 2,
        nickname: "Sam".into(),
        control: true,
        ..Default::default()
    });
    list.controlling = 2;
    receive(encode_participants(&list));
    let viewer = &t().viewer;
    let changes = [
        (viewer.room_joined)("Sam"),
        (viewer.room_control_taken)("Sam"),
    ];
    assert_eq!(draw(&mut pane), changes);
    pane.select(2, &control);
    receive(encode_participants(&list));
    assert_eq!(draw(&mut pane), changes);
    let mut second = Pane::new(&control, &ctx, ViewportId::from_hash_of("other"), 1);
    assert!(draw(&mut second).is_empty());

    list.participants.pop();
    list.controlling = 0;
    receive(encode_participants(&list));
    receive(wire::push(SessionBody::Forward(MediaForward {
        room: "shared".into(),
        mode: "e2ee".into(),
        ..Default::default()
    })));
    let left = (viewer.room_left)("Sam");
    let route = viewer.participants_forwarded_e2ee.to_owned();
    assert_eq!(
        draw(&mut pane),
        [changes[1].clone(), left.clone(), route.clone()]
    );
    assert_eq!(draw(&mut second), [left, route]);
}

#[tokio::test]
async fn focused_picture_resumes_input_after_transport_recovery() {
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::features::remote_input::InputWork;
    use crate::features::stream_control::NativeEndpoints;
    use crate::features::stream_control::wire::{self, Display, Displays, SessionBody};
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    use crate::protocol::{host_event, peer};

    let profile = ConnectionMediaOptions::default()
        .resolve(LocalDisplayInfo::FALLBACK)
        .unwrap();
    let (control, _outgoing, _echo) = StreamControlHandle::new(
        profile,
        PerformanceMonitor::new(""),
        NativeEndpoints::native(),
        peer::hello(&[]),
    );
    control.set_data_channel_open(peer::channel::CONTROL, true);
    control.set_data_channel_open(peer::channel::SESSION, true);
    control.set_transport_connected(true);
    let mouse = control.mouse();
    mouse.set_host_input_allowed(true);
    let receive = |frame: Vec<u8>| control.handle_protocol_message(&frame).unwrap();
    receive(peer::hello_response(&peer::hello(&[]), 1));
    receive(wire::push(SessionBody::Displays(Displays {
        revision: 1,
        active: 1,
        displays: vec![Display {
            id: 1,
            width: 1920,
            height: 1080,
            primary: true,
            ..Default::default()
        }],
    })));
    receive(host_event::encode_permissions(vec![
        farwing_protocol::caps::CONTROL.into(),
    ]));
    control.set_mouse_mode(MouseMode::Local).unwrap();

    let ctx = egui::Context::default();
    let mut pane = Pane::new(&control, &ctx, ViewportId::ROOT, 1);
    let mut frame = |focused, modifiers| {
        let mut input = egui::RawInput::default();
        input.events.push(Event::ModifiersChanged(modifiers));
        let mut output = ctx.run_ui(input, |ui| {
            pane.input(ui, &control, Some(ui.max_rect()), focused, true);
        });
        output.textures_delta.clear();
    };
    frame(true, egui::Modifiers::NONE);
    mouse.pause_for_recovery("input stalled");
    let InputWork::Recovery(recovery) = mouse.next().await else {
        panic!("expected a release pass");
    };
    frame(true, egui::Modifiers::NONE);
    assert_eq!(mouse.mode(), MouseMode::View);
    mouse.finish_transport_recovery(recovery.epoch, Ok(()));
    frame(false, egui::Modifiers::NONE);
    assert_eq!(mouse.mode(), MouseMode::View);
    frame(true, egui::Modifiers::CTRL);
    assert_eq!(mouse.mode(), MouseMode::Local);
    assert!(mouse.waiting_for_neutral());
    frame(true, egui::Modifiers::NONE);
    assert!(!mouse.waiting_for_neutral());
}
