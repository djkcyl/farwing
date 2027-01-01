//! Floating chrome for fullscreen and borderless clean-window modes.
//! Never changes video/input geometry; in clean mode it draws zero pixels
//! until the pointer hovers the invisible top-center trigger strip.
use super::chrome::{PlayerChromeAction, PlayerTitleBar, player_title_bar};
use crate::application::viewer_shortcuts::{self, Action};
use crate::ui::controls::{
    ViewerCaptionIcon as TitleIcon, viewer_caption_button as title_icon_button,
};
use crate::ui::{controls, theme};
use std::time::{Duration, Instant};

const AUTO_COLLAPSE: Duration = Duration::from_millis(1500);
const FULLSCREEN_ENTRY_HINT: Duration = Duration::from_secs(7);
const CLEAN_ENTRY_HINT: Duration = Duration::from_millis(4500);
const CLEAN_HINT_FADE: Duration = Duration::from_millis(500);
const COMPACT_BAR_THRESHOLD: f32 = 620.0;
const EXIT_CLEAN_BUTTON_WIDTH: f32 = 88.0;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum FloatingChromeMode {
    #[default]
    Off,
    /// Normal fullscreen: collapsed state paints the subtle top pull-down handle.
    Fullscreen,
    /// Clean / borderless UI-less mode (windowed or fullscreen):
    /// collapsed state paints ZERO pixels; hovering the invisible top trigger
    /// strip expands the floating bar.
    Clean,
}

#[derive(Default)]
pub(super) struct FullscreenChrome {
    mode: FloatingChromeMode,
    expanded: bool,
    last_used: Option<Instant>,
    hint_until: Option<Instant>,
    rect: Option<egui::Rect>,
}

impl FullscreenChrome {
    pub(super) fn is_expanded(&self) -> bool {
        self.mode != FloatingChromeMode::Off && self.expanded
    }

    pub(super) fn expanded_rect(&self) -> Option<egui::Rect> {
        self.is_expanded().then_some(self.rect).flatten()
    }

    pub(super) fn menu_inset(&self, ctx: &egui::Context) -> f32 {
        if self.mode != FloatingChromeMode::Off {
            (ctx.content_rect().width() - floating_width(ctx)) / 2.0
        } else {
            0.0
        }
    }

    pub(super) fn sync(&mut self, mode: FloatingChromeMode) {
        if self.mode == mode {
            return;
        }
        *self = Self {
            mode,
            ..Self::default()
        };
        match mode {
            FloatingChromeMode::Off => {}
            FloatingChromeMode::Fullscreen => {
                self.expanded = true;
                self.last_used = Some(Instant::now());
                self.hint_until = Some(Instant::now() + FULLSCREEN_ENTRY_HINT);
            }
            FloatingChromeMode::Clean => {
                // Start collapsed so capture sees pure video immediately;
                // show a short paint-only exit reminder that fades to zero pixels.
                self.expanded = false;
                self.hint_until = Some(Instant::now() + CLEAN_ENTRY_HINT);
            }
        }
    }

