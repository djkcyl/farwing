//! Fullscreen chrome floats over video; it never changes the video/input geometry.
use super::chrome::{PlayerChromeAction, PlayerTitleBar, player_title_bar};
use crate::application::viewer_shortcuts::{self, Action};
use crate::ui::{controls, theme};
use std::time::{Duration, Instant};

const AUTO_COLLAPSE: Duration = Duration::from_millis(1500);
const ENTRY_HINT: Duration = Duration::from_secs(7);

#[derive(Default)]
pub(super) struct FullscreenChrome {
    active: bool,
    expanded: bool,
    last_used: Option<Instant>,
    hint_until: Option<Instant>,
    rect: Option<egui::Rect>,
}

impl FullscreenChrome {
    pub(super) fn menu_inset(&self, ctx: &egui::Context) -> f32 {
        if self.active {
            (ctx.content_rect().width() - floating_width(ctx)) / 2.0
        } else {
            0.0
        }
    }

    pub(super) fn sync(&mut self, active: bool) {
        if self.active == active {
            return;
        }
        *self = Self {
            active,
            ..Self::default()
        };
        if active {
            self.expanded = true;
            self.last_used = Some(Instant::now());
            self.hint_until = Some(Instant::now() + ENTRY_HINT);
        }
    }

    pub(super) fn owns_pointer(&self, ctx: &egui::Context, mouse_grabbed: bool) -> bool {
        // Game input keeps its locked cursor. The existing release-control
        // shortcut makes this UI reachable without changing fullscreen state.
        self.active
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
    ) -> PlayerChromeAction {
        let now = Instant::now();
        let hovering = self.owns_pointer(ctx, mouse_grabbed);
        let menu_open = bar.stream_control_ui.open
            || bar.privacy_panel.open
            || *bar.plugin_menu_open
            || egui::Popup::is_any_open(ctx)
            || ctx.any_popup_open()
            || ctx.memory(|m| m.top_modal_layer().is_some());
        let pointer_down = ctx.input(|i| i.pointer.any_down());
        let busy = menu_open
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
        let mut action = PlayerChromeAction::default();
        let width = floating_width(ctx);
        let surface_width = if self.expanded {
            width + 2.0 // popup frame stroke
        } else {
            theme::VIEWER_FULLSCREEN_HANDLE_HIT_SIZE.x
        };
        // Separate area sizes and an explicit position avoid a one-frame jump
        // when switching between the narrow handle and the full toolbar.
        let response = egui::Area::new(egui::Id::new(("viewer-fullscreen-toolbar", self.expanded)))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(
                ctx.content_rect().center().x - surface_width / 2.0,
                ctx.content_rect().top(),
            ))
            .movable(false)
            .show(ctx, |ui| {
                if self.expanded {
                    egui::Frame::popup(ui.style())
                        .fill(theme::BG)
                        .corner_radius(theme::PANEL_RADIUS)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.set_width(width - 16.0);
                            action = player_title_bar(ui, bar);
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
        if let Some(until) = self.hint_until.filter(|until| now < *until && !menu_open) {
            show_hint(ctx, response.response.rect.bottom() + 12.0);
            ctx.request_repaint_after(until.saturating_duration_since(now));
        }
        action
    }
}

fn floating_width(ctx: &egui::Context) -> f32 {
    (ctx.content_rect().width() - 24.0).clamp(32.0, theme::VIEWER_FLOATING_WIDTH)
}

fn show_hint(ctx: &egui::Context, top: f32) {
    let fullscreen = viewer_shortcuts::label(Action::Fullscreen);
    let release = viewer_shortcuts::label(Action::ReleaseMouse);
    let mut text = String::from("已进入全屏 · 鼠标移至顶部横条可展开操作栏并退出全屏");
    if fullscreen != "未绑定" {
        text.push_str(&format!("\n退出全屏：{fullscreen}"));
    }
    if release != "未绑定" {
        text.push_str(&format!("\n游戏鼠标锁定时，先按 {release} 释放键鼠"));
    }
    // Paint only: this reminder must never intercept desktop input or focus.
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        egui::Id::new("viewer-fullscreen-hint"),
    ));
    let galley = painter.layout(
        text,
        egui::FontId::proportional(theme::SMALL),
        theme::TEXT,
        (ctx.content_rect().width() - 48.0).max(1.0),
    );
    let rect = egui::Rect::from_min_size(
        egui::pos2(
            ctx.content_rect().center().x - galley.size().x / 2.0 - 12.0,
            top,
        ),
        galley.size() + egui::vec2(24.0, 16.0),
    );
    painter.rect_filled(rect, theme::PANEL_RADIUS, theme::VIEWER_SCRIM);
    painter.galley(rect.min + egui::vec2(12.0, 8.0), galley, theme::TEXT);
}
