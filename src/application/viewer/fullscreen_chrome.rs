//! Floating chrome for fullscreen and borderless clean-window modes.
//! Never changes video/input geometry; in clean mode it draws zero pixels
//! until the pointer hovers the invisible top-center trigger strip.
use crate::application::viewer_shortcuts::{self, Action};
use crate::ui::controls;
use crate::ui::theme;
use std::time::{Duration, Instant};

const AUTO_COLLAPSE: Duration = Duration::from_millis(1500);
const ENTRY_HINT: Duration = Duration::from_secs(7);
const CLEAN_ENTRY_HINT: Duration = Duration::from_millis(4500);
const CLEAN_HINT_FADE: Duration = Duration::from_millis(500);
pub(in crate::application::viewer) const COMPACT_BAR_THRESHOLD: f32 = 620.0;
pub(in crate::application::viewer) const EXIT_CLEAN_BUTTON_WIDTH: f32 = 88.0;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(in crate::application::viewer) enum FloatingChromeMode {
    #[default]
    Off,
    /// Normal fullscreen: collapsed state paints the subtle top pull-down handle
    /// (or the right-edge floating ball when `fullscreen_floating_ball` is enabled).
    Fullscreen,
    /// Clean / borderless UI-less mode (windowed or fullscreen):
    /// collapsed state paints ZERO pixels; hovering the invisible top trigger
    /// strip expands the floating bar.
    Clean,
}

#[derive(Default)]
pub(in crate::application::viewer) struct FullscreenChrome {
    mode: FloatingChromeMode,
    expanded: bool,
    last_used: Option<Instant>,
    hint_until: Option<Instant>,
    rect: Option<egui::Rect>,
    ball_enabled: bool,
    touch_opened: bool,
    ball_rect: Option<egui::Rect>,
    touches: Vec<(winit::event::DeviceId, u64)>,
}

impl FullscreenChrome {
    pub(in crate::application::viewer) fn is_expanded(&self) -> bool {
        self.mode != FloatingChromeMode::Off && self.expanded
    }

    pub(in crate::application::viewer) fn expanded_rect(&self) -> Option<egui::Rect> {
        self.is_expanded().then_some(self.rect).flatten()
    }

    pub(in crate::application::viewer) fn menu_inset(&self, ctx: &egui::Context) -> f32 {
        if self.mode != FloatingChromeMode::Off {
            (ctx.content_rect().width() - floating_width(ctx)) / 2.0
        } else {
            0.0
        }
    }

    pub(in crate::application::viewer) fn sync(&mut self, mode: FloatingChromeMode) {
        let ball_enabled = mode == FloatingChromeMode::Fullscreen
            && crate::media::preferences::fullscreen_floating_ball();
        self.sync_mode(mode, ball_enabled);
    }

    fn sync_mode(&mut self, mode: FloatingChromeMode, ball_enabled: bool) {
        let ball_enabled = mode == FloatingChromeMode::Fullscreen && ball_enabled;
        if self.mode == mode && self.ball_enabled == ball_enabled {
            return;
        }
        *self = Self {
            mode,
            ball_enabled,
            ..Self::default()
        };
        match mode {
            FloatingChromeMode::Off => {}
            FloatingChromeMode::Fullscreen => {
                if !ball_enabled {
                    self.hint_until = Some(Instant::now() + ENTRY_HINT);
                }
            }
            FloatingChromeMode::Clean => {
                // Start collapsed so capture sees pure video immediately;
                // show a short paint-only exit reminder that fades to zero pixels.
                self.expanded = false;
                self.hint_until = Some(Instant::now() + CLEAN_ENTRY_HINT);
            }
        }
    }

