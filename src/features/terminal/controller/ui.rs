//! Native multi-tab egui terminal window backed by `alacritty_terminal`.

use super::emulator::{
    CURSOR_COLOR, DEFAULT_BG, MouseButton, MouseEventKind, RenderFrame, encode_key, encode_mouse,
    encode_paste,
};
use super::service::{Command, Handle, Phase, Snapshot, TabInfo};
use crate::features::terminal::protocol::ShellOption;
use crate::ui::{controls, theme, window_manager};
use alacritty_terminal::index::Side;
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::CursorShape;
use anyhow::Result;
use egui::{Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2, vec2};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WINDOW_SIZE: [f32; 2] = [1080.0, 680.0];
const WINDOW_MIN: [f32; 2] = [700.0, 440.0];
const TOP_BAR_HEIGHT: f32 = 42.0;
const SIDEBAR_WIDTH: f32 = 240.0;
const SCROLLBAR_STRIP_W: f32 = 12.0;
const EXITED_BAR_HEIGHT: f32 = 36.0;
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(80);
const MIN_FONT_SIZE: f32 = 10.0;
const MAX_FONT_SIZE: f32 = 26.0;
const DEFAULT_FONT_SIZE: f32 = 14.0;

pub(crate) fn open(
    client: Arc<crate::account::client::AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Result<()> {
    crate::account::api::validate_device_id(&device.device_id)?;
    let runtime = tokio::runtime::Handle::current();
    let key = format!("terminal:{}:{}", client.device_id(), device.device_id);
    let viewport = egui::ViewportBuilder::default()
        .with_title(format!("OpenUUYC · {} · 远程终端", device.alias))
        .with_icon(crate::ui::branding::icon(false))
        .with_inner_size(WINDOW_SIZE)
        .with_min_inner_size(WINDOW_MIN);
    window_manager::send(window_manager::Request::Open {
        key,
        config: crate::ui::WindowConfig {
            viewport,
            centered: true,
            notification: false,
            floating: false,
            tray_on_start: false,
        },
        factory: Box::new(move |ctx, _| {
            theme::configure(ctx);
            let _enter = runtime.enter();
            let handle = super::service::start(Arc::clone(&client), device.clone(), options);
            handle.set_repaint_ctx(ctx.clone());
            Box::new(TerminalWindow {
                client,
                alias: device.alias,
                handle,
                sidebar_open: true,
                default_elevated: false,
                font_size: DEFAULT_FONT_SIZE,
                password: String::new(),
                password_focus: true,
                was_unlock_pending: false,
                ime_preedit: String::new(),
                rename_target: None,
                kill_target: None,
                last_grid: (120, 40),
                pending_resize: None,
                selecting: false,
                mouse_pressed: None,
                last_mouse_cell: None,
                last_click: None,
                blink_epoch: Instant::now(),
            })
        }),
    })
}

struct RenameDialog {
    session_id: u32,
    name: String,
    focus: bool,
}

struct KillConfirmDialog {
    session_id: u32,
    name: String,
    running: bool,
}

struct GridMetrics {
    font_id: FontId,
    cell_w: f32,
    cell_h: f32,
    text_y_offset: f32,
    underline_y_offset: f32,
    cols: u16,
    rows: u16,
}

struct PendingResize {
    session_id: u32,
    cols: u16,
    rows: u16,
    at: Instant,
}

struct TerminalWindow {
    client: Arc<crate::account::client::AuthenticatedClient>,
    alias: String,
    handle: Handle,
    sidebar_open: bool,
    default_elevated: bool,
    font_size: f32,
    password: String,
    password_focus: bool,
    was_unlock_pending: bool,
    ime_preedit: String,
    rename_target: Option<RenameDialog>,
    kill_target: Option<KillConfirmDialog>,
    last_grid: (u16, u16),
    pending_resize: Option<PendingResize>,
    selecting: bool,
    mouse_pressed: Option<MouseButton>,
    last_mouse_cell: Option<(usize, usize)>,
    last_click: Option<(Instant, usize, usize, u8)>,
    blink_epoch: Instant,
}

impl Drop for TerminalWindow {
    fn drop(&mut self) {
        zeroize_string(&mut self.password);
        self.handle.close();
    }
}

fn zeroize_string(s: &mut String) {
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    s.clear();
}

impl crate::ui::App for TerminalWindow {
    fn ui(&mut self, ui: &mut egui::Ui) {
        if !self.client.is_active() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.handle.set_repaint_ctx(ui.ctx().clone());
        let snapshot = self.handle.snapshot();
        self.flush_pending_resize();

        // Top tab & utility bar (single crisp bottom border, zero 4-sided box clutter).
        let top_resp = egui::Panel::top("terminal-top-bar")
            .exact_size(TOP_BAR_HEIGHT)
            .frame(
                egui::Frame::new()
                    .fill(theme::SIDEBAR)
                    .inner_margin(egui::Margin::symmetric(10, 0)),
            )
            .show(ui, |ui| {
                self.draw_top_bar(ui, &snapshot);
            });
        ui.painter().hline(
            top_resp.response.rect.x_range(),
            top_resp.response.rect.bottom() - 0.5,
            Stroke::new(1.0, theme::LINE),
        );

        // Optional error banner.
        if let Some(err) = &snapshot.error {
            egui::Panel::top("terminal-error-bar")
                .frame(
                    egui::Frame::new()
                        .fill(Color32::from_rgb(66, 28, 33))
                        .inner_margin(egui::Margin::symmetric(12, 6))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(130, 50, 58))),
                )
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(err)
                                .color(Color32::from_rgb(255, 210, 214))
                                .small(),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("关闭").clicked() {
                                let _ = self.handle.send(Command::ClearNotice);
                            }
                        });
                    });
                });
        }

        // Collapsible left session sidebar (single crisp right border).
        if self.sidebar_open {
            let side_resp = egui::Panel::left("terminal-sidebar")
                .exact_size(SIDEBAR_WIDTH)
                .resizable(false)
                .frame(
                    egui::Frame::new()
                        .fill(Color32::from_rgb(17, 21, 28))
                        .inner_margin(egui::Margin::same(10)),
                )
                .show(ui, |ui| {
                    self.draw_sidebar(ui, &snapshot);
                });
            ui.painter().vline(
                side_resp.response.rect.right() - 0.5,
                side_resp.response.rect.y_range(),
                Stroke::new(1.0, theme::LINE),
            );
        }

        // Central terminal surface.
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(rgb(DEFAULT_BG))
                    .inner_margin(egui::Margin::same(0)),
            )
            .show(ui, |ui| {
                self.draw_center(ui, &snapshot);
            });

        // Takeover confirmation modal.
        if let Some(request) = &snapshot.takeover {
            match crate::session::controller::takeover::confirmation(ui.ctx(), &request.device) {
                Some(true) => {
                    let _ = self.handle.send(Command::Takeover(
                        request.id,
                        crate::session::controller::takeover::Approval::confirmed(&request.device),
                    ));
                }
                Some(false) => {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                None => {}
            }
        }

        // Lock-screen unlock modal.
        if let Phase::Locked { error } = &snapshot.phase {
            self.draw_unlock_modal(ui.ctx(), error.as_deref(), snapshot.unlock_pending);
        } else if !self.password.is_empty() {
            zeroize_string(&mut self.password);
            self.password_focus = true;
        }

        // Rename & kill confirmation modals.
        self.draw_rename_modal(ui.ctx());
        self.draw_kill_confirm_modal(ui.ctx(), &snapshot);

        // Gentle repaint cadence for cursor blink & resize debounce.
        let repaint_interval = if self.pending_resize.is_some() {
            Duration::from_millis(30)
        } else {
            Duration::from_millis(500)
        };
        ui.ctx().request_repaint_after(repaint_interval);
    }
}

impl TerminalWindow {
    fn flush_pending_resize(&mut self) {
        let should_send = self
            .pending_resize
            .as_ref()
            .is_some_and(|p| p.at.elapsed() >= RESIZE_DEBOUNCE);
        if should_send {
            if let Some(p) = self.pending_resize.take() {
                let _ = self.handle.send(Command::Resize {
                    session_id: p.session_id,
                    cols: p.cols,
                    rows: p.rows,
                });
            }
        }
    }

    fn measure_grid(&self, ui: &egui::Ui, rect: Rect) -> GridMetrics {
        let font_id = FontId::monospace(self.font_size);
        let painter = ui.painter();
        let cell_w = painter
            .layout_no_wrap("M".into(), font_id.clone(), Color32::WHITE)
            .size()
            .x
            .max(6.0);
        // Measure actual rasterized glyph bounds (ascender + cap + descender) instead of relying
        // on raw font row_height, because Consolas/epaint places line_gap at the bottom of the row.
        let sample = painter.layout_no_wrap("lMgy".into(), font_id.clone(), Color32::WHITE);
        let glyph_bounds = sample.mesh_bounds;
        let (glyph_top, glyph_bottom, glyph_center_y) = if glyph_bounds.is_positive() {
            (
                glyph_bounds.top(),
                glyph_bounds.bottom(),
                glyph_bounds.center().y,
            )
        } else {
            let row_h = sample.size().y.max(self.font_size);
            (0.0, row_h, row_h * 0.5)
        };
        let glyph_h = (glyph_bottom - glyph_top).max(1.0);
        let cell_h = (self.font_size * 1.32)
            .round()
            .max((glyph_h + 4.0).ceil())
            .max(12.0);
        let min_offset = -glyph_top;
        let max_offset = (cell_h - glyph_bottom).max(min_offset);
        let text_y_offset = (cell_h * 0.5 - glyph_center_y)
            .round()
            .clamp(min_offset, max_offset);
        let underline_y_offset = (text_y_offset + glyph_bottom + 0.5).clamp(1.0, cell_h - 1.0);

        let inner_w = (rect.width() - 16.0 - SCROLLBAR_STRIP_W).max(cell_w * 20.0);
        let inner_h = (rect.height() - 16.0).max(cell_h * 5.0);
        let cols = ((inner_w / cell_w).floor() as u16).clamp(20, 400);
        let rows = ((inner_h / cell_h).floor() as u16).clamp(5, 160);
        GridMetrics {
            font_id,
            cell_w,
            cell_h,
            text_y_offset,
            underline_y_offset,
            cols,
            rows,
        }
    }

    fn can_elevate(&self, snapshot: &Snapshot) -> bool {
        snapshot.native_enhanced && snapshot.elevation_allowed && snapshot.elevation_available
    }

    fn effective_default_elevated(&self, snapshot: &Snapshot) -> bool {
        self.default_elevated && self.can_elevate(snapshot)
    }

    fn draw_elevation_toggle(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        if !snapshot.native_enhanced {
            return;
        }
        let can_elevate = self.can_elevate(snapshot);
        let reason = snapshot
            .elevation_reason
            .as_deref()
            .unwrap_or("当前无法启用管理员权限终端");
        ui.add_enabled_ui(can_elevate, |ui| {
            let mut checked = self.default_elevated && can_elevate;
            let text_color = if checked { theme::AMBER } else { theme::MUTED };
            let resp = ui
                .checkbox(
                    &mut checked,
                    RichText::new("默认以管理员身份")
                        .size(11.5)
                        .color(text_color),
                )
                .on_hover_text("开启后，新建终端与 Ctrl+Shift+T 将默认以管理员权限启动")
                .on_disabled_hover_text(reason);
            if can_elevate && resp.changed() {
                self.default_elevated = checked;
            }
        });
    }

