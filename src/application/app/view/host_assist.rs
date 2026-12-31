use super::*;
use crate::features::host::assist::{
    Action, MaskStyle, Mode, Passwords, Settings, WindowProtection,
};
use crate::platform::window_mask::{self, RunningWindow};

pub(super) struct PasswordEditor {
    generation: u64,
    passwords: Passwords,
    code: String,
    confirmation: String,
    visible: bool,
    focus: bool,
}

pub(super) struct WindowProtectionEditor {
    generation: u64,
    manual_input: String,
    error: Option<String>,
    windows: Vec<RunningWindow>,
}

struct CardAction {
    enabled: bool,
    settings: bool,
    refresh: bool,
    retry: bool,
    window_protection_enabled: bool,
    open_window_protection: bool,
}

fn share_text(id: &str, settings: &Settings) -> String {
    let mut text = format!(
        "我正在使用 OpenUUYC，邀请你远程协助我的电脑。\n\n设备 ID：{}\n",
        assist_components::grouped_id(id)
    );
    if !settings.mode.needs_password() {
        text.push_str("无需验证码，连接时由我在本机确认。\n");
    } else {
        if settings.passwords == Passwords::Custom {
            text.push_str("已设置自定义密码，请单独向我获取。\n");
        } else {
            text.push_str(&format!("验证码：{}\n", settings.code));
        }
        if settings.mode.needs_confirmation() {
            text.push_str("本次连接需要密码验证和我的本机确认。\n");
        }
    }
    text.push_str("\n打开 OpenUUYC 或网易 UU 远程，在“远程协助”中输入设备 ID 发起连接。\nOpenUUYC 下载：https://github.com/djkcyl/farwing/releases");
    text
}