    pub(in crate::application::viewer) fn owns_pointer(
        &self,
        ctx: &egui::Context,
        mouse_grabbed: bool,
    ) -> bool {
        // Game input keeps its locked cursor: hovering never opens the bar
        // then, the release-control shortcut does. A tap on the ball or the
        // strip keeps the unlocked local pointer while the bar is open, even
        // after the finger lifts or moves away from the floating controls.
        let rect = if self.ball_enabled {
            self.ball_rect
        } else {
            self.rect
        };
        self.mode != FloatingChromeMode::Off
            && (((self.ball_enabled || self.touch_opened) && self.expanded)
                || (!mouse_grabbed
                    && rect.is_some_and(|rect| {
                        ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| rect.contains(p)))
                    })))
    }

    /// A touchscreen can reach local controls while the game owns the pointer.
    /// Consume its whole activation gesture so it cannot also click the remote.
    pub(in crate::application::viewer) fn intercept_touch(
        &mut self,
        ctx: &egui::Context,
        event: &winit::event::WindowEvent,
    ) -> bool {
        use winit::event::{TouchPhase, WindowEvent};
        if matches!(event, WindowEvent::Focused(false)) {
            self.touches.clear();
        }
        let WindowEvent::Touch(touch) = event else {
            return false;
        };
        let id = (touch.device_id, touch.id);
        if self.touches.contains(&id) {
            if matches!(touch.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                self.touches.retain(|captured| *captured != id);
            }
            return true;
        }
        if self.mode == FloatingChromeMode::Off {
            return false;
        }
        let position =
            egui::pos2(touch.location.x as f32, touch.location.y as f32) / ctx.pixels_per_point();
        let activation = self.ball_rect.is_some_and(|rect| {
            if self.ball_enabled {
                rect.contains(position)
            } else {
                touch_target(rect).contains(position)
            }
        });
        let dismiss = !self.ball_enabled && self.touch_opened && outside_controls(ctx, position);
        if touch.phase == TouchPhase::Started && (activation || dismiss) {
            if self.touches.is_empty() {
                if dismiss {
                    self.expanded = false;
                    self.touch_opened = false;
                } else {
                    self.expanded = !self.expanded;
                    self.touch_opened = !self.ball_enabled && self.expanded;
                }
            }
            self.touches.push(id);
            ctx.request_repaint();
            return true;
        }
        false
    }

    /// A press on the video while a player menu is open closes the menu, so
    /// the floating bar can collapse again. The menu blocks remote input, so
    /// this press would otherwise do nothing.
    pub(in crate::application::viewer) fn dismisses_menu(&self, ctx: &egui::Context) -> bool {
        self.mode != FloatingChromeMode::Off
            && ctx
                .input(|i| {
                    i.pointer
                        .primary_pressed()
                        .then(|| i.pointer.interact_pos())
                        .flatten()
                })
                .is_some_and(|p| outside_controls(ctx, p))
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::application::viewer) fn show<R: Default>(
        &mut self,
        ctx: &egui::Context,
        mouse_grabbed: bool,
        menu_open: bool,
        pending: bool,
        windowed_resizable: bool,
        resize_active: bool,
        caption: impl FnOnce(&mut egui::Ui, bool, f32) -> R,
    ) -> R {
        if self.mode == FloatingChromeMode::Off {
            self.rect = None;
            self.ball_rect = None;
            return R::default();
        }
        if self.ball_enabled {
            return self.show_ball(ctx, caption);
        }
        self.show_strip(
            ctx,
            mouse_grabbed,
            menu_open,
            pending,
            windowed_resizable,
            resize_active,
            caption,
        )
    }

    /// Neither the activation ball nor the caption reserves video space.
    fn show_ball<R: Default>(
        &mut self,
        ctx: &egui::Context,
        caption: impl FnOnce(&mut egui::Ui, bool, f32) -> R,
    ) -> R {
        let screen = ctx.content_rect();
        let size = 44.0;
        let ball = egui::Area::new(egui::Id::new("viewer-fullscreen-ball"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(
                (screen.right() - size - 12.0).max(screen.left()),
                screen.center().y - size / 2.0,
            ))
            .movable(false)
            .show(ctx, |ui| {
                let (rect, response) =
                    ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::click());
                let fill = if response.hovered() || self.expanded {
                    theme::HOVER
                } else {
                    theme::VIEWER_SCRIM
                };
                ui.painter().circle_filled(rect.center(), size / 2.0, fill);
                for y in [-5.0, 0.0, 5.0] {
                    let center = rect.center() + egui::vec2(0.0, y);
                    ui.painter().line_segment(
                        [center - egui::vec2(8.0, 0.0), center + egui::vec2(8.0, 0.0)],
                        egui::Stroke::new(1.5, theme::TEXT),
                    );
                }
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        if self.expanded {
                            "收起操作栏"
                        } else {
                            "展开操作栏"
                        },
                    )
                });
                if response.clicked()
                    && response
                        .interact_pointer_pos()
                        .is_some_and(|p| rect.contains(p))
                {
                    self.expanded = !self.expanded;
                    ctx.request_repaint();
                }
                rect
            });
        self.ball_rect = Some(ball.inner);
        self.rect = None;
        if !self.expanded {
            return R::default();
        }
        let width = floating_width(ctx);
        let inner_width = (width - 16.0).max(160.0);
        let mut action = R::default();
        let toolbar = egui::Area::new(egui::Id::new("viewer-fullscreen-toolbar"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(
                screen.center().x - (width + 2.0) / 2.0,
                screen.top(),
            ))
            .movable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .fill(theme::BG)
                    .corner_radius(theme::PANEL_RADIUS)
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_width(inner_width);
                        action = caption(ui, false, inner_width);
                    });
            });
        self.rect = Some(toolbar.response.rect);
        action
    }

    /// `menu_open` covers the player's own menus and `pending` any work the
    /// caption shows in progress; both keep the bar expanded.
    #[allow(clippy::too_many_arguments)]
    fn show_strip<R: Default>(
        &mut self,
        ctx: &egui::Context,
        mouse_grabbed: bool,
        menu_open: bool,
        pending: bool,
        windowed_resizable: bool,
        resize_active: bool,
        caption: impl FnOnce(&mut egui::Ui, bool, f32) -> R,
    ) -> R {
        let clean = self.mode == FloatingChromeMode::Clean;
        {
            self.ball_rect = None;
            let pressed = ctx.input(|i| {
                i.pointer
                    .primary_pressed()
                    .then(|| i.pointer.interact_pos())
                    .flatten()
            });
            let dismiss = self.touch_opened && pressed.is_some_and(|p| outside_controls(ctx, p));
            if dismiss && !menu_open && !pending {
                self.expanded = false;
                self.touch_opened = false;
            }
        }
        let now = Instant::now();
        let hovering = self.owns_pointer(ctx, mouse_grabbed);
        let menu_open = menu_open
            || egui::Popup::is_any_open(ctx)
            || ctx.any_popup_open()
            || ctx.memory(|m| m.top_modal_layer().is_some());
        let pointer_down = ctx.input(|i| i.pointer.any_down());
        let busy = menu_open || pending || ctx.dragged_id().is_some() || (hovering && pointer_down);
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
            let trigger = clean_trigger_rect(ctx, windowed_resizable);
            self.ball_rect = Some(trigger);
            if !mouse_grabbed && !pointer_down && !resize_active && !menu_open {
                let inside =
                    ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| trigger.contains(p)));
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
            return R::default();
        }

        let mut action = R::default();
        let mut caption = Some(caption);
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
                        if let Some(caption) = caption.take() {
                            action = caption(ui, clean, inner_width);
                        }
                    });
            } else {
                let (expand, hit_rect) = controls::viewer_fullscreen_handle(ui);
                self.ball_rect = Some(hit_rect);
                // egui's nearest-widget hit tolerance must not enlarge the
                // explicitly narrow top-edge activation strip.
                let inside =
                    ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| hit_rect.contains(p)));
                // Keep the collapsed handle genuinely immersive: moving the
                // pointer across the top edge must not open the toolbar.
                // A click is deliberate and still works with local input.
                if !mouse_grabbed && inside && expand.clicked() {
                    self.expanded = true;
                    self.last_used = Some(now);
                    ctx.request_repaint();
                }
            }
        });
        self.rect = Some(response.response.rect);
        if !clean && let Some(until) = self.hint_until.filter(|until| now < *until && !menu_open) {
            show_fullscreen_hint(ctx, response.response.rect.bottom() + 12.0);
            ctx.request_repaint_after(until.saturating_duration_since(now));
        }
        action
    }
}