    fn shell_choices(&self, snapshot: &Snapshot) -> Vec<ShellOption> {
        if !snapshot.available_shells.is_empty() {
            return snapshot.available_shells.clone();
        }
        if snapshot.remote_platform == 1 {
            vec![
                ShellOption {
                    id: "powershell".into(),
                    label: "Windows PowerShell".into(),
                },
                ShellOption {
                    id: "cmd".into(),
                    label: "命令提示符 (CMD)".into(),
                },
            ]
        } else {
            vec![ShellOption {
                id: String::new(),
                label: "默认 Shell".into(),
            }]
        }
    }

    fn draw_top_bar(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        let ready = matches!(snapshot.phase, Phase::Ready);
        let (cols, rows) = self.last_grid;
        let shells = self.shell_choices(snapshot);
        let bar_w = ui.available_width();

        ui.allocate_ui_with_layout(
            vec2(bar_w, TOP_BAR_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.spacing_mut().interact_size = vec2(24.0, 28.0);
                ui.spacing_mut().button_padding = vec2(10.0, 3.0);

                // Compact sidebar toggle pill with crisp vector 3-bar icon.
                let toggle_fill = if self.sidebar_open {
                    Color32::from_rgb(31, 43, 60)
                } else {
                    Color32::from_rgb(23, 28, 37)
                };
                let toggle_stroke = if self.sidebar_open {
                    Stroke::new(1.0, Color32::from_rgb(58, 92, 134))
                } else {
                    Stroke::new(1.0, theme::LINE)
                };
                let (toggle_rect, sidebar_btn) =
                    ui.allocate_exact_size(vec2(64.0, 28.0), Sense::click());
                let toggle_bg = if sidebar_btn.hovered() {
                    Color32::from_rgb(38, 52, 72)
                } else {
                    toggle_fill
                };
                let painter = ui.painter();
                painter.rect(
                    toggle_rect,
                    5.0,
                    toggle_bg,
                    toggle_stroke,
                    StrokeKind::Inside,
                );
                let icon_color = if self.sidebar_open {
                    theme::TEXT
                } else {
                    theme::MUTED
                };
                paint_menu_icon(
                    painter,
                    Pos2::new(toggle_rect.left() + 14.0, toggle_rect.center().y),
                    icon_color,
                );
                painter.text(
                    Pos2::new(toggle_rect.left() + 26.0, toggle_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    "会话",
                    FontId::proportional(12.0),
                    icon_color,
                );
                let sidebar_btn = sidebar_btn.on_hover_text(if self.sidebar_open {
                    "收起会话侧边栏"
                } else {
                    "展开会话侧边栏"
                });
                if sidebar_btn.clicked() {
                    self.sidebar_open = !self.sidebar_open;
                }

                // Tab strip + new-tab + shell-picker dropdown (fixed 28px row, zero staircase).
                let right_reserve = if ready && snapshot.active_tab.is_some() {
                    330.0
                } else {
                    218.0
                };
                let tabs_width = (ui.available_width() - right_reserve).max(140.0);
                ui.allocate_ui_with_layout(
                    vec2(tabs_width, TOP_BAR_HEIGHT),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        egui::ScrollArea::horizontal()
                            .id_salt("terminal-tabs-scroll")
                            .auto_shrink([false, false])
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                            )
                            .show(ui, |ui| {
                                ui.horizontal_centered(|ui| {
                                    ui.set_min_height(TOP_BAR_HEIGHT);
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    for tab in &snapshot.tabs {
                                        self.draw_tab_pill(
                                            ui,
                                            tab,
                                            snapshot.active_tab == Some(tab.session_id),
                                        );
                                    }
                                    if ready {
                                        // Crisp vector '+' button.
                                        let (plus_rect, plus_resp) = ui
                                            .allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                                        let plus_fill = if plus_resp.hovered() {
                                            Color32::from_rgb(36, 44, 58)
                                        } else {
                                            Color32::from_rgb(24, 30, 40)
                                        };
                                        ui.painter().rect(
                                            plus_rect,
                                            5.0,
                                            plus_fill,
                                            Stroke::new(1.0, theme::LINE),
                                            StrokeKind::Inside,
                                        );
                                        paint_plus_icon(
                                            ui.painter(),
                                            plus_rect.center(),
                                            4.5,
                                            theme::TEXT,
                                        );
                                        let default_elevated =
                                            self.effective_default_elevated(snapshot);
                                        let can_elevate = self.can_elevate(snapshot);
                                        let plus_resp =
                                            plus_resp.on_hover_text(if default_elevated {
                                                "新建默认管理员终端 (Ctrl+Shift+T)"
                                            } else {
                                                "新建默认终端 (Ctrl+Shift+T)"
                                            });
                                        if plus_resp.clicked() {
                                            let _ = self.handle.send(Command::OpenNew {
                                                shell: String::new(),
                                                name: String::new(),
                                                cols,
                                                rows,
                                                elevated: default_elevated,
                                            });
                                        }

                                        // Crisp vector chevron dropdown button (zero missing glyph tofu).
                                        let (pick_rect, picker_resp) = ui
                                            .allocate_exact_size(vec2(24.0, 28.0), Sense::click());
                                        let pick_fill = if picker_resp.hovered() {
                                            Color32::from_rgb(36, 44, 58)
                                        } else {
                                            Color32::from_rgb(24, 30, 40)
                                        };
                                        ui.painter().rect(
                                            pick_rect,
                                            5.0,
                                            pick_fill,
                                            Stroke::new(1.0, theme::LINE),
                                            StrokeKind::Inside,
                                        );
                                        paint_chevron_down(
                                            ui.painter(),
                                            pick_rect.center(),
                                            theme::MUTED,
                                        );
                                        let picker_resp =
                                            picker_resp.on_hover_text("选择 Shell 类型新建终端");
                                        egui::Popup::from_toggle_button_response(&picker_resp)
                                            .close_behavior(
                                                egui::PopupCloseBehavior::CloseOnClickOutside,
                                            )
                                            .show(|ui| {
                                                ui.set_min_width(228.0);
                                                ui.spacing_mut().item_spacing.y = 4.0;
                                                ui.label(
                                                    RichText::new("新建终端配置文件")
                                                        .size(11.5)
                                                        .color(theme::MUTED),
                                                );
                                                if snapshot.native_enhanced {
                                                    self.draw_elevation_toggle(ui, snapshot);
                                                }
                                                ui.separator();
                                                let cur_default =
                                                    self.effective_default_elevated(snapshot);
                                                for (idx, opt) in shells.iter().enumerate() {
                                                    let title = if idx == 0 {
                                                        format!("{}（默认）", opt.label)
                                                    } else {
                                                        opt.label.clone()
                                                    };
                                                    ui.horizontal(|ui| {
                                                        let main_w =
                                                            if can_elevate { 162.0 } else { 216.0 };
                                                        if ui
                                                            .add(
                                                                egui::Button::new(
                                                                    RichText::new(title).size(12.5),
                                                                )
                                                                .frame(false)
                                                                .min_size(vec2(main_w, 24.0)),
                                                            )
                                                            .clicked()
                                                        {
                                                            let _ = self.handle.send(
                                                                Command::OpenNew {
                                                                    shell: opt.id.clone(),
                                                                    name: String::new(),
                                                                    cols,
                                                                    rows,
                                                                    elevated: cur_default,
                                                                },
                                                            );
                                                            ui.close();
                                                        }
                                                        if can_elevate {
                                                            let alt_elevated = !cur_default;
                                                            let alt_label = if alt_elevated {
                                                                "管理员"
                                                            } else {
                                                                "普通"
                                                            };
                                                            let alt_color = if alt_elevated {
                                                                theme::AMBER
                                                            } else {
                                                                theme::MUTED
                                                            };
                                                            if ui
                                                                .add(
                                                                    egui::Button::new(
                                                                        RichText::new(alt_label)
                                                                            .size(11.0)
                                                                            .color(alt_color),
                                                                    )
                                                                    .fill(Color32::from_rgb(
                                                                        31, 38, 49,
                                                                    ))
                                                                    .stroke(Stroke::new(
                                                                        1.0,
                                                                        theme::LINE,
                                                                    ))
                                                                    .corner_radius(4.0)
                                                                    .min_size(vec2(46.0, 22.0)),
                                                                )
                                                                .on_hover_text(if alt_elevated {
                                                                    format!(
                                                                        "以管理员权限新建 {}",
                                                                        opt.label
                                                                    )
                                                                } else {
                                                                    format!(
                                                                        "以普通权限新建 {}",
                                                                        opt.label
                                                                    )
                                                                })
                                                                .clicked()
                                                            {
                                                                let _ = self.handle.send(
                                                                    Command::OpenNew {
                                                                        shell: opt.id.clone(),
                                                                        name: String::new(),
                                                                        cols,
                                                                        rows,
                                                                        elevated: alt_elevated,
                                                                    },
                                                                );
                                                                ui.close();
                                                            }
                                                        }
                                                    });
                                                }
                                            });
                                    }
                                });
                            });
                    },
                );

                // Right utility actions (exact 28px height matching left controls).
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.spacing_mut().button_padding = vec2(8.0, 3.0);

                    // Connection status pill with vector-painted status dot.
                    match &snapshot.phase {
                        Phase::Ready => {
                            let status_text = if snapshot.native_enhanced {
                                "已连接 · 增强"
                            } else {
                                "已连接"
                            };
                            let tip = if snapshot.native_enhanced {
                                "双方均为 OpenUUYC：已启用 512KB 历史回滚、Shell 自动发现与标题同步"
                            } else {
                                "已连接（官方兼容模式，支持滚轮与 Alt-Screen 鼠标穿透）"
                            };
                            draw_status_badge(ui, theme::GREEN, status_text).on_hover_text(tip);
                        }
                        Phase::Connecting | Phase::CheckingEnv => {
                            draw_status_badge(ui, theme::AMBER, "连接中");
                        }
                        Phase::Locked { .. } => {
                            draw_status_badge(ui, theme::AMBER, "已锁屏");
                        }
                        Phase::Disconnected(_) => {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("重连").size(12.0))
                                        .fill(Color32::from_rgb(31, 43, 60))
                                        .stroke(Stroke::new(1.0, Color32::from_rgb(58, 92, 134)))
                                        .corner_radius(5.0)
                                        .min_size(vec2(44.0, 28.0)),
                                )
                                .clicked()
                            {
                                let _ = self.handle.send(Command::Retry);
                            }
                            draw_status_badge(ui, theme::RED, "已断开");
                        }
                    }

                    paint_bar_divider(ui);

                    // Font zoom controls (exact 26x28px matching top bar).
                    let (zi_rect, zi_resp) =
                        ui.allocate_exact_size(vec2(26.0, 28.0), Sense::click());
                    let zi_fill = if zi_resp.hovered() {
                        Color32::from_rgb(36, 44, 58)
                    } else {
                        Color32::from_rgb(24, 30, 40)
                    };
                    ui.painter().rect(
                        zi_rect,
                        5.0,
                        zi_fill,
                        Stroke::new(1.0, theme::LINE),
                        StrokeKind::Inside,
                    );
                    paint_plus_icon(ui.painter(), zi_rect.center(), 4.0, theme::TEXT);
                    if zi_resp.on_hover_text("增大字号 (Ctrl + +)").clicked() {
                        self.font_size = (self.font_size + 1.0).min(MAX_FONT_SIZE);
                    }