    pub(super) fn owns_pointer(&self, ctx: &egui::Context, mouse_grabbed: bool) -> bool {
        // Game input keeps its locked cursor. The existing release-control
        // shortcut makes this UI reachable without changing fullscreen/clean state.
        self.mode != FloatingChromeMode::Off
            && !mouse_grabbed
            && self.rect.is_some_and(|rect| {
                ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| rect.contains(p)))
            })
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        bar: PlayerTitleBar<'_>,
        mouse_grabbed: bool,
        resize_active: bool,
    ) -> PlayerChromeAction {
        if self.mode == FloatingChromeMode::Off {
            self.rect = None;
            return PlayerChromeAction::default();
        }
        let now = Instant::now();
        let clean = self.mode == FloatingChromeMode::Clean;
        let windowed_resizable =
            bar.window.fullscreen().is_none() && !bar.window.is_maximized();
        let hovering = self.owns_pointer(ctx, mouse_grabbed);
        let menu_open = bar.stream_control_ui.open
            || bar.privacy_panel.open
            || *bar.plugin_menu_open
            || egui::Popup::is_any_open(ctx)
            || ctx.any_popup_open()
            || ctx.memory(|m| m.top_modal_layer().is_some());
        let pointer_down = ctx.input(|i| i.pointer.any_down());
        let moving_window = bar
            .move_state
            .as_deref()
            .is_some_and(crate::ui::chrome::WindowMoveState::is_active);
        let busy = menu_open
            || moving_window
            || bar.screens.is_pending()
            || bar.screens.error.is_some()
            || ctx.dragged_id().is_some()
            || (hovering && pointer_down);
        if hovering || busy {
            self.last_used = Some(now);
        }
        if self.expanded && !busy && !hovering {
            let elapsed = now.saturating_duration_since(self.last_used.unwrap_or(now));
            if elapsed >= AUTO_COLLAPSE {
                self.expanded = false;
            } else {
                ctx.request_repaint_after(AUTO_COLLAPSE - elapsed);
            }
        }

        // Clean mode collapsed state: draw ZERO pixels, check invisible top-center strip.
        if clean && !self.expanded {
            self.rect = None;
            if !mouse_grabbed && !pointer_down && !resize_active && !menu_open {
                let trigger = clean_trigger_rect(ctx, windowed_resizable);
                let inside = ctx
                    .input(|i| i.pointer.hover_pos().is_some_and(|p| trigger.contains(p)));
                if inside {
                    self.expanded = true;
                    self.last_used = Some(now);
                    self.hint_until = None;
                    ctx.request_repaint();
                }
            }
            if let Some(until) = self.hint_until.filter(|until| now < *until && !menu_open) {
                let remaining = until.saturating_duration_since(now);
                let alpha = if remaining < CLEAN_HINT_FADE {
                    (remaining.as_secs_f32() / CLEAN_HINT_FADE.as_secs_f32()).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                show_clean_hint(ctx, ctx.content_rect().top() + 14.0, alpha);
                if remaining <= CLEAN_HINT_FADE {
                    ctx.request_repaint_after(Duration::from_millis(16));
                } else {
                    ctx.request_repaint_after(remaining.saturating_sub(CLEAN_HINT_FADE));
                }
            } else if self.hint_until.is_some() {
                self.hint_until = None;
            }
            return PlayerChromeAction::default();
        }

        let mut action = PlayerChromeAction::default();
        let width = floating_width(ctx);
        let surface_width = if self.expanded {
            width + 2.0 // popup frame stroke
        } else {
            theme::VIEWER_FULLSCREEN_HANDLE_HIT_SIZE.x
        };
        let top_offset = if clean && windowed_resizable {
            crate::ui::chrome::RESIZE_EDGE_PX + 2.0
        } else {
            0.0
        };
        // Separate area sizes and an explicit position avoid a one-frame jump
        // when switching between the narrow handle and the full toolbar.
        let response = egui::Area::new(egui::Id::new((
            "viewer-fullscreen-toolbar",
            clean,
            self.expanded,
        )))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(
            ctx.content_rect().center().x - surface_width / 2.0,
            ctx.content_rect().top() + top_offset,
        ))
        .movable(false)
        .show(ctx, |ui| {
            if self.expanded {
                egui::Frame::popup(ui.style())
                    .fill(theme::BG)
                    .corner_radius(theme::PANEL_RADIUS)
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        let inner_width = (width - 16.0).max(160.0);
                        ui.set_width(inner_width);
                        if clean {
                            action = show_clean_toolbar(ui, inner_width, bar);
                        } else {
                            action = player_title_bar(ui, bar);
                        }
                    });
            } else {
                let (expand, hit_rect) = controls::viewer_fullscreen_handle(ui);
                // egui's nearest-widget hit tolerance must not enlarge the
                // explicitly narrow top-edge activation strip.
                let inside =
                    ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| hit_rect.contains(p)));
                let can_expand = !pointer_down || expand.is_pointer_button_down_on();
                if !mouse_grabbed
                    && inside
                    && can_expand
                    && (expand.hovered() || expand.clicked())
                {
                    self.expanded = true;
                    self.last_used = Some(now);
                    ctx.request_repaint();
                }
            }
        });
        self.rect = Some(response.response.rect);
        if !clean
            && let Some(until) = self.hint_until.filter(|until| now < *until && !menu_open)
        {
            show_fullscreen_hint(ctx, response.response.rect.bottom() + 12.0);
            ctx.request_repaint_after(until.saturating_duration_since(now));
        }
        action
    }
}

fn clean_trigger_rect(ctx: &egui::Context, windowed_resizable: bool) -> egui::Rect {
    let content = ctx.content_rect();
    let margin = if windowed_resizable { 48.0 } else { 24.0 };
    let width = (content.width() - margin).clamp(48.0, theme::VIEWER_FULLSCREEN_HANDLE_HIT_SIZE.x);
    let top = if windowed_resizable {
        content.top() + crate::ui::chrome::RESIZE_EDGE_PX
    } else {
        content.top()
    };
    let height = 14.0;
    egui::Rect::from_min_size(
        egui::pos2(content.center().x - width / 2.0, top),
        egui::vec2(width, height),
    )
}