pub(in crate::application::viewer) fn clean_exit_button(ui: &mut egui::Ui) -> bool {
    let clean_key = viewer_shortcuts::label(Action::CleanWindow);
    let exit_hint = if clean_key != "未绑定" {
        format!("退出无边框无 UI 模式（{clean_key}）")
    } else {
        "退出无边框无 UI 模式".to_owned()
    };
    ui.add_sized(
        egui::vec2(EXIT_CLEAN_BUTTON_WIDTH, theme::VIEWER_CAPTION_BUTTON),
        controls::primary("退出无边框"),
    )
    .on_hover_text(&exit_hint)
    .clicked()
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

fn floating_width(ctx: &egui::Context) -> f32 {
    (ctx.content_rect().width() - 24.0).clamp(180.0, theme::VIEWER_FLOATING_WIDTH)
}

/// The collapsed handle's touch target: as wide as the strip was before it
/// became click-to-open, centred on the handle and flush with the top edge.
fn touch_target(handle: egui::Rect) -> egui::Rect {
    let size = theme::VIEWER_FULLSCREEN_HANDLE_TOUCH_SIZE;
    egui::Rect::from_min_size(
        egui::pos2(handle.center().x - size.x / 2.0, handle.top()),
        size,
    )
}

fn show_fullscreen_hint(ctx: &egui::Context, top: f32) {
    let fullscreen = viewer_shortcuts::label(Action::Fullscreen);
    let release = viewer_shortcuts::label(Action::ReleaseMouse);
    let mut text = String::from("已进入全屏 · 点击顶部短条展开操作栏并退出全屏");
    if fullscreen != "未绑定" {
        text.push_str(&format!("\n退出全屏：{fullscreen}"));
    }
    text.push_str("\n触屏可点击顶部横条展开操作栏，点回画面收起");
    if release != "未绑定" {
        text.push_str(&format!("\n游戏鼠标锁定时，先按 {release} 释放键鼠"));
    }
    paint_hint_toast(ctx, "viewer-fullscreen-hint", top, text, 1.0);
}

fn show_clean_hint(ctx: &egui::Context, top: f32, alpha: f32) {
    let clean = viewer_shortcuts::label(Action::CleanWindow);
    let mut text =
        String::from("已进入无边框无 UI 模式 · 鼠标移至顶部可展开控制栏（悬停前完全隐藏）");
    if clean != "未绑定" {
        text.push_str(&format!("\n退出方式：{clean}，或未控制时右键窗口"));
    } else {
        text.push_str("\n退出方式：悬停顶部点击“退出无边框”，或未控制时右键窗口");
    }
    paint_hint_toast(ctx, "viewer-clean-hint", top, text, alpha);
}

fn paint_hint_toast(ctx: &egui::Context, id: &'static str, top: f32, text: String, alpha: f32) {
    // Paint only: this reminder must never intercept desktop input or focus.
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new(id)));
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