                    let (sz_rect, sz_resp) =
                        ui.allocate_exact_size(vec2(22.0, 28.0), Sense::hover());
                    ui.painter().text(
                        sz_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("{:.0}", self.font_size),
                        FontId::proportional(12.0),
                        theme::MUTED,
                    );
                    sz_resp.on_hover_text("当前终端字号 (Ctrl + 0 重置)");

                    let (zo_rect, zo_resp) =
                        ui.allocate_exact_size(vec2(26.0, 28.0), Sense::click());
                    let zo_fill = if zo_resp.hovered() {
                        Color32::from_rgb(36, 44, 58)
                    } else {
                        Color32::from_rgb(24, 30, 40)
                    };
                    ui.painter().rect(
                        zo_rect,
                        5.0,
                        zo_fill,
                        Stroke::new(1.0, theme::LINE),
                        StrokeKind::Inside,
                    );
                    ui.painter().hline(
                        (zo_rect.center().x - 4.0)..=(zo_rect.center().x + 4.0),
                        zo_rect.center().y,
                        Stroke::new(1.5, theme::TEXT),
                    );
                    if zo_resp.on_hover_text("减小字号 (Ctrl + -)").clicked() {
                        self.font_size = (self.font_size - 1.0).max(MIN_FONT_SIZE);
                    }