fn local_card(
    ui: &mut egui::Ui,
    snapshot: &crate::features::host::assist::Snapshot,
    allowed: bool,
    saving: bool,
    show_code: &mut bool,
    save_error: Option<&str>,
) -> CardAction {
    use super::assist_components::{glyph, grouped_id, header};
    let mut action = CardAction {
        enabled: snapshot.settings.enabled,
        settings: false,
        refresh: false,
        retry: false,
        window_protection_enabled: snapshot.settings.window_protection.enabled,
        open_window_protection: false,
    };
    let settings = &snapshot.settings;
    crate::ui::controls::section_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        header(ui, "本设备", None, |ui| {
            ui.add_enabled_ui((allowed || action.enabled) && !saving, |ui| {
                crate::ui::controls::switch(ui, &mut action.enabled);
            });
            ui.label("允许他人远程协助");
        });
        ui.separator();
        egui::Frame::new()
            .inner_margin(theme::ASSIST_CARD_MARGIN)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let enabled = allowed && action.enabled;
                if !enabled {
                    *show_code = false;
                }
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        vec2(theme::ASSIST_ID_WIDTH, 0.0),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.label(RichText::new("本机设备 ID").color(MUTED));
                            let id = if snapshot.connect_id.is_empty() {
                                "等待获取".into()
                            } else {
                                grouped_id(&snapshot.connect_id)
                            };
                            assist_components::copy_value(
                                ui,
                                "device-id",
                                vec2(theme::ASSIST_ID_WIDTH, theme::CONTROL_HEIGHT),
                                RichText::new(id)
                                    .monospace()
                                    .strong()
                                    .size(theme::TITLE)
                                    .color(if enabled { TEXT } else { MUTED }),
                                (!snapshot.connect_id.is_empty())
                                    .then_some(snapshot.connect_id.as_str()),
                                "已复制设备 ID",
                            );
                        },
                    );
                    ui.add_space(theme::ASSIST_COLUMN_GAP - ui.spacing().item_spacing.x);
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 0.0),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            let mode = if !settings.mode.needs_password() {
                                "本机确认".into()
                            } else if settings.mode.needs_confirmation() {
                                format!("{} · 需本机确认", settings.passwords.label())
                            } else {
                                settings.passwords.label().into()
                            };
                            ui.label(RichText::new(format!("验证方式：{mode}")).color(MUTED));
                            ui.horizontal(|ui| {
                                let password = if settings.passwords == Passwords::Custom {
                                    &settings.custom_code
                                } else {
                                    &settings.code
                                };
                                let icons = 1 + if settings.mode.needs_password() {
                                    1 + usize::from(settings.passwords.random())
                                } else {
                                    0
                                };
                                let code_width = (ui.available_width()
                                    - theme::ASSIST_SHARE_WIDTH
                                    - theme::CONTROL_HEIGHT * icons as f32
                                    - ui.spacing().item_spacing.x * (icons + 1) as f32)
                                    .max(60.0);
                                let code = if !settings.mode.needs_password() {
                                    "无需验证码"
                                } else if *show_code && enabled {
                                    password.as_str()
                                } else {
                                    "••••••••"
                                };
                                assist_components::copy_value(
                                    ui,
                                    "password",
                                    vec2(code_width, theme::CONTROL_HEIGHT),
                                    RichText::new(code)
                                        .monospace()
                                        .size(theme::DIALOG_TITLE)
                                        .color(if enabled { TEXT } else { MUTED }),
                                    (enabled
                                        && settings.mode.needs_password()
                                        && !password.is_empty())
                                    .then_some(password.as_str()),
                                    "已复制密码",
                                );
                                if settings.mode.needs_password() {
                                    ui.add_enabled_ui(enabled, |ui| {
                                        crate::ui::controls::visibility_button(ui, show_code);
                                    });
                                    if settings.passwords.random() {
                                        action.refresh = ui
                                            .add_enabled_ui(enabled && !saving, |ui| {
                                                glyph(ui, Icon::Refresh, "刷新验证码", MUTED)
                                            })
                                            .inner
                                            .clicked();
                                    }
                                }
                                action.settings =
                                    glyph(ui, Icon::Settings, "协助设置", MUTED).clicked();
                                let copied_id = ui.id().with("assist-share-copied");
                                let fingerprint = egui::Id::new((
                                    &snapshot.connect_id,
                                    password,
                                    settings.mode.wire(),
                                    settings.passwords.label(),
                                ));
                                let copied = ui
                                    .ctx()
                                    .data(|data| data.get_temp::<(Instant, egui::Id)>(copied_id))
                                    .filter(|(at, which)| {
                                        *which == fingerprint
                                            && at.elapsed() < Duration::from_secs(2)
                                    });
                                if copied.is_none() {
                                    ui.ctx().data_mut(|data| {
                                        data.remove::<(Instant, egui::Id)>(copied_id)
                                    });
                                }
                                if ui
                                    .add_enabled(
                                        enabled && !snapshot.connect_id.is_empty(),
                                        login_button(if copied.is_some() {
                                            "已复制"
                                        } else {
                                            "复制并分享"
                                        })
                                        .min_size(vec2(
                                            theme::ASSIST_SHARE_WIDTH,
                                            theme::CONTROL_HEIGHT,
                                        )),
                                    )
                                    .clicked()
                                {
                                    ui.ctx()
                                        .copy_text(share_text(&snapshot.connect_id, settings));
                                    ui.ctx().data_mut(|data| {
                                        data.insert_temp(copied_id, (Instant::now(), fingerprint))
                                    });
                                    ui.ctx().request_repaint();
                                }
                                if let Some((at, _)) = copied {
                                    ui.ctx().request_repaint_after(
                                        Duration::from_secs(2).saturating_sub(at.elapsed()),
                                    );
                                }
                            });
                        },
                    );
                });
                if !allowed {
                    ui.label(RichText::new("请先在连接设置中开启“允许被控”").color(MUTED));
                }
                if let Some(error) = save_error {
                    ui.colored_label(AMBER, format!("设置未保存：{error}"));
                }
                if let Some(error) = &snapshot.error {
                    ui.horizontal(|ui| {
                        ui.colored_label(AMBER, error);
                        action.retry = ui.add(crate::ui::controls::secondary("重试")).clicked();
                    });
                }
            });
        ui.separator();
        if !window_mask::SUPPORTED {
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(theme::ASSIST_CARD_MARGIN, 10))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("敏感窗口保护暂仅支持 Windows 被控端")
                            .size(theme::SMALL)
                            .color(MUTED),
                    );
                });
        } else {
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(theme::ASSIST_CARD_MARGIN, 10))
                .show(ui, |ui| {
                    let wp = &settings.window_protection;
                    let scope = if wp.apply_to_all_sessions {
                        "全部连接生效"
                    } else {
                        "仅远程协助生效"
                    };
                    ui.horizontal(|ui| {
                        ui.set_min_height(theme::COMPACT_HEIGHT);
                        ui.label(RichText::new("敏感窗口保护").strong());
                        let (summary, color) = if wp.enabled && !wp.processes.is_empty() {
                            (
                                format!(
                                    "{scope} · 已保护 {} 个进程 · {}",
                                    wp.processes.len(),
                                    wp.style.label()
                                ),
                                GREEN,
                            )
                        } else if wp.enabled {
                            ("已开启 · 请添加需保护的进程".into(), AMBER)
                        } else if !wp.processes.is_empty() {
                            (
                                format!("未启用 · 已选 {} 个进程（{scope}）", wp.processes.len()),
                                MUTED,
                            )
                        } else {
                            (format!("未启用 · {scope}，可遮罩敏感进程窗口"), MUTED)
                        };
                        let right_controls_width = 76.0 + theme::COMPACT_SWITCH_SIZE.x + 16.0;
                        let summary_width = (ui.available_width() - right_controls_width).max(60.0);
                        ui.allocate_ui_with_layout(
                            vec2(summary_width, theme::COMPACT_HEIGHT),
                            egui::Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(summary).size(theme::SMALL).color(color),
                                    )
                                    .truncate(),
                                );
                            },
                        );
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().interact_size.y = theme::COMPACT_HEIGHT;
                            if ui
                                .add_enabled(
                                    !saving,
                                    crate::ui::controls::secondary("管理窗口")
                                        .min_size(vec2(76.0, theme::COMPACT_HEIGHT)),
                                )
                                .clicked()
                            {
                                action.open_window_protection = true;
                            }
                            ui.add_enabled_ui(!saving, |ui| {
                                crate::ui::controls::compact_switch(
                                    ui,
                                    &mut action.window_protection_enabled,
                                );
                            });
                        });
                    });
                });
        }
    });
    action
}

