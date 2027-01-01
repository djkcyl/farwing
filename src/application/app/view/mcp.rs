//! Native MCP configuration, permissions, live supervision, and audit log page.

use super::*;
use crate::mcp::config_gen::{
    SKILL_MARKDOWN, SnippetOptions, build_ai_setup_prompt, build_mcp_json, current_executable_path,
};
use crate::mcp::policy::{
    AuditEntry, LocalMcpSettings, PermissionProfile, generate_http_token, open_audit_directory,
    read_recent_audit_entries,
};
use crate::mcp::{McpRunMode, McpTransport};
use crate::ui::controls::{diagnostics_empty, diagnostics_table};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum McpTab {
    #[default]
    Setup,
    Service,
    Sessions,
    Audit,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PreviewKind {
    #[default]
    Prompt,
    Json,
    Skill,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum DeviceScopeMode {
    #[default]
    All,
    Allowlist,
    Denylist,
}

impl DeviceScopeMode {
    fn from_settings(settings: &LocalMcpSettings) -> Self {
        if !settings.allow_devices.is_empty() {
            Self::Allowlist
        } else if !settings.deny_devices.is_empty() {
            Self::Denylist
        } else {
            Self::All
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "全部设备",
            Self::Allowlist => "仅白名单设备",
            Self::Denylist => "排除指定设备",
        }
    }
}

pub(super) struct McpPageState {
    exe_path: String,
    tab: McpTab,
    preview: PreviewKind,
    transport: McpTransport,
    mode: McpRunMode,
    include_device_filters: bool,
    show_token: bool,
    port_input: String,
    idle_secs_input: String,
    scope_mode: DeviceScopeMode,
    audit_entries: Vec<AuditEntry>,
    audit_loaded_at: Option<Instant>,
}

impl Default for McpPageState {
    fn default() -> Self {
        let settings = crate::mcp::policy::load_local_settings();
        Self {
            exe_path: current_executable_path(),
            tab: McpTab::Setup,
            preview: PreviewKind::Prompt,
            transport: McpTransport::Stdio,
            mode: McpRunMode::Auto,
            include_device_filters: false,
            show_token: false,
            port_input: settings.http_port.to_string(),
            idle_secs_input: settings.video_idle_downgrade_secs.to_string(),
            scope_mode: DeviceScopeMode::from_settings(&settings),
            audit_entries: Vec::new(),
            audit_loaded_at: None,
        }
    }
}

impl McpPageState {
    fn refresh_audit_if_needed(&mut self, force: bool) {
        let stale = self
            .audit_loaded_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
        if force || stale {
            self.audit_entries = read_recent_audit_entries(50);
            self.audit_loaded_at = Some(Instant::now());
        }
    }
}

fn profile_label(profile: PermissionProfile) -> &'static str {
    match profile {
        PermissionProfile::Readonly => "只读",
        PermissionProfile::Operator => "标准",
        PermissionProfile::Admin => "管理员",
    }
}

fn transport_label(transport: McpTransport) -> &'static str {
    match transport {
        McpTransport::Stdio => "stdio",
        McpTransport::Http => "Streamable HTTP",
    }
}

fn run_mode_label(mode: McpRunMode) -> &'static str {
    match mode {
        McpRunMode::Auto => "自动",
        McpRunMode::Attach => "仅协同",
        McpRunMode::Standalone => "独立无头",
        McpRunMode::GuiHost => "自动拉起宿主",
    }
}