                    // Active tab quick actions (exact 28px height).
                    if ready && let Some(active_id) = snapshot.active_tab {
                        paint_bar_divider(ui);
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Ctrl+C").size(12.0))
                                    .fill(Color32::from_rgb(24, 30, 40))
                                    .stroke(Stroke::new(1.0, theme::LINE))
                                    .corner_radius(5.0)
                                    .min_size(vec2(54.0, 28.0)),
                            )
                            .on_hover_text("向当前终端发送中断信号 (SIGINT)")
                            .clicked()
                        {
                            let _ = self.handle.send(Command::Signal {
                                session_id: active_id,
                                sig: "SIGINT".into(),
                            });
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new("清屏").size(12.0))
                                    .fill(Color32::from_rgb(24, 30, 40))
                                    .stroke(Stroke::new(1.0, theme::LINE))
                                    .corner_radius(5.0)
                                    .min_size(vec2(44.0, 28.0)),
                            )
                            .on_hover_text("清空当前终端显示区域")
                            .clicked()
                        {
                            if let Some(tab) =
                                snapshot.tabs.iter().find(|t| t.session_id == active_id)
                            {
                                tab.runtime
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .emulator
                                    .clear_screen();
                            }
                        }
                    }
                });
            },
        );
    }

    fn draw_tab_pill(&mut self, ui: &mut egui::Ui, tab: &TabInfo, active: bool) {
        let font_id = FontId::proportional(12.5);
        let text_color = if active { theme::TEXT } else { theme::MUTED };
        let display_name = if tab.elevated {
            format!("[管] {}", tab.name)
        } else {
            tab.name.clone()
        };
        let measured_w = ui
            .painter()
            .layout_no_wrap(display_name.clone(), font_id.clone(), text_color)
            .size()
            .x;
        let label_w = measured_w.clamp(38.0, 140.0);
        // Left pad(10) + dot(6) + gap(6) + label + gap(6) + close(18) + right pad(6)
        let tab_w = (label_w + 52.0).clamp(92.0, 198.0);
        let (tab_rect, _) = ui.allocate_exact_size(vec2(tab_w, 28.0), Sense::hover());

        let close_rect = Rect::from_center_size(
            Pos2::new(tab_rect.right() - 14.0, tab_rect.center().y),
            vec2(18.0, 18.0),
        );
        let body_rect = Rect::from_min_max(
            tab_rect.min,
            Pos2::new(close_rect.left() - 2.0, tab_rect.max.y),
        );

        let body_resp = ui.interact(
            body_rect,
            ui.id().with(("term-tab-body", tab.session_id)),
            Sense::click(),
        );
        let close_resp = ui.interact(
            close_rect,
            ui.id().with(("term-tab-close", tab.session_id)),
            Sense::click(),
        );

        let fill = if active {
            rgb(DEFAULT_BG)
        } else if body_resp.hovered() || close_resp.hovered() {
            Color32::from_rgb(28, 34, 45)
        } else {
            Color32::from_rgb(21, 26, 34)
        };
        let stroke = if active {
            Stroke::new(1.0, Color32::from_rgb(64, 98, 142))
        } else {
            Stroke::new(1.0, theme::LINE)
        };
        let dot_color = if tab.exited.is_some() {
            theme::MUTED
        } else if tab.unread || tab.elevated {
            theme::AMBER
        } else {
            theme::GREEN
        };

        let painter = ui.painter();
        painter.rect(tab_rect, 5.0, fill, stroke, StrokeKind::Inside);
        if active {
            painter.hline(
                (tab_rect.left() + 5.0)..=(tab_rect.right() - 5.0),
                tab_rect.top() + 1.0,
                Stroke::new(
                    2.0,
                    if tab.elevated {
                        theme::AMBER
                    } else {
                        theme::ACCENT
                    },
                ),
            );
        }
        // Vertically centered crisp vector dot.
        painter.circle_filled(
            Pos2::new(tab_rect.left() + 12.0, tab_rect.center().y),
            3.0,
            dot_color,
        );
        // Clipped vertically centered label.
        let text_clip = Rect::from_min_max(
            Pos2::new(tab_rect.left() + 20.0, tab_rect.top()),
            Pos2::new(close_rect.left() - 3.0, tab_rect.bottom()),
        );
        ui.painter_at(text_clip).text(
            Pos2::new(text_clip.left(), tab_rect.center().y),
            egui::Align2::LEFT_CENTER,
            &display_name,
            font_id,
            text_color,
        );

        // Vector 'x' close button with hover background.
        if close_resp.hovered() {
            painter.rect_filled(
                close_rect,
                3.0,
                Color32::from_rgba_unmultiplied(255, 255, 255, 22),
            );
        }
        paint_cross_icon(
            painter,
            close_rect.center(),
            3.5,
            if close_resp.hovered() {
                theme::TEXT
            } else {
                theme::MUTED
            },
        );

        let perm_tag = if tab.elevated { " · 管理员" } else { "" };
        let tip = match (
            &tab.shell_label,
            tab.title
                .as_deref()
                .filter(|t| !is_redundant_shell_path_title(t)),
        ) {
            (Some(sh), Some(t)) if !t.is_empty() && t != tab.name.as_str() => {
                format!("{} ({sh}{perm_tag})\n{t}\n双击可重命名", tab.name)
            }
            (Some(sh), _) => format!("{} ({sh}{perm_tag})\n双击可重命名", tab.name),
            (None, Some(t)) if !t.is_empty() && t != tab.name.as_str() => {
                format!("{}{perm_tag}\n{t}\n双击可重命名", tab.name)
            }
            _ => format!("{}{perm_tag}\n双击可重命名", tab.name),
        };
        let body_resp = body_resp.on_hover_text(tip);
        if body_resp.clicked() {
            let _ = self.handle.send(Command::SelectTab(tab.session_id));
        }
        if body_resp.double_clicked() && tab.exited.is_none() {
            self.rename_target = Some(RenameDialog {
                session_id: tab.session_id,
                name: tab.name.clone(),
                focus: true,
            });
        }
        if close_resp
            .on_hover_text("关闭标签页（远端会话继续在后台运行）")
            .clicked()
        {
            let _ = self.handle.send(Command::DetachTab(tab.session_id));
        }

        body_resp.context_menu(|ui| {
            if tab.exited.is_none() && ui.button("重命名会话").clicked() {
                self.rename_target = Some(RenameDialog {
                    session_id: tab.session_id,
                    name: tab.name.clone(),
                    focus: true,
                });
                ui.close();
            }
            if ui.button("分离标签页（后台保持）").clicked() {
                let _ = self.handle.send(Command::DetachTab(tab.session_id));
                ui.close();
            }
            if ui
                .button(RichText::new("终止远端会话").color(theme::RED))
                .clicked()
            {
                self.kill_target = Some(KillConfirmDialog {
                    session_id: tab.session_id,
                    name: tab.name.clone(),
                    running: tab.exited.is_none(),
                });
                ui.close();
            }
        });
    }

    fn draw_sidebar(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        let ready = matches!(snapshot.phase, Phase::Ready);
        let (cols, rows) = self.last_grid;
        let shells = self.shell_choices(snapshot);
        ui.spacing_mut().interact_size = vec2(24.0, 24.0);
        ui.spacing_mut().button_padding = vec2(8.0, 3.0);

        // Header row (vertically centered title + compact 24px Refresh button).
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), 26.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(RichText::new("远端会话").strong().size(13.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().button_padding = vec2(8.0, 2.0);
                    if ui
                        .add_enabled(
                            ready,
                            egui::Button::new(RichText::new("刷新").size(11.5))
                                .fill(Color32::from_rgb(26, 32, 42))
                                .stroke(Stroke::new(1.0, theme::LINE))
                                .corner_radius(4.0)
                                .min_size(vec2(42.0, 24.0)),
                        )
                        .clicked()
                    {
                        let _ = self.handle.send(Command::RefreshSessions);
                    }
                });
            },
        );
        ui.add_space(6.0);

        // Quick-create shell bar.
        if ready {
            let full_w = ui.available_width();
            let default_elevated = self.effective_default_elevated(snapshot);
            let can_elevate = self.can_elevate(snapshot);
            if shells.len() == 2 {
                let half = ((full_w - 6.0) / 2.0).max(80.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for opt in &shells {
                        let short = short_shell_button_label(opt);
                        let label = if default_elevated {
                            format!("+ {short} (管)")
                        } else {
                            format!("+ {short}")
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(label).size(12.0))
                                    .fill(Color32::from_rgb(26, 33, 44))
                                    .stroke(Stroke::new(
                                        1.0,
                                        if default_elevated {
                                            theme::AMBER
                                        } else {
                                            theme::LINE
                                        },
                                    ))
                                    .corner_radius(5.0)
                                    .min_size(vec2(half, 28.0)),
                            )
                            .on_hover_text(if default_elevated {
                                format!("以管理员身份新建 {}", opt.label)
                            } else {
                                format!("新建 {}", opt.label)
                            })
                            .clicked()
                        {
                            let _ = self.handle.send(Command::OpenNew {
                                shell: opt.id.clone(),
                                name: String::new(),
                                cols,
                                rows,
                                elevated: default_elevated,
                            });
                        }
                    }
                });
            } else if shells.len() > 2 {
                // Native OpenUUYC host with multiple discovered shells (e.g. PS7, PS, CMD, Git Bash, WSL).
                let main_w = (full_w - 34.0).max(120.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let def = &shells[0];
                    let def_label = if default_elevated {
                        format!("+ {} (管理员)", short_shell_button_label(def))
                    } else {
                        format!("+ {}", short_shell_button_label(def))
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(def_label).size(12.0))
                                .fill(Color32::from_rgb(28, 38, 52))
                                .stroke(Stroke::new(
                                    1.0,
                                    if default_elevated {
                                        theme::AMBER
                                    } else {
                                        Color32::from_rgb(56, 86, 126)
                                    },
                                ))
                                .corner_radius(5.0)
                                .min_size(vec2(main_w, 28.0)),
                        )
                        .on_hover_text(if default_elevated {
                            format!("以管理员身份新建默认 {}", def.label)
                        } else {
                            format!("新建默认 {}", def.label)
                        })
                        .clicked()
                    {
                        let _ = self.handle.send(Command::OpenNew {
                            shell: def.id.clone(),
                            name: String::new(),
                            cols,
                            rows,
                            elevated: default_elevated,
                        });
                    }
                    let (more_rect, more_btn) =
                        ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                    let more_fill = if more_btn.hovered() {
                        Color32::from_rgb(36, 44, 58)
                    } else {
                        Color32::from_rgb(26, 33, 44)
                    };
                    ui.painter().rect(
                        more_rect,
                        5.0,
                        more_fill,
                        Stroke::new(1.0, theme::LINE),
                        StrokeKind::Inside,
                    );
                    paint_chevron_down(ui.painter(), more_rect.center(), theme::TEXT);
                    let more_btn = more_btn.on_hover_text("选择其他已检测 Shell");
                    egui::Popup::from_toggle_button_response(&more_btn)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .show(|ui| {
                            ui.set_min_width(220.0);
                            ui.spacing_mut().item_spacing.y = 3.0;
                            for opt in &shells {
                                ui.horizontal(|ui| {
                                    let main_w = if can_elevate { 154.0 } else { 208.0 };
                                    if ui
                                        .add(
                                            egui::Button::new(RichText::new(&opt.label).size(12.5))
                                                .frame(false)
                                                .min_size(vec2(main_w, 24.0)),
                                        )
                                        .clicked()
                                    {
                                        let _ = self.handle.send(Command::OpenNew {
                                            shell: opt.id.clone(),
                                            name: String::new(),
                                            cols,
                                            rows,
                                            elevated: default_elevated,
                                        });
                                        ui.close();
                                    }
                                    if can_elevate {
                                        let alt_elevated = !default_elevated;
                                        let alt_label =
                                            if alt_elevated { "管理员" } else { "普通" };
                                        let alt_color = if alt_elevated {
                                            theme::AMBER
                                        } else {
                                            theme::MUTED
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new(alt_label)
                                                        .size(11.0)
                                                        .color(alt_color),
                                                )
                                                .fill(Color32::from_rgb(31, 38, 49))
                                                .stroke(Stroke::new(1.0, theme::LINE))
                                                .corner_radius(4.0)
                                                .min_size(vec2(46.0, 22.0)),
                                            )
                                            .clicked()
                                        {
                                            let _ = self.handle.send(Command::OpenNew {
                                                shell: opt.id.clone(),
                                                name: String::new(),
                                                cols,
                                                rows,
                                                elevated: alt_elevated,
                                            });
                                            ui.close();
                                        }
                                    }
                                });
                            }
                        });
                });
            } else if let Some(opt) = shells.first() {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(if default_elevated {
                                "+ 新建管理员会话"
                            } else {
                                "+ 新建会话"
                            })
                            .size(12.0),
                        )
                        .fill(Color32::from_rgb(26, 33, 44))
                        .stroke(Stroke::new(
                            1.0,
                            if default_elevated {
                                theme::AMBER
                            } else {
                                theme::LINE
                            },
                        ))
                        .corner_radius(5.0)
                        .min_size(vec2(full_w, 26.0)),
                    )
                    .clicked()
                {
                    let _ = self.handle.send(Command::OpenNew {
                        shell: opt.id.clone(),
                        name: String::new(),
                        cols,
                        rows,
                        elevated: default_elevated,
                    });
                }
            }
            if snapshot.native_enhanced {
                ui.add_space(4.0);
                self.draw_elevation_toggle(ui, snapshot);
            }
            ui.add_space(6.0);
        }

        ui.separator();
        ui.add_space(6.0);

        let footer_h = 26.0;
        let list_height = (ui.available_height() - footer_h).max(80.0);
        egui::ScrollArea::vertical()
            .id_salt("terminal-session-list")
            .max_height(list_height)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                if snapshot.sessions.is_empty() {
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(if ready {
                            "暂无远端终端会话"
                        } else {
                            "连接就绪后将显示远端会话"
                        })
                        .small()
                        .color(theme::MUTED),
                    );
                    return;
                }

                for session in &snapshot.sessions {
                    let running = session.is_running();
                    let is_active = snapshot.active_tab == Some(session.session_id);
                    let is_open_tab = snapshot
                        .tabs
                        .iter()
                        .any(|t| t.session_id == session.session_id);
                    let native_meta = snapshot.native_meta.get(&session.session_id);
                    let session_elevated = native_meta.is_some_and(|m| m.elevated);
                    let shell_text = native_meta
                        .and_then(|m| m.shell_label.as_deref())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| shell_badge(&session.shell));
                    let osc_title = native_meta.and_then(|m| m.title.as_deref()).filter(|t| {
                        !t.is_empty()
                            && *t != session.name.as_str()
                            && !is_redundant_shell_path_title(t)
                    });

                    let row_fill = if is_active {
                        Color32::from_rgb(29, 43, 62)
                    } else {
                        Color32::from_rgb(23, 28, 37)
                    };
                    let row_stroke = if is_active {
                        Stroke::new(1.0, theme::ACCENT)
                    } else {
                        Stroke::new(1.0, theme::LINE)
                    };

                    // IMPORTANT: No outer `.interact(Sense::click())` overlay so action buttons
                    // inside the card always receive clicks reliably.
                    egui::Frame::new()
                        .fill(row_fill)
                        .stroke(row_stroke)
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(9, 7))
                        .show(ui, |ui| {
                            let inner_w = ui.available_width();

                            // Row 1: vertically centered status dot + title (left) + Rename & Kill buttons (right).
                            let actions_w = if running { 82.0 } else { 40.0 };
                            let name_w = (inner_w - actions_w - 6.0).max(56.0);
                            ui.allocate_ui_with_layout(
                                vec2(inner_w, 24.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    // Clickable session title area (Label avoids Button's vertical padding offset).
                                    ui.allocate_ui_with_layout(
                                        vec2(name_w, 24.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let (dot_rect, _) = ui.allocate_exact_size(
                                                vec2(8.0, 24.0),
                                                Sense::hover(),
                                            );
                                            ui.painter().circle_filled(
                                                dot_rect.center(),
                                                3.2,
                                                if !running {
                                                    theme::MUTED
                                                } else if session_elevated {
                                                    theme::AMBER
                                                } else {
                                                    theme::GREEN
                                                },
                                            );
                                            let title_btn = ui
                                                .add(
                                                    egui::Label::new(
                                                        RichText::new(&session.name)
                                                            .size(13.0)
                                                            .strong()
                                                            .color(if running {
                                                                theme::TEXT
                                                            } else {
                                                                theme::MUTED
                                                            }),
                                                    )
                                                    .truncate()
                                                    .sense(Sense::click()),
                                                )
                                                .on_hover_text(if is_active {
                                                    "当前活动会话（双击可重命名）"
                                                } else if is_open_tab {
                                                    "点击切换到该标签页"
                                                } else if running {
                                                    "点击附加到此后台会话"
                                                } else {
                                                    "点击重新启动此会话"
                                                });
                                            if title_btn.clicked() && ready {
                                                let _ = self.handle.send(Command::Attach {
                                                    session_id: session.session_id,
                                                    cols,
                                                    rows,
                                                });
                                            }
                                            if title_btn.double_clicked() && running && ready {
                                                self.rename_target = Some(RenameDialog {
                                                    session_id: session.session_id,
                                                    name: session.name.clone(),
                                                    focus: true,
                                                });
                                            }
                                        },
                                    );

                                    // Independent right-aligned compact action buttons (22px height, flush right).
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0;
                                            ui.spacing_mut().interact_size = vec2(22.0, 22.0);
                                            ui.spacing_mut().button_padding = vec2(7.0, 2.0);
                                            let kill_btn = ui
                                                .add_enabled(
                                                    ready,
                                                    egui::Button::new(
                                                        RichText::new("终止")
                                                            .size(11.0)
                                                            .color(theme::RED),
                                                    )
                                                    .fill(Color32::from_rgb(48, 25, 30))
                                                    .stroke(Stroke::new(
                                                        1.0,
                                                        Color32::from_rgb(94, 42, 49),
                                                    ))
                                                    .corner_radius(4.0)
                                                    .min_size(vec2(38.0, 22.0)),
                                                )
                                                .on_hover_text("终止远端进程并移除会话");
                                            if kill_btn.clicked() {
                                                self.kill_target = Some(KillConfirmDialog {
                                                    session_id: session.session_id,
                                                    name: session.name.clone(),
                                                    running,
                                                });
                                            }

                                            if running {
                                                let rename_btn = ui
                                                    .add_enabled(
                                                        ready,
                                                        egui::Button::new(
                                                            RichText::new("改名")
                                                                .size(11.0)
                                                                .color(theme::TEXT),
                                                        )
                                                        .fill(Color32::from_rgb(31, 38, 49))
                                                        .stroke(Stroke::new(1.0, theme::LINE))
                                                        .corner_radius(4.0)
                                                        .min_size(vec2(38.0, 22.0)),
                                                    )
                                                    .on_hover_text("重命名会话");
                                                if rename_btn.clicked() {
                                                    self.rename_target = Some(RenameDialog {
                                                        session_id: session.session_id,
                                                        name: session.name.clone(),
                                                        focus: true,
                                                    });
                                                }
                                            }
                                        },
                                    );
                                },
                            );

                            // Row 2: shell type + state (clicking also attaches/focuses).
                            ui.add_space(2.0);
                            let state_label = if running {
                                if is_active {
                                    "当前窗口"
                                } else if is_open_tab {
                                    "已打开"
                                } else {
                                    "后台运行"
                                }
                            } else {
                                "已退出"
                            };
                            let meta_text = if session_elevated {
                                format!("管理员 · {shell_text} · {state_label}")
                            } else {
                                format!("{shell_text} · {state_label}")
                            };
                            let meta_resp = ui.add(
                                egui::Label::new(RichText::new(meta_text).size(11.0).color(
                                    if session_elevated {
                                        theme::AMBER
                                    } else {
                                        theme::MUTED
                                    },
                                ))
                                .truncate()
                                .sense(Sense::click()),
                            );
                            if meta_resp.clicked() && ready {
                                let _ = self.handle.send(Command::Attach {
                                    session_id: session.session_id,
                                    cols,
                                    rows,
                                });
                            }

                            if let Some(title) = osc_title {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(title)
                                            .size(10.5)
                                            .color(theme::MUTED.gamma_multiply(0.8)),
                                    )
                                    .truncate(),
                                );
                            }
                        });
                }
            });

        // Footer.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), 18.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "{} · {} 个会话",
                                self.alias,
                                snapshot.sessions.len()
                            ))
                            .size(11.0)
                            .color(theme::MUTED),
                        )
                        .truncate(),
                    );
                },
            );
            ui.separator();
        });
    }

    fn draw_center(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        // Measure real canvas grid on every frame (including Connecting / CheckingEnv)
        // so initial auto-Open gets the exact window dimensions instead of hardcoded 120x40.
        let avail_rect = ui.available_rect_before_wrap();
        let measured = self.measure_grid(ui, avail_rect);
        self.last_grid = (measured.cols, measured.rows);
        self.handle.set_viewport_grid(measured.cols, measured.rows);

        match &snapshot.phase {
            Phase::Connecting | Phase::CheckingEnv => {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(120.0);
                        ui.spinner();
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new(if matches!(snapshot.phase, Phase::Connecting) {
                                format!("正在连接到 {} 的远程终端…", self.alias)
                            } else {
                                "正在检查被控端终端环境…".into()
                            })
                            .size(15.0),
                        );
                    });
                });
                return;
            }
            Phase::Disconnected(reason) => {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(120.0);
                        ui.label(RichText::new("远程终端未连接").size(17.0).strong());
                        ui.add_space(8.0);
                        ui.label(RichText::new(reason).color(theme::MUTED));
                        ui.add_space(16.0);
                        if ui.add(controls::primary("重新连接")).clicked() {
                            let _ = self.handle.send(Command::Retry);
                        }
                    });
                });
                return;
            }
            Phase::Locked { .. } => {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("被控端处于锁屏状态，请先验证登录密码以继续…")
                            .color(theme::MUTED),
                    );
                });
                return;
            }
            Phase::Ready => {}
        }

        let Some(active_id) = snapshot.active_tab else {
            let (cols, rows) = self.last_grid;
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(120.0);
                    ui.label(RichText::new("未打开终端标签页").size(16.0).strong());
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("可在左侧选择已有后台会话，或新建一个远程终端")
                            .color(theme::MUTED),
                    );
                    ui.add_space(14.0);
                    let default_elevated = self.effective_default_elevated(snapshot);
                    let btn_label = if default_elevated {
                        "新建管理员终端"
                    } else {
                        "新建终端"
                    };
                    if ui.add(controls::primary(btn_label)).clicked() {
                        let _ = self.handle.send(Command::OpenNew {
                            shell: String::new(),
                            name: String::new(),
                            cols,
                            rows,
                            elevated: default_elevated,
                        });
                    }
                });
            });
            return;
        };

        let Some(tab) = snapshot.tabs.iter().find(|t| t.session_id == active_id) else {
            return;
        };

        self.draw_terminal_canvas(ui, snapshot, tab);
    }

    fn draw_terminal_canvas(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, tab: &TabInfo) {
        let padding = 8.0;
        let outer_rect = ui.available_rect_before_wrap();
        let exited_code = tab.exited;
        let full_rect = if exited_code.is_some() {
            Rect::from_min_max(
                outer_rect.min,
                Pos2::new(
                    outer_rect.max.x,
                    (outer_rect.max.y - EXITED_BAR_HEIGHT).max(outer_rect.min.y + 40.0),
                ),
            )
        } else {
            outer_rect
        };

        let (history_size, mode) = {
            let rt = tab.runtime.lock().unwrap_or_else(|e| e.into_inner());
            (rt.emulator.history_size(), rt.emulator.mode())
        };
        let has_scrollbar = history_size > 0;
        let sb_w = if has_scrollbar {
            SCROLLBAR_STRIP_W
        } else {
            0.0
        };
        let canvas_hit_rect = Rect::from_min_max(
            full_rect.min,
            Pos2::new(
                (full_rect.max.x - sb_w).max(full_rect.min.x + 1.0),
                full_rect.max.y,
            ),
        );
        let scrollbar_rect = Rect::from_min_max(
            Pos2::new(canvas_hit_rect.max.x, full_rect.min.y + padding),
            Pos2::new(
                full_rect.max.x,
                (full_rect.max.y - padding).max(full_rect.min.y + padding + 1.0),
            ),
        );

        let response = ui.allocate_rect(canvas_hit_rect, Sense::click_and_drag());
        let canvas = Rect::from_min_max(
            Pos2::new(
                canvas_hit_rect.left() + padding,
                canvas_hit_rect.top() + padding,
            ),
            Pos2::new(
                (canvas_hit_rect.right() - padding).max(canvas_hit_rect.left() + padding + 1.0),
                (canvas_hit_rect.bottom() - padding).max(canvas_hit_rect.top() + padding + 1.0),
            ),
        );

        let grid = self.measure_grid(ui, full_rect);
        let cell_w = grid.cell_w;
        let cell_h = grid.cell_h;
        let cols = grid.cols;
        let rows = grid.rows;
        self.last_grid = (cols, rows);
        self.handle.set_viewport_grid(cols, rows);

        // Detect viewport resize & schedule debounced RESIZE frame.
        {
            let rt = tab.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if rt.emulator.cols() != cols || rt.emulator.rows() != rows {
                let already_queued = self.pending_resize.as_ref().is_some_and(|p| {
                    p.session_id == tab.session_id && p.cols == cols && p.rows == rows
                });
                if !already_queued {
                    self.pending_resize = Some(PendingResize {
                        session_id: tab.session_id,
                        cols,
                        rows,
                        at: Instant::now(),
                    });
                }
            }
        }

        let modal_open = self.rename_target.is_some()
            || self.kill_target.is_some()
            || ui.ctx().memory(|m| m.top_modal_layer().is_some())
            || egui::Popup::is_any_open(ui.ctx());

        // Sync OSC-52 clipboard writes from remote apps.
        let osc_clip = {
            tab.runtime
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .emulator
                .take_clipboard_store()
        };
        if let Some(text) = osc_clip {
            ui.ctx().copy_text(text);
        }

        // Interactive draggable vertical scrollbar (when primary-screen scrollback exists).
        let mut scrollbar_hovered = false;
        let mut scrollbar_active = false;
        if has_scrollbar && !modal_open {
            let sb_resp = ui.interact(
                scrollbar_rect,
                ui.id().with(("term-scrollbar", tab.session_id)),
                Sense::click_and_drag(),
            );
            scrollbar_hovered = sb_resp.hovered();
            scrollbar_active = sb_resp.dragged() || sb_resp.is_pointer_button_down_on();
            if scrollbar_hovered || scrollbar_active {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
            }
            if (sb_resp.clicked() || sb_resp.dragged())
                && let Some(pos) = sb_resp.interact_pointer_pos()
            {
                let track_h = scrollbar_rect.height().max(1.0);
                let frac = ((pos.y - scrollbar_rect.top()) / track_h).clamp(0.0, 1.0);
                let target_offset = ((1.0 - frac) * (history_size as f32)).round() as usize;
                tab.runtime
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emulator
                    .scroll_to_offset(target_offset);
            }
        }

        // Mouse selection, SGR/X10 remote mouse forwarding & wheel scrolling.
        let shift_held = ui.input(|i| i.modifiers.shift);
        let remote_mouse_active =
            !shift_held && mode.intersects(TermMode::MOUSE_MODE) && exited_code.is_none();

        if !modal_open {
            if ui.memory(|m| m.focused().is_none())
                || response.clicked()
                || response.drag_started_by(egui::PointerButton::Primary)
            {
                response.request_focus();
                self.blink_epoch = Instant::now();
            }
            if response.has_focus() {
                ui.memory_mut(|m| {
                    m.set_focus_lock_filter(
                        response.id,
                        egui::EventFilter {
                            tab: true,
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            escape: true,
                        },
                    );
                });
            }

            if response.hovered() {
                ui.ctx().set_cursor_icon(if remote_mouse_active {
                    egui::CursorIcon::Default
                } else {
                    egui::CursorIcon::Text
                });

                // Wheel scrolling: forward to remote app (e.g. official uuyc-mux, vim, htop)
                // when mouse tracking or Alt-Screen without local history is active (unless Shift held).
                let forward_wheel = exited_code.is_none()
                    && !shift_held
                    && (mode.intersects(TermMode::MOUSE_MODE)
                        || (mode.contains(TermMode::ALT_SCREEN) && history_size == 0));

                let wheel_events: Vec<(egui::MouseWheelUnit, f32, egui::Modifiers)> =
                    ui.input(|i| {
                        i.events
                            .iter()
                            .filter_map(|ev| match ev {
                                egui::Event::MouseWheel {
                                    unit,
                                    delta,
                                    modifiers,
                                    ..
                                } if delta.y.abs() > 0.0 => Some((*unit, delta.y, *modifiers)),
                                _ => None,
                            })
                            .collect()
                    });

                let hover_cell = ui
                    .input(|i| i.pointer.hover_pos())
                    .map(|p| pos_to_cell(p, canvas, cell_w, cell_h, cols, rows))
                    .map(|(c, r, _)| (c, r))
                    .unwrap_or((0, 0));

                if forward_wheel {
                    let mut wheel_bytes = Vec::new();
                    for (unit, dy, mods) in wheel_events {
                        let btn = if dy > 0.0 {
                            MouseButton::WheelUp
                        } else {
                            MouseButton::WheelDown
                        };
                        let ticks = match unit {
                            egui::MouseWheelUnit::Line => {
                                (dy.abs() / 3.0).ceil().clamp(1.0, 5.0) as usize
                            }
                            egui::MouseWheelUnit::Point => {
                                (dy.abs() / 40.0).ceil().clamp(1.0, 5.0) as usize
                            }
                            egui::MouseWheelUnit::Page => 3,
                        };
                        if let Some(seq) = encode_mouse(
                            btn,
                            MouseEventKind::Press,
                            hover_cell.0,
                            hover_cell.1,
                            mods,
                            mode,
                        ) {
                            for _ in 0..ticks {
                                wheel_bytes.extend_from_slice(&seq);
                            }
                        }
                    }
                    if !wheel_bytes.is_empty() {
                        let _ = self.handle.send(Command::Stdin {
                            session_id: tab.session_id,
                            data: wheel_bytes,
                        });
                    }
                } else {
                    let mut local_lines: i32 = 0;
                    for (unit, dy, _) in wheel_events {
                        let delta = match unit {
                            egui::MouseWheelUnit::Line => dy.round() as i32,
                            egui::MouseWheelUnit::Point => {
                                let l = (dy / cell_h).round() as i32;
                                if l == 0 {
                                    if dy > 0.0 { 1 } else { -1 }
                                } else {
                                    l
                                }
                            }
                            egui::MouseWheelUnit::Page => (dy * (rows as f32)).round() as i32,
                        };
                        local_lines += delta;
                    }
                    if local_lines != 0 {
                        tab.runtime
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emulator
                            .scroll_delta(local_lines);
                    }
                }
            }

            // Mouse button & drag handling.
            if remote_mouse_active {
                self.selecting = false;
                let mods = ui.input(|i| i.modifiers);
                if let Some(pos) = ui.input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos()))
                {
                    let (col, row, _) = pos_to_cell(pos, canvas, cell_w, cell_h, cols, rows);
                    let inside = canvas_hit_rect.contains(pos);
                    let mut mouse_bytes = Vec::new();

                    if inside {
                        let pressed_btn = ui.input(|i| {
                            if i.pointer.primary_pressed() {
                                Some(MouseButton::Left)
                            } else if i.pointer.button_pressed(egui::PointerButton::Middle) {
                                Some(MouseButton::Middle)
                            } else if i.pointer.secondary_pressed() {
                                Some(MouseButton::Right)
                            } else {
                                None
                            }
                        });
                        if let Some(btn) = pressed_btn {
                            self.mouse_pressed = Some(btn);
                            self.last_mouse_cell = Some((col, row));
                            if let Some(seq) =
                                encode_mouse(btn, MouseEventKind::Press, col, row, mods, mode)
                            {
                                mouse_bytes.extend_from_slice(&seq);
                            }
                        }
                    }

                    if let Some(held) = self.mouse_pressed {
                        let still_down = ui.input(|i| match held {
                            MouseButton::Left => i.pointer.primary_down(),
                            MouseButton::Middle => {
                                i.pointer.button_down(egui::PointerButton::Middle)
                            }
                            MouseButton::Right => i.pointer.secondary_down(),
                            _ => false,
                        });
                        if !still_down {
                            self.mouse_pressed = None;
                            self.last_mouse_cell = None;
                            if let Some(seq) =
                                encode_mouse(held, MouseEventKind::Release, col, row, mods, mode)
                            {
                                mouse_bytes.extend_from_slice(&seq);
                            }
                        } else if self.last_mouse_cell != Some((col, row)) {
                            self.last_mouse_cell = Some((col, row));
                            if let Some(seq) =
                                encode_mouse(held, MouseEventKind::Motion, col, row, mods, mode)
                            {
                                mouse_bytes.extend_from_slice(&seq);
                            }
                        }
                    } else if inside
                        && mode.contains(TermMode::MOUSE_MOTION)
                        && self.last_mouse_cell != Some((col, row))
                    {
                        self.last_mouse_cell = Some((col, row));
                        if let Some(seq) = encode_mouse(
                            MouseButton::None,
                            MouseEventKind::Motion,
                            col,
                            row,
                            mods,
                            mode,
                        ) {
                            mouse_bytes.extend_from_slice(&seq);
                        }
                    }

                    if !mouse_bytes.is_empty() {
                        let _ = self.handle.send(Command::Stdin {
                            session_id: tab.session_id,
                            data: mouse_bytes,
                        });
                    }
                }
            } else {
                self.mouse_pressed = None;
                self.last_mouse_cell = None;
                if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                    let (col, row, side) = pos_to_cell(pos, canvas, cell_w, cell_h, cols, rows);
                    let primary_pressed =
                        ui.input(|i| i.pointer.primary_pressed()) && canvas_hit_rect.contains(pos);
                    if primary_pressed {
                        let now = Instant::now();
                        let clicks = match self.last_click {
                            Some((t, c, r, n))
                                if t.elapsed() < Duration::from_millis(400)
                                    && c == col
                                    && r == row =>
                            {
                                (n % 3) + 1
                            }
                            _ => 1,
                        };
                        self.last_click = Some((now, col, row, clicks));
                        if clicks >= 2 {
                            let sel_type = if clicks == 2 {
                                SelectionType::Semantic
                            } else {
                                SelectionType::Lines
                            };
                            tab.runtime
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .emulator
                                .start_selection(col, row, sel_type, side);
                            self.selecting = true;
                        } else {
                            tab.runtime
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .emulator
                                .clear_selection();
                        }
                    } else if response.drag_started_by(egui::PointerButton::Primary)
                        && !self.selecting
                    {
                        tab.runtime
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emulator
                            .start_selection(col, row, SelectionType::Simple, side);
                        self.selecting = true;
                    } else if self.selecting && response.dragged_by(egui::PointerButton::Primary) {
                        tab.runtime
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emulator
                            .update_selection(col, row, side);
                    } else if self.selecting && !ui.input(|i| i.pointer.primary_down()) {
                        self.selecting = false;
                    }
                }
            }

            // Right-click context menu (when not captured by remote mouse tracking, or Shift held).
            if !remote_mouse_active {
                let sid = tab.session_id;
                let rt_menu = Arc::clone(&tab.runtime);
                let tab_name = tab.name.clone();
                let tab_exited = tab.exited.is_some();
                response.context_menu(|ui| {
                    let selected = rt_menu
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .emulator
                        .selected_text();
                    if ui
                        .add_enabled(selected.is_some(), egui::Button::new("复制"))
                        .clicked()
                    {
                        if let Some(text) = selected {
                            ui.ctx().copy_text(text);
                            rt_menu
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .emulator
                                .clear_selection();
                        }
                        ui.close();
                    }
                    if ui.button("粘贴").clicked() {
                        if let Some(text) = read_clipboard_text() {
                            let mode = {
                                let mut guard = rt_menu.lock().unwrap_or_else(|e| e.into_inner());
                                guard.emulator.scroll_to_bottom();
                                guard.emulator.mode()
                            };
                            let bytes = encode_paste(&text, mode);
                            let _ = self.handle.send(Command::Stdin {
                                session_id: sid,
                                data: bytes,
                            });
                        }
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("发送 Ctrl+C (SIGINT)").clicked() {
                        let _ = self.handle.send(Command::Signal {
                            session_id: sid,
                            sig: "SIGINT".into(),
                        });
                        ui.close();
                    }
                    if ui.button("清屏").clicked() {
                        rt_menu
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emulator
                            .clear_screen();
                        ui.close();
                    }
                    ui.separator();
                    if !tab_exited && ui.button("重命名会话").clicked() {
                        self.rename_target = Some(RenameDialog {
                            session_id: sid,
                            name: tab_name.clone(),
                            focus: true,
                        });
                        ui.close();
                    }
                    if ui
                        .button(RichText::new("终止当前会话").color(theme::RED))
                        .clicked()
                    {
                        self.kill_target = Some(KillConfirmDialog {
                            session_id: sid,
                            name: tab_name.clone(),
                            running: !tab_exited,
                        });
                        ui.close();
                    }
                });
            }

            // Keyboard & paste input handling only when canvas has focus and no modal/popup is open.
            if response.has_focus() {
                self.handle_keyboard_input(ui, snapshot, tab);
            } else {
                self.ime_preedit.clear();
            }
        } else {
            self.ime_preedit.clear();
        }

        // Render terminal grid snapshot.
        let frame = {
            tab.runtime
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .emulator
                .render()
        };
        let focused = ui.ctx().input(|i| i.focused) && response.has_focus() && !modal_open;
        if focused && tab.exited.is_none() {
            let cx = canvas.left() + (frame.cursor.col as f32) * cell_w;
            let cy = canvas.top() + (frame.cursor.line as f32) * cell_h;
            let cursor_rect = Rect::from_min_size(Pos2::new(cx, cy), Vec2::new(cell_w, cell_h));
            ui.ctx().output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    purpose: egui::IMEPurpose::Terminal,
                    rect: canvas,
                    cursor_rect,
                    should_interrupt_composition: false,
                });
            });
        }
        self.paint_frame(
            ui,
            &frame,
            full_rect,
            canvas,
            scrollbar_rect,
            &grid,
            focused,
            scrollbar_hovered,
            scrollbar_active,
        );

        // Scrollback indicator + Jump-to-bottom button.
        if frame.display_offset > 0 {
            let pill_rect = Rect::from_min_size(
                Pos2::new(canvas.right() - 130.0, canvas.bottom() - 32.0),
                vec2(122.0, 26.0),
            );
            let mut pill_ui = ui.new_child(egui::UiBuilder::new().max_rect(pill_rect));
            if pill_ui
                .add(
                    egui::Button::new(
                        RichText::new(format!("回到底部 ({})", frame.display_offset)).small(),
                    )
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::ACCENT)),
                )
                .clicked()
            {
                tab.runtime
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emulator
                    .scroll_to_bottom();
            }
        }

        // Exited session action bar at bottom of canvas.
        if let Some(code) = exited_code {
            let bar_rect =
                Rect::from_min_max(Pos2::new(outer_rect.min.x, full_rect.max.y), outer_rect.max);
            let mut bar_ui = ui.new_child(egui::UiBuilder::new().max_rect(bar_rect));
            egui::Frame::new()
                .fill(Color32::from_rgb(24, 29, 38))
                .stroke(Stroke::new(1.0, theme::LINE))
                .inner_margin(egui::Margin::symmetric(12, 4))
                .show(&mut bar_ui, |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.label(
                            RichText::new(format!("远端 Shell 已退出（退出码 {code}）"))
                                .size(12.5)
                                .color(theme::MUTED),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("终止并移除").size(12.0).color(theme::RED),
                                    )
                                    .fill(Color32::from_rgb(48, 25, 30))
                                    .stroke(Stroke::new(1.0, Color32::from_rgb(94, 42, 49)))
                                    .corner_radius(4.0),
                                )
                                .clicked()
                            {
                                self.kill_target = Some(KillConfirmDialog {
                                    session_id: tab.session_id,
                                    name: tab.name.clone(),
                                    running: false,
                                });
                            }
                            if ui.add(controls::primary("重新启动")).clicked() {
                                let _ = self.handle.send(Command::RestartTab {
                                    session_id: tab.session_id,
                                    cols,
                                    rows,
                                });
                            }
                        });
                    });
                });
        }
    }

    fn handle_keyboard_input(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, tab: &TabInfo) {
        let exited = tab.exited.is_some();
        let sid = tab.session_id;
        let events = ui.input(|i| i.events.clone());
        let mode: TermMode = tab
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .emulator
            .mode();

        let saw_copy = events.iter().any(|e| matches!(e, egui::Event::Copy));
        let saw_paste = events.iter().any(|e| matches!(e, egui::Event::Paste(_)));
        let saw_cut = events.iter().any(|e| matches!(e, egui::Event::Cut));
        let mut pasted_this_frame = false;
        let mut outgoing: Vec<u8> = Vec::new();
        for ev in events {
            match ev {
                egui::Event::Copy => {
                    let selected = tab
                        .runtime
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .emulator
                        .selected_text();
                    if let Some(text) = selected {
                        ui.ctx().copy_text(text);
                        tab.runtime
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emulator
                            .clear_selection();
                    } else if !exited {
                        // Windows Terminal convention: Ctrl+C without selection sends SIGINT.
                        outgoing.push(0x03);
                    }
                }
                egui::Event::Cut => {
                    // egui-winit turns Ctrl+X into Event::Cut; forward 0x18 to terminal apps (nano/emacs).
                    if !exited {
                        outgoing.push(0x18);
                    }
                }
                egui::Event::Paste(text) => {
                    if !exited && !pasted_this_frame {
                        pasted_this_frame = true;
                        outgoing.extend(encode_paste(&text, mode));
                    }
                }
                egui::Event::Text(text) => {
                    if !exited && !text.is_empty() {
                        outgoing.extend_from_slice(text.as_bytes());
                    }
                }
                egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                    self.ime_preedit = text;
                }
                egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                    self.ime_preedit.clear();
                    if !exited && !text.is_empty() {
                        outgoing.extend_from_slice(text.as_bytes());
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    // Prevent double-handling when egui also emits Event::Copy / Paste / Cut.
                    if saw_copy
                        && modifiers.ctrl
                        && !modifiers.alt
                        && !modifiers.shift
                        && key == egui::Key::C
                    {
                        continue;
                    }
                    if saw_paste
                        && modifiers.ctrl
                        && !modifiers.alt
                        && !modifiers.shift
                        && key == egui::Key::V
                    {
                        continue;
                    }
                    if saw_cut
                        && modifiers.ctrl
                        && !modifiers.alt
                        && !modifiers.shift
                        && key == egui::Key::X
                    {
                        continue;
                    }
                    // Tab management shortcuts.
                    if modifiers.ctrl && modifiers.shift && !modifiers.alt {
                        if key == egui::Key::T {
                            let (cols, rows) = self.last_grid;
                            let _ = self.handle.send(Command::OpenNew {
                                shell: String::new(),
                                name: String::new(),
                                cols,
                                rows,
                                elevated: self.effective_default_elevated(snapshot),
                            });
                            continue;
                        }
                        if key == egui::Key::W {
                            let _ = self.handle.send(Command::DetachTab(sid));
                            continue;
                        }
                    }
                    if modifiers.ctrl
                        && !modifiers.alt
                        && key == egui::Key::Tab
                        && snapshot.tabs.len() > 1
                    {
                        if let Some(pos) = snapshot.tabs.iter().position(|t| t.session_id == sid) {
                            let next_idx = if modifiers.shift {
                                (pos + snapshot.tabs.len() - 1) % snapshot.tabs.len()
                            } else {
                                (pos + 1) % snapshot.tabs.len()
                            };
                            let _ = self
                                .handle
                                .send(Command::SelectTab(snapshot.tabs[next_idx].session_id));
                        }
                        continue;
                    }
                    // Font zoom shortcuts: Ctrl + Plus / Minus / 0.
                    if modifiers.ctrl && !modifiers.alt {
                        if matches!(key, egui::Key::Plus | egui::Key::Equals) {
                            self.font_size = (self.font_size + 1.0).min(MAX_FONT_SIZE);
                            continue;
                        }
                        if key == egui::Key::Minus {
                            self.font_size = (self.font_size - 1.0).max(MIN_FONT_SIZE);
                            continue;
                        }
                        if key == egui::Key::Num0 {
                            self.font_size = DEFAULT_FONT_SIZE;
                            continue;
                        }
                    }
                    // Ctrl+Shift+C copy.
                    if modifiers.ctrl && modifiers.shift && key == egui::Key::C {
                        let selected = tab
                            .runtime
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emulator
                            .selected_text();
                        if let Some(text) = selected {
                            ui.ctx().copy_text(text);
                            tab.runtime
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .emulator
                                .clear_selection();
                        }
                        continue;
                    }
                    // Ctrl+Shift+V paste.
                    if modifiers.ctrl && modifiers.shift && key == egui::Key::V {
                        if !exited && !pasted_this_frame {
                            if let Some(text) = read_clipboard_text() {
                                pasted_this_frame = true;
                                outgoing.extend(encode_paste(&text, mode));
                            }
                        }
                        continue;
                    }
                    // Shift+PageUp / Shift+PageDown local scrollback.
                    if modifiers.shift && !modifiers.ctrl && !modifiers.alt {
                        if key == egui::Key::PageUp {
                            let rows = self.last_grid.1 as i32;
                            tab.runtime
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .emulator
                                .scroll_delta(rows.max(1) / 2);
                            continue;
                        }
                        if key == egui::Key::PageDown {
                            let rows = self.last_grid.1 as i32;
                            tab.runtime
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .emulator
                                .scroll_delta(-(rows.max(1) / 2));
                            continue;
                        }
                    }
                    if !exited && let Some(bytes) = encode_key(key, modifiers, mode) {
                        outgoing.extend(bytes);
                    }
                }
                _ => {}
            }
        }

        if !outgoing.is_empty() {
            {
                let mut rt = tab.runtime.lock().unwrap_or_else(|e| e.into_inner());
                rt.emulator.scroll_to_bottom();
                rt.emulator.clear_selection();
            }
            self.blink_epoch = Instant::now();
            let _ = self.handle.send(Command::Stdin {
                session_id: sid,
                data: outgoing,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_frame(
        &self,
        ui: &egui::Ui,
        frame: &RenderFrame,
        full_rect: Rect,
        canvas: Rect,
        scrollbar_rect: Rect,
        grid: &GridMetrics,
        focused: bool,
        scrollbar_hovered: bool,
        scrollbar_active: bool,
    ) {
        let font_id = &grid.font_id;
        let cell_w = grid.cell_w;
        let cell_h = grid.cell_h;
        let text_y_offset = grid.text_y_offset;
        let underline_y_offset = grid.underline_y_offset;
        let painter = ui.painter_at(canvas);
        let default_bg = rgb(DEFAULT_BG);

        // Pass 1: non-default cell background rectangles.
        for (row_idx, row) in frame.rows_cells.iter().enumerate() {
            let y = canvas.top() + (row_idx as f32) * cell_h;
            for cell in row {
                let bg = rgb(cell.bg);
                if bg != default_bg {
                    let span = if cell.wide { 2.0 } else { 1.0 };
                    let rect = Rect::from_min_size(
                        Pos2::new(canvas.left() + (cell.col as f32) * cell_w, y),
                        Vec2::new(cell_w * span, cell_h),
                    );
                    painter.rect_filled(rect, 0.0, bg);
                }
            }
        }

        // Pass 2: glyphs + underline/strikeout.
        for (row_idx, row) in frame.rows_cells.iter().enumerate() {
            let y = canvas.top() + (row_idx as f32) * cell_h;
            for cell in row {
                let x = canvas.left() + (cell.col as f32) * cell_w;
                let fg = rgb(cell.fg);
                if cell.ch != ' ' || cell.extra.is_some() {
                    let text = match &cell.extra {
                        Some(extra) => {
                            let mut s = String::with_capacity(4 + extra.len());
                            s.push(cell.ch);
                            s.push_str(extra);
                            s
                        }
                        None => cell.ch.to_string(),
                    };
                    let galley = painter.layout_no_wrap(text, font_id.clone(), fg);
                    let cell_span_w = if cell.wide { cell_w * 2.0 } else { cell_w };
                    let (x_off, y_adj) = cell_galley_offset(&galley, cell_span_w);
                    painter.galley(Pos2::new(x + x_off, y + text_y_offset + y_adj), galley, fg);
                }
                if cell.underline {
                    let span = if cell.wide { 2.0 } else { 1.0 };
                    painter.hline(
                        x..=(x + cell_w * span),
                        y + underline_y_offset,
                        Stroke::new(1.0, fg),
                    );
                }
                if cell.strikeout {
                    let span = if cell.wide { 2.0 } else { 1.0 };
                    painter.hline(
                        x..=(x + cell_w * span),
                        y + cell_h * 0.5,
                        Stroke::new(1.0, fg),
                    );
                }
            }
        }

        // Pass 3: cursor.
        if frame.cursor.visible {
            let blink_on =
                !focused || (self.blink_epoch.elapsed().as_millis() / 530).is_multiple_of(2);
            if blink_on {
                let cx = canvas.left() + (frame.cursor.col as f32) * cell_w;
                let cy = canvas.top() + (frame.cursor.line as f32) * cell_h;
                let color = rgb(CURSOR_COLOR);
                let cell_rect = Rect::from_min_size(Pos2::new(cx, cy), Vec2::new(cell_w, cell_h));
                match frame.cursor.shape {
                    CursorShape::Block | CursorShape::HollowBlock => {
                        if focused && frame.cursor.shape == CursorShape::Block {
                            painter.rect_filled(cell_rect, 1.0, color.gamma_multiply(0.55));
                        } else {
                            painter.rect_stroke(
                                cell_rect,
                                1.0,
                                Stroke::new(1.2, color),
                                StrokeKind::Inside,
                            );
                        }
                    }
                    CursorShape::Beam => {
                        painter.rect_filled(
                            Rect::from_min_size(Pos2::new(cx, cy), Vec2::new(2.0, cell_h)),
                            0.0,
                            color,
                        );
                    }
                    CursorShape::Underline => {
                        painter.rect_filled(
                            Rect::from_min_size(
                                Pos2::new(
                                    cx,
                                    cy + (underline_y_offset - 1.0).clamp(0.0, cell_h - 2.0),
                                ),
                                Vec2::new(cell_w, 2.0),
                            ),
                            0.0,
                            color,
                        );
                    }
                    CursorShape::Hidden => {}
                }
            }
        }

        // Pass 4: inline IME preedit overlay at cursor position.
        if focused && !self.ime_preedit.is_empty() {
            let cx = canvas.left() + (frame.cursor.col as f32) * cell_w;
            let cy = canvas.top() + (frame.cursor.line as f32) * cell_h;
            let galley =
                painter.layout_no_wrap(self.ime_preedit.clone(), font_id.clone(), Color32::WHITE);
            let pre_rect =
                Rect::from_min_size(Pos2::new(cx, cy), Vec2::new(galley.size().x + 4.0, cell_h));
            let (_, y_adj) = cell_galley_offset(&galley, galley.size().x);
            painter.rect_filled(pre_rect, 2.0, theme::SELECTED);
            painter.galley(
                Pos2::new(cx + 2.0, cy + text_y_offset + y_adj),
                galley,
                Color32::WHITE,
            );
            painter.hline(
                pre_rect.left()..=pre_rect.right(),
                pre_rect.bottom() - 1.0,
                Stroke::new(1.0, theme::ACCENT),
            );
        }

        // Draggable vertical scrollbar painted inside full_rect.
        if frame.history_size > 0 {
            let bar_painter = ui.painter_at(full_rect);
            let track_h = scrollbar_rect.height().max(1.0);
            if scrollbar_hovered || scrollbar_active {
                bar_painter.rect_filled(
                    scrollbar_rect,
                    3.0,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 14),
                );
            }
            let total = (frame.history_size + frame.rows) as f32;
            let bar_h = ((frame.rows as f32 / total) * track_h).clamp(26.0, track_h);
            let ratio = 1.0 - (frame.display_offset as f32 / frame.history_size as f32);
            let top = scrollbar_rect.top() + ratio * (track_h - bar_h);
            let thumb_w = if scrollbar_hovered || scrollbar_active {
                6.0
            } else {
                4.0
            };
            let thumb_x = scrollbar_rect.right() - thumb_w - 3.0;
            let bar_rect = Rect::from_min_size(Pos2::new(thumb_x, top), Vec2::new(thumb_w, bar_h));
            let thumb_color = if scrollbar_active {
                theme::ACCENT
            } else if scrollbar_hovered {
                theme::MUTED.gamma_multiply(0.85)
            } else {
                theme::MUTED.gamma_multiply(0.48)
            };
            bar_painter.rect_filled(bar_rect, thumb_w * 0.5, thumb_color);
        }
    }

    fn draw_unlock_modal(&mut self, ctx: &egui::Context, error: Option<&str>, pending: bool) {
        if self.was_unlock_pending && !pending {
            self.password_focus = true;
        }
        self.was_unlock_pending = pending;
        let mut submit = false;
        let mut close_win = false;
        egui::Modal::new(egui::Id::new("terminal-unlock-modal"))
            .frame(controls::dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(
                    RichText::new("验证被控端系统密码")
                        .size(theme::DIALOG_HEADING)
                        .strong(),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("被控端当前处于锁屏状态。验证系统登录密码仅用于授权本次远程终端会话，不会解锁被控端物理屏幕，也不会保存密码。")
                        .color(theme::MUTED)
                        .size(13.0),
                );
                ui.add_space(12.0);
                let input = ui.add_enabled(
                    !pending,
                    egui::TextEdit::singleline(&mut self.password)
                        .password(true)
                        .hint_text("输入 Windows 登录密码")
                        .desired_width(f32::INFINITY),
                );
                if self.password_focus {
                    input.request_focus();
                    self.password_focus = false;
                }
                if !pending
                    && input.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                {
                    submit = true;
                }
                if let Some(err) = error {
                    ui.add_space(6.0);
                    ui.label(RichText::new(err).color(theme::RED).small());
                }
                ui.add_space(16.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !pending && !self.password.is_empty(),
                            controls::primary(if pending { "验证中…" } else { "验证并进入" }),
                        )
                        .clicked()
                    {
                        submit = true;
                    }
                    if ui.add(controls::secondary("关闭")).clicked() {
                        close_win = true;
                    }
                });
            });

        if submit && !self.password.is_empty() {
            let pwd = std::mem::take(&mut self.password);
            let _ = self.handle.send(Command::Unlock(pwd));
        }
        if close_win {
            zeroize_string(&mut self.password);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn draw_rename_modal(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.rename_target.as_mut() else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::new("terminal-rename-modal"))
            .frame(controls::dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(340.0);
                ui.label(
                    RichText::new("重命名终端会话")
                        .size(theme::DIALOG_HEADING)
                        .strong(),
                );
                ui.add_space(10.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut dialog.name)
                        .char_limit(64)
                        .desired_width(f32::INFINITY),
                );
                if dialog.focus {
                    resp.request_focus();
                    dialog.focus = false;
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    save = true;
                }
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    cancel = true;
                }
                ui.add_space(14.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!dialog.name.trim().is_empty(), controls::primary("保存"))
                        .clicked()
                    {
                        save = true;
                    }
                    if ui.add(controls::secondary("取消")).clicked() {
                        cancel = true;
                    }
                });
            });

        if save {
            if let Some(d) = self.rename_target.take() {
                let trimmed = d.name.trim().to_owned();
                if !trimmed.is_empty() {
                    let _ = self.handle.send(Command::RenameSession {
                        session_id: d.session_id,
                        name: trimmed,
                    });
                }
            }
        } else if cancel {
            self.rename_target = None;
        }
    }

    fn draw_kill_confirm_modal(&mut self, ctx: &egui::Context, snapshot: &Snapshot) {
        let Some(dialog) = self.kill_target.as_ref() else {
            return;
        };
        let still_exists = matches!(snapshot.phase, Phase::Ready)
            && (snapshot
                .sessions
                .iter()
                .any(|s| s.session_id == dialog.session_id)
                || snapshot
                    .tabs
                    .iter()
                    .any(|t| t.session_id == dialog.session_id));
        if !still_exists {
            self.kill_target = None;
            return;
        }

        let session_id = dialog.session_id;
        let name = dialog.name.clone();
        let running = dialog.running;
        let mut confirm = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("terminal-kill-confirm-modal"))
            .frame(controls::dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(400.0);
                cancel = controls::dialog_header(
                    ui,
                    if running {
                        "终止远端终端会话？"
                    } else {
                        "移除已退出的终端会话？"
                    },
                    controls::DialogIcon::Warning,
                    true,
                );
                let message = if running {
                    format!(
                        "将强制结束“{name}”对应的远端终端进程，并移除该会话及历史输出。如果只想关闭标签页并保持后台运行，请点击标签页上的“×”。"
                    )
                } else {
                    format!("将移除已退出的终端会话“{name}”及其历史输出记录。")
                };
                ui.label(RichText::new(message).color(theme::MUTED).size(13.0));
                let (accept, dismiss) = controls::dialog_actions(
                    ui,
                    Some(
                        controls::DialogAction::new(if running { "终止" } else { "移除" })
                            .danger(true),
                    ),
                    Some("取消"),
                );
                confirm = accept;
                cancel |= dismiss;
            });

        if confirm {
            self.kill_target = None;
            let _ = self.handle.send(Command::KillSession(session_id));
        } else if cancel || modal.should_close() {
            self.kill_target = None;
        }
    }
}

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