impl DeviceCenterApp {
    pub(super) fn open_window_protection(&mut self) {
        self.center_ui.host_assist_settings_open = false;
        self.center_ui.host_assist_window_protection = Some(WindowProtectionEditor {
            generation: self.login_generation,
            manual_input: String::new(),
            error: None,
            windows: window_mask::enumerate_running_windows(),
        });
    }

    fn edit_assist_password(&mut self, passwords: Passwords) {
        self.center_ui.host_assist_settings_open = false;
        self.center_ui.host_assist_password = Some(PasswordEditor {
            generation: self.login_generation,
            passwords,
            code: String::new(),
            confirmation: String::new(),
            visible: false,
            focus: true,
        });
    }
    fn host_assist_action(&mut self, action: Action) {
        if self
            .worker
            .commands
            .send(GuiCommand::HostAssist {
                generation: self.login_generation,
                action,
            })
            .is_err()
        {
            self.status = StatusMessage::error("协助后台已停止");
        }
    }

    pub(super) fn host_assist_controls(&mut self, ui: &mut egui::Ui) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let snapshot = host.assistance.snapshot();
        let action = local_card(
            ui,
            &snapshot,
            host.allowed() || host.is_guest(),
            host.status().saving,
            &mut self.center_ui.host_assist_show_code,
            host.status().settings_error.as_deref(),
        );
        let mut settings = snapshot.settings.clone();
        settings.enabled = action.enabled;
        let turned_on_empty = action.window_protection_enabled
            && !settings.window_protection.enabled
            && settings.window_protection.processes.is_empty();
        settings.window_protection.enabled = action.window_protection_enabled;
        if (settings.enabled && settings.code.is_empty()) || action.refresh {
            settings.refresh_code();
        }
        if settings != snapshot.settings {
            if host.is_guest() && settings.enabled != snapshot.settings.enabled {
                host.set_allowed(settings.enabled);
            }
            match host.set_assistance(settings) {
                Ok(()) => self.save_host_settings(),
                Err(error) => self.status = StatusMessage::error(error.to_string()),
            }
        }
        if action.open_window_protection || turned_on_empty {
            self.open_window_protection();
        }
        if action.settings {
            self.center_ui.host_assist_settings_open = true;
        }
        if action.retry {
            self.host_assist_action(Action::Refresh);
        }