fn copy_action_button(ui: &mut egui::Ui, salt: &str, label: &str, text: &str, is_primary: bool) {
    let copied_id = ui.id().with(("mcp-copy", salt));
    let fingerprint = egui::Id::new(text);
    let copied = ui
        .ctx()
        .data(|data| data.get_temp::<(Instant, egui::Id)>(copied_id))
        .filter(|(at, which)| *which == fingerprint && at.elapsed() < Duration::from_secs(2));
    if copied.is_none() {
        ui.ctx()
            .data_mut(|data| data.remove::<(Instant, egui::Id)>(copied_id));
    }
    let display = if copied.is_some() { "已复制" } else { label };
    let clicked = if is_primary {
        ui.add(primary(display)).clicked()
    } else {
        ui.add(crate::ui::controls::secondary(display)).clicked()
    };
    if clicked {
        ui.ctx().copy_text(text.to_owned());
        ui.ctx()
            .data_mut(|data| data.insert_temp(copied_id, (Instant::now(), fingerprint)));
        ui.ctx().request_repaint();
    }
    if let Some((at, _)) = copied {
        ui.ctx()
            .request_repaint_after(Duration::from_secs(2).saturating_sub(at.elapsed()));
    }
}

impl DeviceCenterApp {
    pub(super) fn apply_mcp_settings(&mut self, mut next: LocalMcpSettings) {
        if next.http_enabled {
            next.ensure_http_token();
        }
        self.mcp_settings = next.clone();
        self.center_ui.mcp.port_input = next.http_port.to_string();
        self.center_ui.mcp.idle_secs_input = next.video_idle_downgrade_secs.to_string();
        let _ = self
            .worker
            .commands
            .send(GuiCommand::UpdateMcpSettings(next));
    }