/// Aligns a single-cell galley to the primary monospace baseline and centers glyphs whose
/// advance width is narrower than their terminal cell span (e.g. 1em CJK in a 2-column cell).
///
/// `epaint` vertically centers fallback faces by total `row_height`, which shifts high-ascent
/// CJK fonts (such as Microsoft YaHei) downward relative to Consolas's baseline. Restoring
/// `glyph.font_ascent - glyph.pos.y` keeps Latin, CJK, and symbol fallback glyphs on one baseline.
fn cell_galley_offset(galley: &egui::Galley, cell_span_w: f32) -> (f32, f32) {
    let Some(glyph) = galley.rows.first().and_then(|row| row.row.glyphs.first()) else {
        return (0.0, 0.0);
    };
    let baseline_adjust = (glyph.font_ascent - glyph.pos.y).round();
    let x_offset = if cell_span_w - glyph.advance_width > 0.25 {
        ((cell_span_w - glyph.advance_width) * 0.5).round()
    } else {
        0.0
    };
    (x_offset, baseline_adjust)
}

fn pos_to_cell(
    pos: Pos2,
    canvas: Rect,
    cell_w: f32,
    cell_h: f32,
    cols: u16,
    rows: u16,
) -> (usize, usize, Side) {
    let rel_x = (pos.x - canvas.left()).max(0.0);
    let rel_y = (pos.y - canvas.top()).max(0.0);
    let col = ((rel_x / cell_w).floor() as usize).min((cols as usize).saturating_sub(1));
    let row = ((rel_y / cell_h).floor() as usize).min((rows as usize).saturating_sub(1));
    let frac = (rel_x / cell_w) - (col as f32);
    let side = if frac < 0.5 { Side::Left } else { Side::Right };
    (col, row, side)
}