        let host_status = host.status();
        if host_status.connected && host_status.assistance {
            ui.add_space(12.0);
            crate::ui::controls::section_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(theme::ASSIST_CARD_MARGIN, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("本次协助临时授权").strong());
                            ui.label(
                                RichText::new("默认关闭，断开连接后自动失效")
                                    .size(theme::SMALL)
                                    .color(MUTED),
                            );
                            if let Some(act) = &host_status.mcp_activity {
                                ui.label(
                                    RichText::new(format!("· AI {act}"))
                                        .size(theme::SMALL)
                                        .color(BLUE),
                                );
                            }
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                let mut files = host_status.assist_temp_files;
                                if crate::ui::controls::compact_switch(ui, &mut files).changed() {
                                    host.set_assist_temp_files(files);
                                }
                                ui.label(RichText::new("临时文件读写").size(theme::SMALL));
                                ui.add_space(12.0);
                                let mut exec = host_status.assist_temp_exec;
                                if crate::ui::controls::compact_switch(ui, &mut exec).changed() {
                                    host.set_assist_temp_exec(exec);
                                }
                                ui.label(RichText::new("临时诊断命令").size(theme::SMALL));
                            });
                        });
                    });
            });
        }
    }
    pub(super) fn host_assist_dialog(&mut self, ctx: &egui::Context) -> bool {
        if self.assist_password_dialog(ctx) {
            return true;
        }
        if self.assist_window_protection_dialog(ctx) {
            return true;
        }
        self.assist_settings_dialog(ctx)
    }

    fn assist_window_protection_dialog(&mut self, ctx: &egui::Context) -> bool {
        let Some(mut editor) = self.center_ui.host_assist_window_protection.take() else {
            return false;
        };
        if editor.generation != self.login_generation || self.logout_pending {
            return false;
        }
        let Some(host) = self.host.clone() else {
            return false;
        };
        let original = host.assistance.settings();
        let mut settings = original.clone();
        let mut close = false;
        let saving = host.status().saving;
        let viewport = ctx.content_rect();
        let dialog_width = (viewport.width() - 80.0).clamp(620.0, 740.0);
        let list_body_height = (viewport.height() - 360.0).clamp(180.0, 276.0);
        let manual_row_height = 32.0;
        let left_list_height = (list_body_height - manual_row_height - 6.0).max(120.0);

        let modal = egui::Modal::new(egui::Id::new("host-assist-window-protection"))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(dialog_width);
                close = crate::ui::controls::dialog_header(
                    ui,
                    "敏感窗口保护",
                    crate::ui::controls::DialogIcon::Info,
                    true,
                );
                ui.label(
                    RichText::new(if host.is_guest() {
                        "在远程协助中实时遮罩所选进程画面，并拦截远程对其键鼠操作与剪贴板传出，不影响本机正常使用。"
                    } else {
                        "实时遮罩所选进程的远程画面，并拦截远程对其键鼠操作与剪贴板传出，不影响本机正常使用。"
                    })
                    .size(theme::SMALL)
                    .color(MUTED),
                );
                ui.add_space(10.0);

                ui.add_enabled_ui(!saving, |ui| {
                    let wp = &mut settings.window_protection;
                    let guest = host.is_guest();

                    // Compact 2-row settings card
                    egui::Frame::new()
                        .fill(SIDEBAR)
                        .stroke(Stroke::new(1.0, LINE))
                        .corner_radius(theme::CONTROL_RADIUS)
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 8.0;
                            let col_gap = 20.0;
                            let col_w = ((ui.available_width() - col_gap) * 0.5).max(200.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = col_gap;
                                ui.allocate_ui_with_layout(
                                    vec2(col_w, theme::COMPACT_HEIGHT),
                                    egui::Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.label("启用敏感窗口保护");
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                crate::ui::controls::compact_switch(
                                                    ui,
                                                    &mut wp.enabled,
                                                );
                                            },
                                        );
                                    },
                                );
                                if !guest {
                                    ui.allocate_ui_with_layout(
                                        vec2(col_w, theme::COMPACT_HEIGHT),
                                        egui::Layout::left_to_right(Align::Center),
                                        |ui| {
                                            ui.label("同时对非远程协助连接生效");
                                            ui.with_layout(
                                                egui::Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    crate::ui::controls::compact_switch(
                                                        ui,
                                                        &mut wp.apply_to_all_sessions,
                                                    );
                                                },
                                            );
                                        },
                                    );
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = col_gap;
                                ui.allocate_ui_with_layout(
                                    vec2(col_w, theme::COMPACT_HEIGHT),
                                    egui::Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.label("遮罩任务栏与 Alt+Tab 预览");
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                crate::ui::controls::compact_switch(
                                                    ui,
                                                    &mut wp.mask_system_previews,
                                                );
                                            },
                                        );
                                    },
                                );
                                ui.allocate_ui_with_layout(
                                    vec2(col_w, theme::COMPACT_HEIGHT),
                                    egui::Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.label("遮罩样式");
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.spacing_mut().interact_size.y = 26.0;
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                for style in MaskStyle::ALL.into_iter().rev() {
                                                    let selected = wp.style == style;
                                                    let btn = egui::Button::new(
                                                        RichText::new(style.label())
                                                            .size(theme::SMALL)
                                                            .color(if selected {
                                                                Color32::WHITE
                                                            } else {
                                                                TEXT
                                                            }),
                                                    )
                                                    .fill(if selected { BLUE } else { SURFACE })
                                                    .stroke(Stroke::new(
                                                        1.0,
                                                        if selected { BLUE } else { LINE },
                                                    ))
                                                    .corner_radius(theme::CONTROL_RADIUS)
                                                    .min_size(vec2(68.0, 26.0));
                                                    if ui.add(btn).clicked() {
                                                        wp.style = style;
                                                    }
                                                }
                                            },
                                        );
                                    },
                                );
                            });
                        });

                    ui.add_space(12.0);

                    // 2-column split: Left = Protected processes + manual add, Right = Running windows
                    let split_gap = 14.0;
                    let half_w = ((ui.available_width() - split_gap) * 0.5).max(240.0);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = split_gap;

                        // LEFT COLUMN: Protected processes + Manual input
                        ui.allocate_ui_with_layout(
                            vec2(half_w, 0.0),
                            egui::Layout::top_down(Align::Min),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 6.0;
                                ui.horizontal(|ui| {
                                    ui.set_min_height(26.0);
                                    ui.label(
                                        RichText::new(format!(
                                            "已保护进程（{} / {}）",
                                            wp.processes.len(),
                                            WindowProtection::MAX_PROCESSES
                                        ))
                                        .strong(),
                                    );
                                    if !wp.processes.is_empty() {
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.spacing_mut().interact_size.y = 24.0;
                                                if ui
                                                    .add(
                                                        crate::ui::controls::quiet_button("清空")
                                                            .min_size(vec2(44.0, 24.0))
                                                            .text_size(theme::SMALL),
                                                    )
                                                    .clicked()
                                                {
                                                    wp.processes.clear();
                                                    editor.error = None;
                                                }
                                            },
                                        );
                                    }
                                });

                                let mut remove_name: Option<String> = None;
                                egui::Frame::new()
                                    .fill(SIDEBAR)
                                    .stroke(Stroke::new(1.0, LINE))
                                    .corner_radius(theme::CONTROL_RADIUS)
                                    .inner_margin(egui::Margin::same(6))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.set_min_height(left_list_height);
                                        if wp.processes.is_empty() {
                                            let (msg, color) = if wp.enabled {
                                                ("请从右侧选择窗口或下方手动添加", AMBER)
                                            } else {
                                                ("尚未添加受保护进程", MUTED)
                                            };
                                            ui.allocate_ui_with_layout(
                                                vec2(ui.available_width(), left_list_height),
                                                egui::Layout::centered_and_justified(
                                                    egui::Direction::TopDown,
                                                ),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(msg)
                                                            .size(theme::SMALL)
                                                            .color(color),
                                                    );
                                                },
                                            );
                                        } else {
                                            egui::ScrollArea::vertical()
                                                .id_salt("assist-wp-protected-list")
                                                .max_height(left_list_height)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.y = 4.0;
                                                    for item in &wp.processes {
                                                        egui::Frame::new()
                                                            .fill(SURFACE)
                                                            .stroke(Stroke::new(1.0, LINE))
                                                            .corner_radius(theme::CONTROL_RADIUS)
                                                            .inner_margin(egui::Margin::symmetric(
                                                                10, 6,
                                                            ))
                                                            .show(ui, |ui| {
                                                                ui.allocate_ui_with_layout(
                                                                    vec2(
                                                                        ui.available_width(),
                                                                        34.0,
                                                                    ),
                                                                    egui::Layout::left_to_right(
                                                                        Align::Center,
                                                                    ),
                                                                    |ui| {
                                                                        ui.spacing_mut()
                                                                            .interact_size
                                                                            .y = 24.0;
                                                                        let text_w = (ui
                                                                            .available_width()
                                                                            - 58.0)
                                                                            .max(80.0);
                                                                        let has_label = !item
                                                                            .label
                                                                            .is_empty()
                                                                            && !item
                                                                                .label
                                                                                .eq_ignore_ascii_case(
                                                                                    &item
                                                                                        .process_name,
                                                                                );
                                                                        ui.allocate_ui_with_layout(
                                                                            vec2(text_w, 34.0),
                                                                            egui::Layout::top_down(
                                                                                Align::Min,
                                                                            ),
                                                                            |ui| {
                                                                                ui.spacing_mut()
                                                                                    .item_spacing
                                                                                    .y = 1.0;
                                                                                if has_label {
                                                                                    ui.add(
                                                                                        egui::Label::new(
                                                                                            RichText::new(&item.label)
                                                                                                .color(TEXT),
                                                                                        )
                                                                                        .truncate(),
                                                                                    );
                                                                                    ui.add(
                                                                                        egui::Label::new(
                                                                                            RichText::new(&item.process_name)
                                                                                                .monospace()
                                                                                                .size(theme::SMALL)
                                                                                                .color(MUTED),
                                                                                        )
                                                                                        .truncate(),
                                                                                    );
                                                                                } else {
                                                                                    ui.add_space(7.0);
                                                                                    ui.add(
                                                                                        egui::Label::new(
                                                                                            RichText::new(&item.process_name)
                                                                                                .monospace()
                                                                                                .color(TEXT),
                                                                                        )
                                                                                        .truncate(),
                                                                                    );
                                                                                }
                                                                            },
                                                                        );
                                                                        ui.with_layout(
                                                                            egui::Layout::right_to_left(
                                                                                Align::Center,
                                                                            ),
                                                                            |ui| {
                                                                                if ui
                                                                                    .add(
                                                                                        crate::ui::controls::secondary("移除")
                                                                                            .min_size(vec2(50.0, 26.0)),
                                                                                    )
                                                                                    .clicked()
                                                                                {
                                                                                    remove_name =
                                                                                        Some(item.process_name.clone());
                                                                                }
                                                                            },
                                                                        );
                                                                    },
                                                                );
                                                            });
                                                    }
                                                });
                                        }
                                    });
                                if let Some(name) = remove_name {
                                    wp.remove_process(&name);
                                    editor.error = None;
                                }

                                // Manual process entry pinned right below protected list
                                let mut submit_manual = false;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().interact_size.y = manual_row_height;
                                    let input_w = (ui.available_width() - 62.0 - 6.0).max(120.0);
                                    let resp = ui.add_sized(
                                        [input_w, manual_row_height],
                                        crate::ui::controls::singleline(
                                            &mut editor.manual_input,
                                            manual_row_height,
                                        )
                                        .hint_text("手动输入进程名，如 WeChat.exe")
                                        .char_limit(260),
                                    );
                                    if resp.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        submit_manual = true;
                                    }
                                    if ui
                                        .add(
                                            crate::ui::controls::secondary("添加")
                                                .min_size(vec2(62.0, manual_row_height)),
                                        )
                                        .clicked()
                                    {
                                        submit_manual = true;
                                    }
                                });
                                if submit_manual {
                                    let raw = editor.manual_input.trim().to_owned();
                                    if raw.is_empty() {
                                        editor.error = Some("请输入进程名".into());
                                    } else if wp.processes.len() >= WindowProtection::MAX_PROCESSES
                                    {
                                        editor.error = Some(format!(
                                            "最多只能保护 {} 个进程",
                                            WindowProtection::MAX_PROCESSES
                                        ));
                                    } else if let Some(norm) =
                                        crate::features::host::assist::ProtectedProcess::normalized(
                                            &raw, "",
                                        )
                                    {
                                        if wp.contains_process(&norm.process_name) {
                                            editor.error = Some(format!(
                                                "{} 已在保护列表中",
                                                norm.process_name
                                            ));
                                        } else if wp.add_process(&norm.process_name, "") {
                                            editor.manual_input.clear();
                                            editor.error = None;
                                        } else {
                                            editor.error = Some("进程名称无效".into());
                                        }
                                    } else {
                                        editor.error = Some("进程名称无效".into());
                                    }
                                }
                                if let Some(error) = &editor.error {
                                    ui.label(
                                        RichText::new(error).size(theme::SMALL).color(AMBER),
                                    );
                                }
                            },
                        );

                        // RIGHT COLUMN: Live desktop window picker
                        ui.allocate_ui_with_layout(
                            vec2(half_w, 0.0),
                            egui::Layout::top_down(Align::Min),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 6.0;
                                ui.horizontal(|ui| {
                                    ui.set_min_height(26.0);
                                    ui.label(RichText::new("从运行中的窗口快速选择").strong());
                                    ui.with_layout(
                                        egui::Layout::right_to_left(Align::Center),
                                        |ui| {
                                            ui.spacing_mut().interact_size.y = 24.0;
                                            if ui
                                                .add(
                                                    crate::ui::controls::secondary("刷新")
                                                        .min_size(vec2(52.0, 24.0)),
                                                )
                                                .clicked()
                                            {
                                                editor.windows =
                                                    window_mask::enumerate_running_windows();
                                            }
                                        },
                                    );
                                });

                                egui::Frame::new()
                                    .fill(SIDEBAR)
                                    .stroke(Stroke::new(1.0, LINE))
                                    .corner_radius(theme::CONTROL_RADIUS)
                                    .inner_margin(egui::Margin::same(6))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.set_min_height(list_body_height);
                                        if editor.windows.is_empty() {
                                            ui.allocate_ui_with_layout(
                                                vec2(ui.available_width(), list_body_height),
                                                egui::Layout::centered_and_justified(
                                                    egui::Direction::TopDown,
                                                ),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(
                                                            "未检测到可选窗口，请点击刷新",
                                                        )
                                                        .size(theme::SMALL)
                                                        .color(MUTED),
                                                    );
                                                },
                                            );
                                        } else {
                                            egui::ScrollArea::vertical()
                                                .id_salt("assist-wp-running-windows")
                                                .max_height(list_body_height)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.y = 4.0;
                                                    for win in &editor.windows {
                                                        let protected =
                                                            wp.contains_process(&win.process_name);
                                                        egui::Frame::new()
                                                            .fill(if protected {
                                                                BLUE.gamma_multiply(0.12)
                                                            } else {
                                                                SURFACE
                                                            })
                                                            .stroke(Stroke::new(
                                                                1.0,
                                                                if protected {
                                                                    BLUE.gamma_multiply(0.55)
                                                                } else {
                                                                    LINE
                                                                },
                                                            ))
                                                            .corner_radius(theme::CONTROL_RADIUS)
                                                            .inner_margin(egui::Margin::symmetric(
                                                                10, 6,
                                                            ))
                                                            .show(ui, |ui| {
                                                                ui.allocate_ui_with_layout(
                                                                    vec2(
                                                                        ui.available_width(),
                                                                        34.0,
                                                                    ),
                                                                    egui::Layout::left_to_right(
                                                                        Align::Center,
                                                                    ),
                                                                    |ui| {
                                                                        ui.spacing_mut()
                                                                            .interact_size
                                                                            .y = 26.0;
                                                                        let text_w = (ui
                                                                            .available_width()
                                                                            - 66.0)
                                                                            .max(80.0);
                                                                        ui.allocate_ui_with_layout(
                                                                            vec2(text_w, 34.0),
                                                                            egui::Layout::top_down(
                                                                                Align::Min,
                                                                            ),
                                                                            |ui| {
                                                                                ui.spacing_mut()
                                                                                    .item_spacing
                                                                                    .y = 1.0;
                                                                                let title = if win
                                                                                    .title
                                                                                    .is_empty()
                                                                                {
                                                                                    win.process_name
                                                                                        .as_str()
                                                                                } else {
                                                                                    win.title
                                                                                        .as_str()
                                                                                };
                                                                                ui.add(
                                                                                    egui::Label::new(
                                                                                        RichText::new(title).color(TEXT),
                                                                                    )
                                                                                    .truncate(),
                                                                                );
                                                                                ui.add(
                                                                                    egui::Label::new(
                                                                                        RichText::new(&win.process_name)
                                                                                            .monospace()
                                                                                            .size(theme::SMALL)
                                                                                            .color(MUTED),
                                                                                    )
                                                                                    .truncate(),
                                                                                );
                                                                            },
                                                                        );
                                                                        ui.with_layout(
                                                                            egui::Layout::right_to_left(
                                                                                Align::Center,
                                                                            ),
                                                                            |ui| {
                                                                                let btn = if protected
                                                                                {
                                                                                    egui::Button::new(
                                                                                        RichText::new("已保护")
                                                                                            .size(theme::SMALL)
                                                                                            .color(Color32::WHITE),
                                                                                    )
                                                                                    .fill(BLUE)
                                                                                    .stroke(Stroke::new(1.0, BLUE))
                                                                                    .corner_radius(theme::CONTROL_RADIUS)
                                                                                    .min_size(vec2(58.0, 26.0))
                                                                                } else {
                                                                                    crate::ui::controls::secondary("添加")
                                                                                        .min_size(vec2(58.0, 26.0))
                                                                                };
                                                                                if ui.add(btn).clicked()
                                                                                {
                                                                                    if protected {
                                                                                        wp.remove_process(&win.process_name);
                                                                                        editor.error = None;
                                                                                    } else if wp.processes.len()
                                                                                        >= WindowProtection::MAX_PROCESSES
                                                                                    {
                                                                                        editor.error = Some(format!(
                                                                                            "最多只能保护 {} 个进程",
                                                                                            WindowProtection::MAX_PROCESSES
                                                                                        ));
                                                                                    } else {
                                                                                        let label = if win.title.is_empty() {
                                                                                            ""
                                                                                        } else {
                                                                                            win.title.as_str()
                                                                                        };
                                                                                        wp.add_process(&win.process_name, label);
                                                                                        editor.error = None;
                                                                                    }
                                                                                }
                                                                            },
                                                                        );
                                                                    },
                                                                );
                                                            });
                                                    }
                                                });
                                        }
                                    });
                            },
                        );
                    });
                });

                close |= crate::ui::controls::dialog_actions(
                    ui,
                    Some(crate::ui::controls::DialogAction::new("完成")),
                    None,
                )
                .0;
            });
        if settings != original {
            match host.set_assistance(settings) {
                Ok(()) => self.save_host_settings(),
                Err(error) => self.status = StatusMessage::error(error.to_string()),
            }
        }
        if !close && !modal.should_close() {
            self.center_ui.host_assist_window_protection = Some(editor);
        }
        true
    }

    fn assist_password_dialog(&mut self, ctx: &egui::Context) -> bool {
        let Some(mut editor) = self.center_ui.host_assist_password.take() else {
            return false;
        };
        if editor.generation != self.login_generation || self.logout_pending {
            return false;
        }
        let Some(host) = self.host.clone() else {
            return false;
        };
        let mut save = false;
        let mut cancel = false;
        let response = egui::Modal::new(egui::Id::new("host-assist-password-editor"))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(theme::MESSAGE_DIALOG_WIDTH);
                cancel = crate::ui::controls::dialog_header(
                    ui,
                    "自定义密码",
                    crate::ui::controls::DialogIcon::Edit,
                    true,
                );
                ui.label(RichText::new("8至16位字母和数字，必须同时包含两者").color(MUTED));
                ui.add_space(12.0);
                ui.label(RichText::new("新密码").color(MUTED));
                let code_input = ui.add_sized(
                    [ui.available_width(), theme::CONTROL_HEIGHT],
                    singleline_input(&mut editor.code)
                        .password(!editor.visible)
                        .char_limit(128),
                );
                ui.label(RichText::new("再次输入").color(MUTED));
                let confirm_input = ui.add_sized(
                    [ui.available_width(), theme::CONTROL_HEIGHT],
                    singleline_input(&mut editor.confirmation)
                        .password(!editor.visible)
                        .char_limit(128),
                );
                ui.checkbox(&mut editor.visible, "显示密码");
                let valid = Settings::valid_custom_code(&editor.code);
                let matching = editor.code == editor.confirmation;
                let can_save = valid && matching && !host.status().saving;
                if editor.focus {
                    code_input.request_focus();
                    editor.focus = false;
                }
                if can_save
                    && (code_input.lost_focus() || confirm_input.lost_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                {
                    save = true;
                }
                if !editor.code.is_empty() && !valid {
                    ui.colored_label(AMBER, "密码不符合格式要求");
                } else if !editor.confirmation.is_empty() && !matching {
                    ui.colored_label(AMBER, "两次输入的密码不一致");
                }
                let disabled_hint = if host.status().saving {
                    "正在保存设置，请稍候"
                } else if !valid {
                    "请输入 8至16位且同时包含字母和数字的密码"
                } else {
                    "请再次输入相同的密码"
                };
                let (accept, dismiss) = crate::ui::controls::dialog_actions(
                    ui,
                    Some(
                        crate::ui::controls::DialogAction::new("保存并应用")
                            .enabled(can_save)
                            .disabled_hint(disabled_hint),
                    ),
                    Some("取消"),
                );
                save |= accept;
                cancel |= dismiss;
            });
        if save {
            self.center_ui.host_assist_settings_open = true;
            self.center_ui.host_assist_show_code = false;
            let mut settings = host.assistance.settings();
            settings.custom_code = std::mem::take(&mut editor.code);
            settings.passwords = editor.passwords;
            if settings.mode == Mode::Confirmation {
                settings.mode = Mode::Password;
            }
            match host.set_assistance(settings) {
                Ok(()) => self.save_host_settings(),
                Err(error) => self.status = StatusMessage::error(error.to_string()),
            }
        } else if !cancel && !response.should_close() {
            self.center_ui.host_assist_password = Some(editor);
        } else {
            self.center_ui.host_assist_settings_open = true;
        }
        true
    }

    fn assist_settings_dialog(&mut self, ctx: &egui::Context) -> bool {
        if !self.center_ui.host_assist_settings_open {
            return false;
        }
        let Some(host) = self.host.clone() else {
            return false;
        };
        let original = host.assistance.settings();
        let mut settings = original.clone();
        let original_clipboard = host.clipboard_settings();
        let mut clipboard = original_clipboard;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::new("host-assist-settings"))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(theme::MESSAGE_DIALOG_WIDTH);
                close = crate::ui::controls::dialog_header(
                    ui,
                    "远程协助设置",
                    crate::ui::controls::DialogIcon::Info,
                    true,
                );
                ui.add_enabled_ui(!host.status().saving, |ui| {
                    ui.label(RichText::new("验证方式").color(MUTED));
                    egui::ComboBox::from_id_salt("host-assist-mode")
                        .width(ui.available_width())
                        .selected_text(settings.mode.label())
                        .show_ui(ui, |ui| {
                            for mode in Mode::ALL {
                                ui.selectable_value(&mut settings.mode, mode, mode.label());
                            }
                        });
                    if settings.mode.needs_password() {
                        ui.add_space(12.0);
                        ui.label(RichText::new("密码类型").color(MUTED));
                        let mut selected = settings.passwords;
                        egui::ComboBox::from_id_salt("host-assist-passwords")
                            .width(ui.available_width())
                            .selected_text(selected.label())
                            .show_ui(ui, |ui| {
                                for choice in Passwords::ALL {
                                    ui.selectable_value(&mut selected, choice, choice.label());
                                }
                            });
                        if selected != settings.passwords {
                            if selected.custom() && settings.custom_code.is_empty() {
                                self.edit_assist_password(selected);
                            } else {
                                settings.passwords = selected;
                            }
                        }
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.label("自定义密码");
                            ui.label(
                                RichText::new(if settings.custom_code.is_empty() {
                                    "未设置"
                                } else {
                                    "已设置"
                                })
                                .color(MUTED),
                            );
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(crate::ui::controls::secondary(
                                        if settings.custom_code.is_empty() {
                                            "设置密码"
                                        } else {
                                            "修改密码"
                                        },
                                    ))
                                    .clicked()
                                {
                                    self.edit_assist_password(
                                        if settings.passwords == Passwords::Random {
                                            Passwords::Custom
                                        } else {
                                            settings.passwords
                                        },
                                    );
                                }
                            });
                        });
                    }
                    if host.is_guest() {
                        ui.add_space(12.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label("剪贴板同步");
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                crate::ui::controls::switch(ui, &mut clipboard.enabled);
                            });
                        });
                        ui.add_enabled_ui(clipboard.enabled, |ui| {
                            ui.horizontal(|ui| {
                                ui.label("文件复制粘贴");
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    crate::ui::controls::switch(ui, &mut clipboard.files)
                                        .on_disabled_hover_text("请先开启剪贴板同步");
                                });
                            });
                        });
                    }
                });
                close |= crate::ui::controls::dialog_actions(
                    ui,
                    Some(crate::ui::controls::DialogAction::new("完成")),
                    None,
                )
                .0;
            });
        if clipboard != original_clipboard {
            match host.set_clipboard_settings(clipboard) {
                Ok(()) => self.save_host_settings(),
                Err(error) => self.status = StatusMessage::error(error.to_string()),
            }
        }
        if settings != original {
            self.center_ui.host_assist_show_code = false;
            match host.set_assistance(settings) {
                Ok(()) => self.save_host_settings(),
                Err(error) => self.status = StatusMessage::error(error.to_string()),
            }
        }
        if close || modal.should_close() {
            self.center_ui.host_assist_settings_open = false;
        }
        true
    }
}