fn show_clean_toolbar(
    ui: &mut egui::Ui,
    inner_width: f32,
    bar: PlayerTitleBar<'_>,
) -> PlayerChromeAction {
    let clean_key = viewer_shortcuts::label(Action::CleanWindow);
    let exit_hint = if clean_key != "未绑定" {
        format!("退出无边框无 UI 模式（{clean_key}）")
    } else {
        "退出无边框无 UI 模式".to_owned()
    };
    if inner_width < COMPACT_BAR_THRESHOLD {
        let mut action = PlayerChromeAction::default();
        ui.set_min_height(theme::WINDOW_TITLE_CONTENT_HEIGHT);
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if ui
                .add_sized(
                    egui::vec2(EXIT_CLEAN_BUTTON_WIDTH, theme::VIEWER_CAPTION_BUTTON),
                    controls::primary("退出无边框"),
                )
                .on_hover_text(&exit_hint)
                .clicked()
            {
                action.toggle_clean_window = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                action.close = title_icon_button(ui, TitleIcon::Close, false, "关闭").clicked();
                let is_fullscreen = bar.window.fullscreen().is_some();
                if is_fullscreen {
                    action.exit_fullscreen =
                        title_icon_button(ui, TitleIcon::Restore, false, "退出全屏").clicked();
                } else {
                    if title_icon_button(ui, TitleIcon::Minimize, false, "最小化").clicked() {
                        bar.window.set_minimized(true);
                    }
                    action.toggle_fullscreen =
                        title_icon_button(ui, TitleIcon::Fullscreen, false, "切换全屏").clicked();
                }
                if title_icon_button(
                    ui,
                    TitleIcon::Quality,
                    bar.stream_control_ui.open,
                    "画质与串流设置",
                )
                .clicked()
                {
                    bar.stream_control_ui.open = !bar.stream_control_ui.open;
                    if bar.stream_control_ui.open {
                        *bar.plugin_menu_open = false;
                        bar.privacy_panel.open = false;
                    }
                }
                let one_to_one_ok = !bar.window.is_maximized()
                    && !is_fullscreen
                    && bar.performance.snapshot().decoded_resolution.is_some();
                action.one_to_one = ui
                    .add_enabled_ui(one_to_one_ok, |ui| {
                        title_icon_button(ui, TitleIcon::OneToOne, false, "1:1 实际像素")
                    })
                    .inner
                    .clicked();
            });
        });
        return action;
    }

    let mut action = PlayerChromeAction::default();
    let mut exit_clicked = false;
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if ui
            .add_sized(
                egui::vec2(EXIT_CLEAN_BUTTON_WIDTH, theme::VIEWER_CAPTION_BUTTON),
                controls::primary("退出无边框"),
            )
            .on_hover_text(&exit_hint)
            .clicked()
        {
            exit_clicked = true;
        }
        let remaining = (ui.available_width()).max(200.0);
        ui.allocate_ui_with_layout(
            egui::vec2(remaining, theme::WINDOW_TITLE_CONTENT_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                action = player_title_bar(ui, bar);
            },
        );
    });
    action.toggle_clean_window |= exit_clicked;
    action
}

fn floating_width(ctx: &egui::Context) -> f32 {
    (ctx.content_rect().width() - 24.0).clamp(180.0, theme::VIEWER_FLOATING_WIDTH)
}

fn show_fullscreen_hint(ctx: &egui::Context, top: f32) {
    let fullscreen = viewer_shortcuts::label(Action::Fullscreen);
    let release = viewer_shortcuts::label(Action::ReleaseMouse);
    let mut text = String::from("已进入全屏 · 鼠标移至顶部横条可展开操作栏并退出全屏");
    if fullscreen != "未绑定" {
        text.push_str(&format!("\n退出全屏：{fullscreen}"));
    }
    if release != "未绑定" {
        text.push_str(&format!("\n游戏鼠标锁定时，先按 {release} 释放键鼠"));
    }
    paint_hint_toast(ctx, "viewer-fullscreen-hint", top, text, 1.0);
}

fn show_clean_hint(ctx: &egui::Context, top: f32, alpha: f32) {
    let clean = viewer_shortcuts::label(Action::CleanWindow);
    let mut text = String::from("已进入无边框无 UI 模式 · 鼠标移至顶部可展开控制栏（悬停前完全隐藏）");
    if clean != "未绑定" {
        text.push_str(&format!("\n退出方式：{clean}，或未控制时右键窗口"));
    } else {
        text.push_str("\n退出方式：悬停顶部点击“退出无边框”，或未控制时右键窗口");
    }
    paint_hint_toast(ctx, "viewer-clean-hint", top, text, alpha);
}

fn paint_hint_toast(
    ctx: &egui::Context,
    id: &'static str,
    top: f32,
    text: String,
    alpha: f32,
) {
    // Paint only: this reminder must never intercept desktop input or focus.
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        egui::Id::new(id),
    ));
    let text_color = theme::TEXT.gamma_multiply(alpha);
    let bg_color = theme::VIEWER_SCRIM.gamma_multiply(alpha);
    let galley = painter.layout(
        text,
        egui::FontId::proportional(theme::SMALL),
        text_color,
        (ctx.content_rect().width() - 48.0).max(1.0),
    );
    let rect = egui::Rect::from_min_size(
        egui::pos2(
            ctx.content_rect().center().x - galley.size().x / 2.0 - 12.0,
            top,
        ),
        galley.size() + egui::vec2(24.0, 16.0),
    );
    painter.rect_filled(rect, theme::PANEL_RADIUS, bg_color);
    painter.galley(rect.min + egui::vec2(12.0, 8.0), galley, text_color);
}