fn paint_menu_icon(painter: &egui::Painter, center: Pos2, color: Color32) {
    let stroke = Stroke::new(1.4, color);
    for dy in [-3.5, 0.0, 3.5] {
        painter.hline((center.x - 5.0)..=(center.x + 5.0), center.y + dy, stroke);
    }
}

fn paint_plus_icon(painter: &egui::Painter, center: Pos2, half: f32, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    painter.hline((center.x - half)..=(center.x + half), center.y, stroke);
    painter.vline(center.x, (center.y - half)..=(center.y + half), stroke);
}

fn paint_chevron_down(painter: &egui::Painter, center: Pos2, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    let left = Pos2::new(center.x - 3.8, center.y - 1.6);
    let tip = Pos2::new(center.x, center.y + 2.2);
    let right = Pos2::new(center.x + 3.8, center.y - 1.6);
    painter.line_segment([left, tip], stroke);
    painter.line_segment([tip, right], stroke);
}

fn paint_cross_icon(painter: &egui::Painter, center: Pos2, half: f32, color: Color32) {
    let stroke = Stroke::new(1.4, color);
    painter.line_segment(
        [
            Pos2::new(center.x - half, center.y - half),
            Pos2::new(center.x + half, center.y + half),
        ],
        stroke,
    );
    painter.line_segment(
        [
            Pos2::new(center.x + half, center.y - half),
            Pos2::new(center.x - half, center.y + half),
        ],
        stroke,
    );
}