fn outside_controls(ctx: &egui::Context, position: egui::Pos2) -> bool {
    !ctx.any_popup_open()
        && ctx.memory(|memory| memory.top_modal_layer().is_none())
        && ctx
            .layer_id_at(position)
            .is_none_or(|layer| layer.order == egui::Order::Background)
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::event::{DeviceId, Touch, TouchPhase, WindowEvent};

    fn touch(id: u64, phase: TouchPhase, x: f64, y: f64) -> WindowEvent {
        WindowEvent::Touch(Touch {
            device_id: DeviceId::dummy(),
            phase,
            location: winit::dpi::PhysicalPosition::new(x, y),
            force: None,
            id,
        })
    }

    #[test]
    fn a_ball_tap_unlocks_local_controls_until_explicitly_collapsed() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(FloatingChromeMode::Fullscreen, true);
        assert!(!chrome.expanded);
        chrome.ball_rect = Some(egui::Rect::from_min_size(
            egui::pos2(100.0, 100.0),
            egui::Vec2::splat(44.0),
        ));
        assert!(!chrome.intercept_touch(&ctx, &touch(1, TouchPhase::Started, 40.0, 40.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Started, 120.0, 120.0)));
        assert!(chrome.expanded);
        assert!(chrome.owns_pointer(&ctx, true));
        assert!(chrome.intercept_touch(&ctx, &touch(4, TouchPhase::Started, 120.0, 120.0)));
        assert!(chrome.expanded);
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Moved, 80.0, 80.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Ended, 80.0, 80.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(4, TouchPhase::Cancelled, 120.0, 120.0)));
        assert!(chrome.owns_pointer(&ctx, true));
        assert!(chrome.intercept_touch(&ctx, &touch(3, TouchPhase::Started, 120.0, 120.0)));
        assert!(!chrome.expanded);
        assert!(chrome.intercept_touch(&ctx, &touch(3, TouchPhase::Ended, 120.0, 120.0)));
        assert!(!chrome.owns_pointer(&ctx, true));
        chrome.sync_mode(FloatingChromeMode::Off, true);
        assert!(chrome.ball_rect.is_none());
        assert!(chrome.touches.is_empty());
    }

    #[test]
    fn switching_fullscreen_controls_clears_hits_and_touch_capture() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(FloatingChromeMode::Fullscreen, false);
        assert!(!chrome.expanded);
        assert!(!chrome.ball_enabled);
        chrome.expanded = false;
        chrome.ball_rect = Some(egui::Rect::from_min_size(
            egui::pos2(100.0, 0.0),
            egui::vec2(72.0, 16.0),
        ));
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Started, 120.0, 8.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Ended, 120.0, 8.0)));
        assert!(chrome.owns_pointer(&ctx, true));
        assert!(chrome.intercept_touch(&ctx, &touch(3, TouchPhase::Started, 300.0, 300.0)));
        assert!(!chrome.expanded);
        assert!(!chrome.owns_pointer(&ctx, true));
        assert!(chrome.intercept_touch(&ctx, &touch(3, TouchPhase::Ended, 300.0, 300.0)));
        chrome.touches.push((DeviceId::dummy(), 1));
        chrome.touch_opened = true;
        chrome.ball_rect = Some(egui::Rect::EVERYTHING);
        chrome.sync_mode(FloatingChromeMode::Fullscreen, true);
        assert!(!chrome.expanded);
        assert!(chrome.ball_enabled);
        assert!(chrome.touches.is_empty());
        assert!(chrome.ball_rect.is_none());
        assert!(!chrome.touch_opened);
        chrome.sync_mode(FloatingChromeMode::Fullscreen, false);
        assert!(!chrome.expanded);
        assert!(!chrome.ball_enabled);
    }

    #[test]
    fn entering_fullscreen_starts_collapsed_and_hovering_does_not_expand() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(FloatingChromeMode::Fullscreen, false);
        assert!(!chrome.expanded);
        for _ in 0..3 {
            draw_strip(
                &ctx,
                &mut chrome,
                vec![egui::Event::PointerMoved(egui::pos2(400.0, 5.0))],
                false,
            );
            assert!(!chrome.expanded);
        }
        assert!(chrome.ball_rect.unwrap().width() <= 96.0);
        assert!(!chrome.ball_rect.unwrap().contains(egui::pos2(500.0, 5.0)));
    }

    #[test]
    fn clean_mode_starts_collapsed_and_hovering_top_trigger_expands() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(FloatingChromeMode::Clean, true);
        assert!(!chrome.expanded);
        assert!(!chrome.ball_enabled);
        draw_strip(&ctx, &mut chrome, Vec::new(), false);
        assert!(!chrome.expanded);
        assert!(chrome.expanded_rect().is_none());
        draw_strip(
            &ctx,
            &mut chrome,
            vec![egui::Event::PointerMoved(egui::pos2(400.0, 5.0))],
            false,
        );
        assert!(chrome.expanded);
    }

    fn draw_strip(
        ctx: &egui::Context,
        chrome: &mut FullscreenChrome,
        events: Vec<egui::Event>,
        mouse_grabbed: bool,
    ) {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                chrome.show(
                    ui.ctx(),
                    mouse_grabbed,
                    false,
                    false,
                    false,
                    false,
                    |ui, _, _| {
                        ui.label("toolbar");
                    },
                );
            },
        );
        output.textures_delta.clear();
    }

    #[test]
    fn only_a_deliberate_click_expands_the_handle_with_an_unlocked_pointer() {
        for mouse_grabbed in [false, true] {
            let ctx = egui::Context::default();
            let mut chrome = FullscreenChrome::default();
            chrome.sync_mode(FloatingChromeMode::Fullscreen, false);
            let at = egui::pos2(400.0, 5.0);
            for _ in 0..3 {
                draw_strip(
                    &ctx,
                    &mut chrome,
                    vec![egui::Event::PointerMoved(at)],
                    mouse_grabbed,
                );
            }
            for pressed in [true, false] {
                draw_strip(
                    &ctx,
                    &mut chrome,
                    vec![egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    mouse_grabbed,
                );
            }
            assert_eq!(chrome.expanded, !mouse_grabbed);
        }
    }

    #[test]
    fn a_tap_keeps_the_wide_touch_target_on_the_small_handle() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(FloatingChromeMode::Fullscreen, false);
        draw_strip(&ctx, &mut chrome, Vec::new(), false);
        let handle = chrome.ball_rect.unwrap();
        // Outside the 96-point pointer strip, inside the 340-point touch target.
        let x = handle.center().x + 150.0;
        assert!(!handle.contains(egui::pos2(x, 5.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(1, TouchPhase::Started, x as f64, 5.0)));
        assert!(chrome.expanded);
        assert!(chrome.intercept_touch(&ctx, &touch(1, TouchPhase::Ended, x as f64, 5.0)));
        // Below the strip's 14 points a tap still reaches the remote.
        chrome.expanded = false;
        chrome.touch_opened = false;
        assert!(!chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Started, x as f64, 30.0)));
        assert!(!chrome.expanded);
    }

    #[test]
    fn a_press_on_the_video_closes_menus_but_not_one_on_the_controls() {
        fn menu(ui: &mut egui::Ui) {
            egui::Window::new("settings")
                .fixed_pos(egui::pos2(500.0, 40.0))
                .show(ui.ctx(), |ui| ui.label("menu"));
        }
        fn press(ctx: &egui::Context, chrome: &FullscreenChrome, at: egui::Pos2) -> bool {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            input.events = vec![
                egui::Event::PointerMoved(at),
                egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let mut dismissed = false;
            let mut output = ctx.run_ui(input, |ui| {
                dismissed = chrome.dismisses_menu(ui.ctx());
                menu(ui);
            });
            output.textures_delta.clear();
            // Release so the next frame starts a fresh press.
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events: vec![egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                menu,
            );
            output.textures_delta.clear();
            dismissed
        }
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        assert!(!press(&ctx, &chrome, egui::pos2(100.0, 400.0)));
        chrome.sync_mode(FloatingChromeMode::Fullscreen, false);
        assert!(press(&ctx, &chrome, egui::pos2(100.0, 400.0)));
        assert!(!press(&ctx, &chrome, egui::pos2(510.0, 50.0)));
    }
}