    pub(super) fn mcp_page(&mut self, ui: &mut egui::Ui) {
        let runtime_status = crate::mcp::engine::gui_runtime_status();
        let supervised = crate::mcp::input_guard::active_supervised_devices();

        // Clean header matching native pages (`diagnostics_page`, `assist_page`, `logs_page`)
        ui.horizontal(|ui| {
            ui.set_min_height(theme::CONTROL_HEIGHT);
            ui.label(RichText::new("MCP 服务").size(theme::TITLE).strong());
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let (badge_label, badge_color) = if runtime_status.bridge_clients > 0 {
                    (format!("已连接 {}", runtime_status.bridge_clients), GREEN)
                } else if runtime_status.bridge_enabled || runtime_status.http_running {
                    ("已就绪".to_owned(), GREEN)
                } else {
                    ("未启用".to_owned(), MUTED)
                };
                let (rect, _) = ui
                    .allocate_exact_size(vec2(88.0, theme::DEVICE_STATUS_SIZE[1]), Sense::hover());
                crate::ui::controls::device_status_badge(ui, rect, &badge_label, badge_color);
            });
        });

        ui.add_space(12.0);

        // Top tab bar aligned with `diagnostics_panel`
        let sessions_tab_label = if supervised.is_empty() {
            "活跃会话".to_owned()
        } else {
            format!("活跃会话 ({})", supervised.len())
        };
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = vec2(theme::DIAGNOSTICS_GAP, 4.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.center_ui.mcp.tab, McpTab::Setup, "接入配置");
                ui.selectable_value(&mut self.center_ui.mcp.tab, McpTab::Service, "服务与权限");
                ui.selectable_value(
                    &mut self.center_ui.mcp.tab,
                    McpTab::Sessions,
                    &sessions_tab_label,
                );
                ui.selectable_value(&mut self.center_ui.mcp.tab, McpTab::Audit, "审计日志");
            });
        });
        ui.separator();
        ui.add_space(12.0);

        let mut settings = self.mcp_settings.clone();
        let mut settings_dirty = false;

        match self.center_ui.mcp.tab {
            McpTab::Setup => {
                self.mcp_setup_tab(ui, &mut settings, &mut settings_dirty);
            }
            McpTab::Service => {
                self.mcp_service_tab(ui, &runtime_status, &mut settings, &mut settings_dirty);
            }
            McpTab::Sessions => {
                self.mcp_sessions_tab(ui, &supervised);
            }
            McpTab::Audit => {
                self.mcp_audit_tab(ui);
            }
        }

        if settings_dirty {
            self.apply_mcp_settings(settings);
        }
    }

    fn mcp_setup_tab(
        &mut self,
        ui: &mut egui::Ui,
        settings: &mut LocalMcpSettings,
        settings_dirty: &mut bool,
    ) {
        let opts = SnippetOptions {
            transport: self.center_ui.mcp.transport,
            mode: self.center_ui.mcp.mode,
            profile: settings.default_profile,
            include_device_filters: self.center_ui.mcp.include_device_filters,
        };
        let ai_prompt = build_ai_setup_prompt(&self.center_ui.mcp.exe_path, &opts, settings);
        let json_snippet = build_mcp_json(&self.center_ui.mcp.exe_path, &opts, settings);

        crate::ui::controls::page_scroll("center-mcp-setup").show(ui, |ui| {
            crate::ui::controls::section_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                assist_components::header(
                    ui,
                    "客户端配置",
                    Some("发送配置提示词给 AI 自动写入，或手动复制 JSON / Skill"),
                    |ui| {
                        copy_action_button(ui, "prompt", "复制配置提示词", &ai_prompt, true);
                        match self.center_ui.mcp.preview {
                            PreviewKind::Skill => {
                                copy_action_button(
                                    ui,
                                    "skill",
                                    "复制 Skill",
                                    SKILL_MARKDOWN,
                                    false,
                                );
                            }
                            PreviewKind::Prompt | PreviewKind::Json => {
                                copy_action_button(ui, "json", "复制 JSON", &json_snippet, false);
                            }
                        }
                    },
                );
                ui.separator();

                egui::Frame::new()
                    .inner_margin(theme::ASSIST_CARD_MARGIN)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 12.0;

                        // Compact single-row parameters
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("传输方式").color(MUTED));
                            egui::ComboBox::from_id_salt("mcp-setup-transport")
                                .width(156.0)
                                .selected_text(transport_label(self.center_ui.mcp.transport))
                                .show_ui(ui, |ui| {
                                    for t in [McpTransport::Stdio, McpTransport::Http] {
                                        ui.selectable_value(
                                            &mut self.center_ui.mcp.transport,
                                            t,
                                            transport_label(t),
                                        );
                                    }
                                });

                            if self.center_ui.mcp.transport == McpTransport::Stdio {
                                ui.add_space(12.0);
                                ui.label(RichText::new("运行模式").color(MUTED));
                                egui::ComboBox::from_id_salt("mcp-setup-mode")
                                    .width(136.0)
                                    .selected_text(run_mode_label(self.center_ui.mcp.mode))
                                    .show_ui(ui, |ui| {
                                        for m in [
                                            McpRunMode::Auto,
                                            McpRunMode::Attach,
                                            McpRunMode::Standalone,
                                            McpRunMode::GuiHost,
                                        ] {
                                            ui.selectable_value(
                                                &mut self.center_ui.mcp.mode,
                                                m,
                                                run_mode_label(m),
                                            );
                                        }
                                    });
                            } else if !settings.http_enabled {
                                ui.add_space(8.0);
                                ui.label(RichText::new("本地 HTTP 未启用").small().color(AMBER));
                                if ui.add(crate::ui::controls::secondary("启用")).clicked() {
                                    settings.http_enabled = true;
                                    settings.ensure_http_token();
                                    *settings_dirty = true;
                                }
                            }

                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.selectable_value(
                                    &mut self.center_ui.mcp.preview,
                                    PreviewKind::Skill,
                                    "Skill",
                                );
                                ui.selectable_value(
                                    &mut self.center_ui.mcp.preview,
                                    PreviewKind::Json,
                                    "JSON",
                                );
                                ui.selectable_value(
                                    &mut self.center_ui.mcp.preview,
                                    PreviewKind::Prompt,
                                    "AI 提示词",
                                );
                            });
                        });

                        // Clean selectable document/code viewer (no fake editable TextEdit)
                        egui::Frame::new()
                            .fill(BG)
                            .stroke(Stroke::new(1.0, LINE))
                            .corner_radius(theme::CONTROL_RADIUS)
                            .inner_margin(egui::Margin::symmetric(14, 12))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                egui::ScrollArea::vertical()
                                    .id_salt("mcp-snippet-viewer")
                                    .max_height(320.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| match self.center_ui.mcp.preview {
                                        PreviewKind::Prompt => {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&ai_prompt)
                                                        .size(theme::COMPACT_TEXT)
                                                        .color(TEXT),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                        }
                                        PreviewKind::Json => {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&json_snippet)
                                                        .monospace()
                                                        .size(theme::COMPACT_TEXT)
                                                        .color(TEXT),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                        }
                                        PreviewKind::Skill => {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(SKILL_MARKDOWN)
                                                        .size(theme::COMPACT_TEXT)
                                                        .color(TEXT),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                        }
                                    });
                            });
                    });
            });
        });
    }

    fn mcp_service_tab(
        &mut self,
        ui: &mut egui::Ui,
        runtime_status: &crate::mcp::engine::McpGuiRuntimeStatus,
        settings: &mut LocalMcpSettings,
        settings_dirty: &mut bool,
    ) {
        crate::ui::controls::page_scroll("center-mcp-service").show(ui, |ui| {
            // Section 1: Local service endpoints (exact `settings_page` form_row cadence)
            ui.label(RichText::new("本地服务").size(theme::SECTION).strong());
            ui.add_space(8.0);

            let mut bridge_enabled = settings.gui_bridge_enabled;
            form_row(
                ui,
                "本地协同",
                "复用控制中心登录态，支持画面围观与接管",
                |ui| {
                    crate::ui::controls::switch(ui, &mut bridge_enabled);
                },
            );
            if bridge_enabled != settings.gui_bridge_enabled {
                settings.gui_bridge_enabled = bridge_enabled;
                *settings_dirty = true;
            }

            let mut http_enabled = settings.http_enabled;
            form_row(
                ui,
                "本地 HTTP 服务",
                "仅监听 127.0.0.1，需携带 Bearer 令牌访问",
                |ui| {
                    crate::ui::controls::switch(ui, &mut http_enabled);
                },
            );
            if http_enabled != settings.http_enabled {
                settings.http_enabled = http_enabled;
                if http_enabled {
                    settings.ensure_http_token();
                }
                *settings_dirty = true;
            }

            if settings.http_enabled {
                form_row(
                    ui,
                    "监听端口",
                    "1024–65535，应用后立即重启监听",
                    |ui| {
                        let apply_clicked =
                            ui.add(crate::ui::controls::secondary("应用")).clicked();
                        let resp = ui.add_sized(
                            [166.0, theme::CONTROL_HEIGHT],
                            singleline_input(&mut self.center_ui.mcp.port_input),
                        );
                        if apply_clicked
                            || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                        {
                            if let Ok(p) = self.center_ui.mcp.port_input.trim().parse::<u16>()
                                && p >= 1024
                            {
                                if p != settings.http_port {
                                    settings.http_port = p;
                                    *settings_dirty = true;
                                }
                            } else {
                                self.status =
                                    StatusMessage::warning("端口必须在 1024 到 65535 之间");
                                self.center_ui.mcp.port_input = settings.http_port.to_string();
                            }
                        }
                    },
                );

                let endpoint = format!("http://127.0.0.1:{}/mcp", settings.http_port);
                form_row(
                    ui,
                    "接入地址",
                    "点击即可复制本地 Endpoint",
                    |ui| {
                        assist_components::copy_value(
                            ui,
                            "mcp-endpoint",
                            vec2(238.0, theme::CONTROL_HEIGHT),
                            RichText::new(&endpoint)
                                .monospace()
                                .size(theme::COMPACT_TEXT)
                                .color(TEXT),
                            Some(endpoint.as_str()),
                            "已复制地址",
                        );
                    },
                );

                form_row(
                    ui,
                    "访问令牌",
                    "点击复制，可在右侧显示或重新生成",
                    |ui| {
                        if assist_components::glyph(ui, Icon::Refresh, "重新生成令牌", MUTED)
                            .clicked()
                        {
                            settings.http_token = generate_http_token();
                            *settings_dirty = true;
                        }
                        crate::ui::controls::visibility_button(
                            ui,
                            &mut self.center_ui.mcp.show_token,
                        );
                        let masked = if self.center_ui.mcp.show_token {
                            settings.http_token.clone()
                        } else {
                            "••••••••••••••••".to_owned()
                        };
                        assist_components::copy_value(
                            ui,
                            "mcp-token",
                            vec2(154.0, theme::CONTROL_HEIGHT),
                            RichText::new(masked)
                                .monospace()
                                .size(theme::COMPACT_TEXT)
                                .color(TEXT),
                            (!settings.http_token.is_empty())
                                .then_some(settings.http_token.as_str()),
                            "已复制令牌",
                        );
                    },
                );

                if let Some(err) = &runtime_status.http_error {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("HTTP 启动失败：{err}"))
                            .size(theme::SMALL)
                            .color(RED),
                    );
                }
            }

            // Section 2: Permissions & device scope
            section(ui, "权限与范围");

            let mut profile = settings.default_profile;
            form_row(
                ui,
                "权限档位",
                "控制开放给 AI 的工具上限；具体调用由客户端审批",
                |ui| {
                    egui::ComboBox::from_id_salt("mcp-profile")
                        .width(238.0)
                        .selected_text(profile_label(profile))
                        .show_ui(ui, |ui| {
                            for p in [
                                PermissionProfile::Readonly,
                                PermissionProfile::Operator,
                                PermissionProfile::Admin,
                            ] {
                                ui.selectable_value(&mut profile, p, profile_label(p));
                            }
                        });
                },
            );
            if profile != settings.default_profile {
                settings.default_profile = profile;
                *settings_dirty = true;
            }

            form_row(
                ui,
                "空闲释放视频（秒）",
                "闲置后释放远端编码器；0 表示不自动释放",
                |ui| {
                    let apply_clicked = ui.add(crate::ui::controls::secondary("应用")).clicked();
                    let resp = ui.add_sized(
                        [166.0, theme::CONTROL_HEIGHT],
                        singleline_input(&mut self.center_ui.mcp.idle_secs_input),
                    );
                    if apply_clicked
                        || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                    {
                        if let Ok(secs) = self.center_ui.mcp.idle_secs_input.trim().parse::<u64>() {
                            let clamped = secs.min(86_400);
                            if clamped != settings.video_idle_downgrade_secs {
                                settings.video_idle_downgrade_secs = clamped;
                                *settings_dirty = true;
                            }
                        } else {
                            self.center_ui.mcp.idle_secs_input =
                                settings.video_idle_downgrade_secs.to_string();
                        }
                    }
                },
            );

            let prev_scope = self.center_ui.mcp.scope_mode;
            form_row(
                ui,
                "自有设备范围",
                "限制 AI 可访问的账号绑定设备",
                |ui| {
                    egui::ComboBox::from_id_salt("mcp-device-scope")
                        .width(238.0)
                        .selected_text(self.center_ui.mcp.scope_mode.label())
                        .show_ui(ui, |ui| {
                            for mode in [
                                DeviceScopeMode::All,
                                DeviceScopeMode::Allowlist,
                                DeviceScopeMode::Denylist,
                            ] {
                                ui.selectable_value(
                                    &mut self.center_ui.mcp.scope_mode,
                                    mode,
                                    mode.label(),
                                );
                            }
                        });
                },
            );
            if self.center_ui.mcp.scope_mode != prev_scope {
                match self.center_ui.mcp.scope_mode {
                    DeviceScopeMode::All => {
                        if !settings.allow_devices.is_empty() || !settings.deny_devices.is_empty() {
                            settings.allow_devices.clear();
                            settings.deny_devices.clear();
                            *settings_dirty = true;
                        }
                    }
                    DeviceScopeMode::Allowlist => {
                        if !settings.deny_devices.is_empty() {
                            settings.deny_devices.clear();
                            *settings_dirty = true;
                        }
                    }
                    DeviceScopeMode::Denylist => {
                        if !settings.allow_devices.is_empty() {
                            settings.allow_devices.clear();
                            *settings_dirty = true;
                        }
                    }
                }
            }

            if self.center_ui.mcp.scope_mode != DeviceScopeMode::All
                && let Some(list) = &self.devices
            {
                let candidates: Vec<&DeviceInfo> = list
                    .my_binded_devices
                    .iter()
                    .filter(|d| d.device_id != list.current_device.device_id)
                    .collect();
                if !candidates.is_empty() {
                    ui.add_space(6.0);
                    crate::ui::controls::section_frame().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::Frame::new()
                            .inner_margin(egui::Margin::symmetric(14, 6))
                            .show(ui, |ui| {
                                for (idx, dev) in candidates.iter().enumerate() {
                                    ui.horizontal(|ui| {
                                        ui.set_min_height(theme::CONTROL_HEIGHT);
                                        let mut checked = match self.center_ui.mcp.scope_mode {
                                            DeviceScopeMode::Allowlist => {
                                                settings.allow_devices.contains(&dev.device_id)
                                            }
                                            DeviceScopeMode::Denylist => {
                                                settings.deny_devices.contains(&dev.device_id)
                                            }
                                            DeviceScopeMode::All => false,
                                        };
                                        if ui.checkbox(&mut checked, "").changed() {
                                            match self.center_ui.mcp.scope_mode {
                                                DeviceScopeMode::Allowlist => {
                                                    if checked {
                                                        settings
                                                            .allow_devices
                                                            .insert(dev.device_id.clone());
                                                    } else {
                                                        settings
                                                            .allow_devices
                                                            .remove(&dev.device_id);
                                                    }
                                                }
                                                DeviceScopeMode::Denylist => {
                                                    if checked {
                                                        settings
                                                            .deny_devices
                                                            .insert(dev.device_id.clone());
                                                    } else {
                                                        settings
                                                            .deny_devices
                                                            .remove(&dev.device_id);
                                                    }
                                                }
                                                DeviceScopeMode::All => {}
                                            }
                                            *settings_dirty = true;
                                        }
                                        ui.label(display_alias(dev));
                                        ui.label(
                                            RichText::new(dev.platform_label())
                                                .size(theme::SMALL)
                                                .color(MUTED),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(dev.status_label())
                                                        .size(theme::SMALL)
                                                        .color(if dev.is_connected() {
                                                            GREEN
                                                        } else {
                                                            MUTED
                                                        }),
                                                );
                                            },
                                        );
                                    });
                                    if idx + 1 < candidates.len() {
                                        ui.separator();
                                    }
                                }
                            });
                    });
                    ui.add_space(6.0);
                    form_row(
                        ui,
                        "CLI 参数附带设备过滤",
                        "生成 stdio 配置时一并写入设备参数",
                        |ui| {
                            crate::ui::controls::switch(
                                ui,
                                &mut self.center_ui.mcp.include_device_filters,
                            );
                        },
                    );
                }
            }
        });
    }

    fn mcp_sessions_tab(
        &mut self,
        ui: &mut egui::Ui,
        supervised: &[crate::mcp::input_guard::SupervisionStatus],
    ) {
        if supervised.is_empty() {
            diagnostics_empty(ui, "当前没有活跃的 MCP 会话");
            return;
        }
        crate::ui::controls::page_scroll("center-mcp-sessions").show(ui, |ui| {
            crate::ui::controls::section_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        for (idx, item) in supervised.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.set_min_height(48.0);
                                let dot_color = if item.paused_by_user { AMBER } else { BLUE };
                                let (dot, _) =
                                    ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                                ui.painter().circle_filled(dot.center(), 3.5, dot_color);

                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.label(RichText::new(&item.alias).strong());
                                    let kind = if item.is_assistance {
                                        match &item.assist_connect_id {
                                            Some(cid) => format!(
                                                "远程协助 {}",
                                                assist_components::grouped_id(cid)
                                            ),
                                            None => "远程协助".to_owned(),
                                        }
                                    } else {
                                        "自有设备".to_owned()
                                    };
                                    let status = if item.paused_by_user {
                                        "已暂停（用户接管中）"
                                    } else {
                                        "控制中"
                                    };
                                    let elapsed = controlled_caption::duration(
                                        item.started_at.elapsed().as_secs(),
                                    );
                                    ui.label(
                                        RichText::new(format!("{kind} · {status} · {elapsed}"))
                                            .size(theme::SMALL)
                                            .color(MUTED),
                                    );
                                });

                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    if ui.add(crate::ui::controls::danger("中止")).clicked() {
                                        crate::mcp::input_guard::abort_mcp_control(Some(
                                            &item.device_id,
                                        ));
                                    }
                                    let toggle_label = if item.paused_by_user {
                                        "交还"
                                    } else {
                                        "接管"
                                    };
                                    if ui
                                        .add(crate::ui::controls::secondary(toggle_label))
                                        .clicked()
                                    {
                                        crate::mcp::input_guard::set_paused_by_user(
                                            &item.device_id,
                                            !item.paused_by_user,
                                        );
                                    }
                                    if ui.add(crate::ui::controls::secondary("查看画面")).clicked()
                                    {
                                        self.open_or_focus_mcp_viewer(&item.device_id);
                                    }
                                });
                            });
                            if idx + 1 < supervised.len() {
                                ui.separator();
                            }
                        }
                    });
            });
        });
    }

    fn mcp_audit_tab(&mut self, ui: &mut egui::Ui) {
        self.center_ui.mcp.refresh_audit_if_needed(false);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("最近 50 条调用记录，密码与令牌已脱敏")
                    .size(theme::SMALL)
                    .color(MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(crate::ui::controls::secondary("打开日志目录"))
                    .clicked()
                    && let Err(err) = open_audit_directory()
                {
                    self.status = StatusMessage::error(format!("打开审计日志目录失败：{err:#}"));
                }
                if ui.add(crate::ui::controls::secondary("刷新")).clicked() {
                    self.center_ui.mcp.refresh_audit_if_needed(true);
                }
            });
        });
        ui.add_space(10.0);

        if self.center_ui.mcp.audit_entries.is_empty() {
            diagnostics_empty(ui, "暂无调用记录");
            return;
        }

        let entries = &self.center_ui.mcp.audit_entries;
        let rows: Vec<Vec<String>> = entries
            .iter()
            .map(|e| {
                let ts = e.ts.get(11..19).unwrap_or(e.ts.as_str()).to_owned();
                let target = e.device_id.as_deref().unwrap_or("—").to_owned();
                let status = if e.ok {
                    "成功".to_owned()
                } else if e.summary.is_empty() {
                    "失败".to_owned()
                } else {
                    format!("失败：{}", e.summary)
                };
                vec![
                    ts,
                    e.tool.clone(),
                    target,
                    status,
                    format!("{} ms", e.elapsed_ms),
                ]
            })
            .collect();

        crate::ui::controls::page_scroll("center-mcp-audit").show(ui, |ui| {
            diagnostics_table(
                ui,
                &["时间", "工具", "目标", "结果", "耗时"],
                &rows,
                |row, col| match col {
                    0 | 4 => MUTED,
                    3 => {
                        if entries[row].ok {
                            GREEN
                        } else {
                            RED
                        }
                    }
                    _ => TEXT,
                },
            );
        });
    }
}