fn paint_bar_divider(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(6.0, 18.0), Sense::hover());
    ui.painter().vline(
        rect.center().x,
        (rect.top() + 1.0)..=(rect.bottom() - 1.0),
        Stroke::new(1.0, theme::LINE),
    );
}

fn draw_status_badge(ui: &mut egui::Ui, dot: Color32, text: &str) -> egui::Response {
    let font_id = FontId::proportional(11.5);
    let text_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_id.clone(), dot)
        .size()
        .x;
    let (rect, resp) = ui.allocate_exact_size(vec2(text_w + 14.0, 24.0), Sense::hover());
    let painter = ui.painter();
    painter.circle_filled(Pos2::new(rect.left() + 4.0, rect.center().y), 3.2, dot);
    painter.text(
        Pos2::new(rect.left() + 12.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        font_id,
        dot,
    );
    resp
}

fn is_redundant_shell_path_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    lower.ends_with("\\powershell.exe")
        || lower.ends_with("\\pwsh.exe")
        || lower.ends_with("\\cmd.exe")
        || lower.ends_with("\\bash.exe")
        || lower.ends_with("\\wsl.exe")
}

fn short_shell_button_label(opt: &ShellOption) -> &str {
    match opt.id.as_str() {
        "pwsh" => "PowerShell 7",
        "powershell" => "PowerShell",
        "cmd" => "CMD",
        "git-bash" => "Git Bash",
        _ => opt.label.as_str(),
    }
}

fn shell_badge(shell: &str) -> &'static str {
    let lower = shell.to_ascii_lowercase();
    if lower.contains("pwsh") {
        "PowerShell 7"
    } else if lower.contains("powershell") {
        "PowerShell"
    } else if lower.contains("cmd") {
        "CMD"
    } else if lower.starts_with("wsl:") {
        "WSL"
    } else if lower.contains("git-bash") || lower.contains("bash") {
        "Bash"
    } else if lower.contains("zsh") {
        "zsh"
    } else {
        "Shell"
    }
}

#[cfg(not(windows))]
fn read_clipboard_text() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok()
}

#[cfg(windows)]
fn read_clipboard_text() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;

    unsafe {
        OpenClipboard(None).ok()?;
        let _guard = crate::lifecycle::OnDrop::new(|| {
            let _ = CloseClipboard();
        });
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        if handle.is_invalid() || handle.0.is_null() {
            return None;
        }
        let hglobal = HGLOBAL(handle.0);
        let bytes = GlobalSize(hglobal);
        if bytes < 2 {
            return None;
        }
        let ptr = GlobalLock(hglobal) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let units = bytes / 2;
        let slice = std::slice::from_raw_parts(ptr, units);
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..len]);
        let _ = GlobalUnlock(hglobal);
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_and_latin_baselines_align_in_terminal_cell() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::ui::fonts::definitions());
        let mut checked = false;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font_id = FontId::monospace(DEFAULT_FONT_SIZE);
            let painter = ui.painter();
            let cell_w = painter
                .layout_no_wrap("M".into(), font_id.clone(), Color32::WHITE)
                .size()
                .x;
            let sample = painter.layout_no_wrap("lMgy".into(), font_id.clone(), Color32::WHITE);
            let cell_h = (DEFAULT_FONT_SIZE * 1.32)
                .round()
                .max((sample.mesh_bounds.height() + 4.0).ceil())
                .max(12.0);
            let text_y_offset = (cell_h * 0.5 - sample.mesh_bounds.center().y)
                .round()
                .clamp(
                    -sample.mesh_bounds.top(),
                    cell_h - sample.mesh_bounds.bottom(),
                );

            let latin = painter.layout_no_wrap("1".into(), font_id.clone(), Color32::WHITE);
            let (lx, ly) = cell_galley_offset(&latin, cell_w);
            let cjk = painter.layout_no_wrap("无".into(), font_id.clone(), Color32::WHITE);
            let (cx, cy) = cell_galley_offset(&cjk, cell_w * 2.0);

            let latin_rect = latin.mesh_bounds.translate(vec2(lx, text_y_offset + ly));
            let cjk_rect = cjk.mesh_bounds.translate(vec2(cx, text_y_offset + cy));
            assert!(
                (latin_rect.center().y - cjk_rect.center().y).abs() <= 1.5,
                "CJK center {} should align with Latin center {}",
                cjk_rect.center().y,
                latin_rect.center().y,
            );
            assert!(
                cjk_rect.top() >= 0.0 && cjk_rect.bottom() <= cell_h,
                "CJK rect {cjk_rect:?} should fit inside cell height {cell_h}",
            );
            checked = true;
        });
        output.textures_delta.clear();
        assert!(checked);
    }
}
