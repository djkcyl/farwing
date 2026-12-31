use super::*;

pub(super) struct AdminTerminalAuthDialog {
    password: String,
    error: Option<String>,
    focus: bool,
}

impl AdminTerminalAuthDialog {
    fn new() -> Self {
        Self {
            password: String::new(),
            error: None,
            focus: true,
        }
    }
}

impl Drop for AdminTerminalAuthDialog {
    fn drop(&mut self) {
        unsafe {
            for b in self.password.as_bytes_mut() {
                std::ptr::write_volatile(b, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        self.password.clear();
    }
}

impl DeviceCenterApp {
    pub(super) fn admin_terminal_auth_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.center_ui.admin_terminal_auth.take() else {
            return;
        };
        let mut keep_open = true;
        let mut submit = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::new("admin-terminal-auth-modal"))
            .frame(crate::ui::controls::dialog_frame())
            .show(ctx, |ui| {
                ui.set_min_width(360.0);
                ui.set_max_width(400.0);
                ui.label(RichText::new("验证 Windows 账户密码").strong().size(15.0));
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "当前设备正处于被控会话中。为防止远端静默提权，开启「允许管理员权限终端」需要验证当前 Windows 账户登录密码。",
                    )
                    .small()
                    .color(MUTED),
                );
                ui.add_space(10.0);
                let input = ui.add_sized(
                    [ui.available_width(), 30.0],
                    egui::TextEdit::singleline(&mut dialog.password)
                        .password(true)
                        .hint_text("输入当前 Windows 账户密码"),
                );
                if dialog.focus {
                    input.request_focus();
                    dialog.focus = false;
                }
                if input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                if let Some(err) = &dialog.error {
                    ui.add_space(6.0);
                    ui.colored_label(RED, err);
                }
                ui.add_space(12.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(crate::ui::controls::primary("验证并开启")).clicked() {
                        submit = true;
                    }
                    if ui.add(crate::ui::controls::secondary("取消")).clicked() {
                        cancel = true;
                    }
                });
            });
        if cancel {
            keep_open = false;
        } else if submit {
            if dialog.password.is_empty() {
                dialog.error = Some("请输入 Windows 账户密码".into());
                dialog.focus = true;
            } else {
                let mut pw = std::mem::take(&mut dialog.password);
                match crate::features::terminal::host::auth::verify_current_user_password(&mut pw) {
                    crate::features::terminal::host::auth::UnlockOutcome::Verified
                    | crate::features::terminal::host::auth::UnlockOutcome::AlreadyUnlocked => {
                        keep_open = false;
                        if let Some(host) = self.host.as_ref() {
                            match host.set_terminal_admin_allowed(true) {
                                Ok(()) => self.save_host_settings(),
                                Err(error) => {
                                    self.status = StatusMessage::error(error.to_string());
                                }
                            }
                        }
                    }
                    crate::features::terminal::host::auth::UnlockOutcome::PasswordError => {
                        dialog.error = Some("Windows 账户密码错误".into());
                        dialog.focus = true;
                    }
                    crate::features::terminal::host::auth::UnlockOutcome::Unavailable(_) => {
                        dialog.error =
                            Some("无法验证当前 Windows 账户密码，请断开被控连接后再开启".into());
                        dialog.focus = true;
                    }
                }
            }
        }
        if keep_open {
            self.center_ui.admin_terminal_auth = Some(dialog);
        }
    }
    pub(super) fn notification_settings(&mut self, ui: &mut egui::Ui) {
        section(ui, "远程访问通知");
        let mut mode = self.notifications.mode;
        form_row(
            ui,
            "通知方式",
            "连接与文件传输状态；Windows 通知受系统通知和勿扰设置影响",
            |ui| {
                egui::ComboBox::from_id_salt("remote-notification-mode")
                    .width(238.)
                    .selected_text(mode.label())
                    .show_ui(ui, |ui| {
                        for item in super::super::notifications::Mode::ALL {
                            ui.selectable_value(&mut mode, item, item.label());
                        }
                    });
            },
        );
        if mode != self.notifications.mode {
            self.notifications.set_mode(mode);
        }
        if let Some(error) = &self.notifications.error {
            ui.label(egui::RichText::new(error).color(theme::AMBER));
            if ui.add(crate::ui::controls::secondary("重试通知")).clicked() {
                self.notifications.set_mode(mode);
            }
        }
        if ui
            .add_enabled(
                self.notifications.available(),
                crate::ui::controls::secondary("查看当前通知"),
            )
            .on_disabled_hover_text("当前没有待查看的被控通知")
            .clicked()
        {
            self.notifications.reopen();
        }
    }
    pub(super) fn save_host_settings(&mut self) {
        if self
            .worker
            .commands
            .send(GuiCommand::SaveHostSettings {
                generation: self.login_generation,
            })
            .is_err()
        {
            self.status = StatusMessage::error("设置服务已停止，请重新打开程序后确认被控设置");
        }
    }
    pub(super) fn host_settings(&mut self, ui: &mut egui::Ui) {
        ui.add_enabled_ui(!self.maintenance_busy(), |ui| {
            self.host_settings_controls(ui)
        });
    }
    fn host_access_settings(&mut self, ui: &mut egui::Ui, host: &crate::features::host::Handle) {
        let guest = host.is_guest();
        let mut files = host.file_transfer_allowed();
        let mut ports = host.port_mapping_allowed();
        let mut terminal = host.terminal_allowed();
        let mut terminal_admin = host.terminal_admin_allowed();
        let mut block_self = host.block_remote_self_control();
        let mut power = host.power_allowed();
        let mut wol = host.wol_allowed();
        let mut clipboard = host.clipboard_settings();
        let before = (
            files,
            ports,
            terminal,
            terminal_admin,
            block_self,
            power,
            wol,
            clipboard,
        );
        let enabled = usize::from(clipboard.enabled)
            + usize::from(clipboard.enabled && clipboard.files)
            + usize::from(block_self)
            + if guest {
                0
            } else {
                [
                    files,
                    ports,
                    terminal,
                    terminal && terminal_admin,
                    power,
                    wol,
                ]
                .into_iter()
                .filter(|v| *v)
                .count()
            };
        let total = if guest { 3 } else { 9 };
        let id = egui::Id::new(("host-access-settings", self.login_generation));
        let mut open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
        form_row_content(
            ui,
            "访问权限",
            &format!("已开启 {enabled} / {total} 项"),
            |ui| {
                if ui
                    .add(crate::ui::controls::secondary(if open {
                        "收起"
                    } else {
                        "展开"
                    }))
                    .clicked()
                {
                    open = !open;
                }
            },
        );
        ui.data_mut(|data| data.insert_temp(id, open));
        if open {
            ui.add_space(4.0);
            crate::ui::controls::section_frame()
                .inner_margin(theme::DIALOG_MARGIN)
                .show(ui, |ui| {
                    ui.columns(if guest { 1 } else { 2 }, |columns| {
                        let ui = &mut columns[0];
                        ui.label(RichText::new("文件与剪贴板").strong());
                        if !guest {
                            crate::ui::controls::switch_row(ui, "文件浏览与传输", &mut files);
                        }
                        crate::ui::controls::switch_row(ui, "剪贴板同步", &mut clipboard.enabled);
                        ui.add_enabled_ui(clipboard.enabled, |ui| {
                            crate::ui::controls::switch_row(
                                ui,
                                "文件复制粘贴",
                                &mut clipboard.files,
                            )
                            .on_disabled_hover_text("请先开启剪贴板同步");
                        });
                        ui.add_enabled_ui(crate::platform::window_mask::SUPPORTED, |ui| {
                            crate::ui::controls::switch_row(
                                ui,
                                "禁止远端操作本程序窗口",
                                &mut block_self,
                            )
                            .on_hover_text(
                                "远程协助及开启敏感窗口保护时始终生效；开启后同账号远程连接也无法通过键鼠操作 OpenUUYC 窗口（本机物理操作不受影响）",
                            )
                            .on_disabled_hover_text("暂仅支持 Windows 被控端");
                        });
                        if !guest {
                            let ui = &mut columns[1];
                            ui.label(RichText::new("系统与网络").strong());
                            crate::ui::controls::switch_row(ui, "关机和重启", &mut power);
                            crate::ui::controls::switch_row(ui, "端口转发", &mut ports);
                            crate::ui::controls::switch_row(ui, "远程终端", &mut terminal);
                            ui.add_enabled_ui(cfg!(windows) && terminal, |ui| {
                                crate::ui::controls::switch_row(
                                    ui,
                                    "允许管理员权限终端",
                                    &mut terminal_admin,
                                )
                                .on_hover_text(
                                    "允许主控端在远程终端中按需开启管理员权限会话（需安装系统服务或以管理员身份运行本程序）",
                                )
                                .on_disabled_hover_text(if cfg!(windows) {
                                    "请先开启远程终端"
                                } else {
                                    "Linux 暂不支持管理员权限终端提权（请在终端内使用 sudo）"
                                });
                            });
                            crate::ui::controls::switch_row(ui, "局域网唤醒协助", &mut wol);
                        }
                    });
                });
            ui.add_space(theme::MENU_GROUP_GAP);
        }
        ui.separator();
        let session_active = host.status().session_active;
        let terminal_admin_result = if terminal_admin != before.3 {
            if terminal_admin && session_active {
                self.center_ui.admin_terminal_auth = Some(AdminTerminalAuthDialog::new());
                None
            } else {
                Some(host.set_terminal_admin_allowed(terminal_admin))
            }
        } else {
            None
        };
        let results = [
            (files != before.0).then(|| host.set_file_transfer_allowed(files)),
            (ports != before.1).then(|| host.set_port_mapping_allowed(ports)),
            (terminal != before.2).then(|| host.set_terminal_allowed(terminal)),
            terminal_admin_result,
            (block_self != before.4).then(|| host.set_block_remote_self_control(block_self)),
            (power != before.5).then(|| host.set_power_allowed(power)),
            (wol != before.6).then(|| host.set_wol_allowed(wol)),
            (clipboard != before.7).then(|| host.set_clipboard_settings(clipboard)),
        ];
        let mut changed = false;
        for result in results.into_iter().flatten() {
            match result {
                Ok(()) => changed = true,
                Err(error) => self.status = StatusMessage::error(error.to_string()),
            }
        }
        if changed {
            self.save_host_settings();
        }
        let status = host.status();
        if let Some(error) = status.clipboard.error {
            ui.colored_label(RED, error);
        }
        if let Some(message) = status.power_message {
            ui.label(RichText::new(message).small().color(MUTED));
        }
    }
    fn host_settings_controls(&mut self, ui: &mut egui::Ui) {
        section(ui, "被控设置");
        let host = self.host.clone();
        let mut allowed = host.as_ref().is_some_and(|h| h.allowed());
        form_row(
            ui,
            "允许被控",
            "允许授权设备连接本机，远程协助需单独开启",
            |ui| {
                if ui
                    .add_enabled_ui(host.is_some(), |ui| {
                        crate::ui::controls::switch(ui, &mut allowed)
                    })
                    .inner
                    .changed()
                    && let Some(host) = host.as_ref()
                {
                    host.set_allowed(allowed);
                    self.save_host_settings();
                }
            },
        );
        if let Some(host) = host.as_ref() {
            if host.request_audio_devices()
                && self
                    .worker
                    .commands
                    .send(GuiCommand::RefreshHostAudioDevices {
                        generation: self.login_generation,
                    })
                    .is_err()
            {
                host.audio_devices_failed();
            }
            self.host_access_settings(ui, host);
            {
                let wp = host.assistance.window_protection();
                let saving = host.status().saving;
                let scope = if wp.apply_to_all_sessions {
                    "全部连接生效"
                } else {
                    "仅远程协助生效"
                };
                let subtitle = if wp.enabled && !wp.processes.is_empty() {
                    format!(
                        "{scope} · 已保护 {} 个进程 · {}",
                        wp.processes.len(),
                        wp.style.label()
                    )
                } else if wp.enabled {
                    format!("已开启（{scope}），请添加需保护的进程")
                } else if !wp.processes.is_empty() {
                    format!("未启用 · 已选 {} 个进程（{scope}）", wp.processes.len())
                } else {
                    "遮罩所选敏感进程的远程画面，并拦截其远程键鼠与剪贴板传出".into()
                };
                if crate::platform::window_mask::SUPPORTED {
                    form_row(ui, "敏感窗口保护", &subtitle, |ui| {
                        if ui
                            .add_enabled(!saving, crate::ui::controls::secondary("管理窗口"))
                            .clicked()
                        {
                            self.open_window_protection();
                        }
                    });
                } else {
                    form_row(
                        ui,
                        "敏感窗口保护",
                        "暂仅支持 Windows 被控端",
                        |ui| {
                            ui.add_enabled(false, crate::ui::controls::secondary("管理窗口"));
                        },
                    );
                }
            }
            if !host.is_guest() {
                self.wol_setup_entry(ui);
            }
            section(ui, "画面与声音");
            let inventory = host.audio_devices();
            let mut quality = host.audio_quality();
            let mut quality_changed = false;
            form_row(
                ui,
                "桌面声音音质",
                "控制本机发送的桌面声音，修改立即生效",
                |ui| {
                    quality_changed = crate::ui::controls::audio_quality(ui, &mut quality);
                },
            );
            if quality_changed {
                match host.set_audio_quality(quality) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
            let original_defaults = host.audio_defaults();
            let mut selected_defaults = original_defaults;
            form_row(
                ui,
                "默认音频设备",
                "调整为虚拟设备，断开后恢复；修改立即生效",
                |ui| {
                    egui::ComboBox::from_id_salt("host-audio-defaults")
                        .width(238.0)
                        .selected_text(selected_defaults.label())
                        .show_ui(ui, |ui| {
                            for choice in crate::features::host::audio::DefaultDevices::ALL {
                                ui.selectable_value(&mut selected_defaults, choice, choice.label());
                            }
                        });
                },
            );
            if selected_defaults != original_defaults {
                match host.set_audio_defaults(selected_defaults) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
            if let Some(error) = host.status().microphone.routing_error {
                ui.colored_label(RED, error);
            }
            let original_device = host.audio_device();
            let mut selected_device = original_device.clone();
            let selected_name = match original_device.as_ref() {
                None => "跟随系统默认".to_owned(),
                Some(device) => inventory
                    .devices
                    .iter()
                    .find(|d| d.id == device.id)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| {
                        if inventory.updated.is_some() && inventory.error.is_none() {
                            format!("{}（未连接）", device.name)
                        } else {
                            device.name.clone()
                        }
                    }),
            };
            form_row(ui, "声音采集设备", "切换后立即生效", |ui| {
                egui::ComboBox::from_id_salt("host-audio-device")
                    .width(238.0)
                    .truncate()
                    .selected_text(&selected_name)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut selected_device, None, "跟随系统默认");
                        for device in &inventory.devices {
                            ui.push_id(&device.id, |ui| {
                                let chosen =
                                    selected_device.as_ref().is_some_and(|d| d.id == device.id);
                                if ui.selectable_label(chosen, &device.name).clicked() {
                                    selected_device = Some(device.clone());
                                }
                            });
                        }
                        if let Some(device) = original_device.as_ref()
                            && !inventory.devices.iter().any(|d| d.id == device.id)
                        {
                            ui.add_enabled(false, egui::Label::new(&selected_name));
                        }
                        if let Some(error) = &inventory.error {
                            ui.colored_label(RED, error);
                        } else if inventory.pending && inventory.updated.is_none() {
                            ui.label("正在读取设备…");
                        } else if inventory.devices.is_empty() {
                            ui.label("暂无可用播放设备");
                        }
                    });
            });
            if selected_device != original_device {
                match host.set_audio_device(selected_device) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
            use crate::features::host::{EncoderCodec, EncoderMode, EncodingSettings};
            let original = host.encoding_settings();
            let mut selected = original;
            let capabilities = host.capabilities();
            let available = |settings: EncodingSettings| {
                settings.validate().is_ok()
                    && capabilities
                        .as_ref()
                        .is_none_or(|caps| caps.codecs.iter().any(|cap| settings.accepts(cap)))
            };
            form_row(
                ui,
                "编码格式",
                if selected.codec == EncoderCodec::Automatic {
                    "主控未指定时使用；重连后生效"
                } else {
                    "已固定，可在高级限制中调整"
                },
                |ui| {
                    if selected.codec != EncoderCodec::Automatic {
                        ui.label(selected.codec.label());
                    } else {
                        egui::ComboBox::from_id_salt("host-codec-preferred")
                            .width(238.)
                            .selected_text(selected.preferred_codec.label())
                            .show_ui(ui, |ui| {
                                for codec in crate::media::CodecPreference::PREFERRED {
                                    ui.selectable_value(
                                        &mut selected.preferred_codec,
                                        codec,
                                        codec.label(),
                                    );
                                }
                            });
                    }
                },
            );
            form_row(
                ui,
                "编码器",
                "不可用时自动回退；重连后生效",
                |ui| {
                    if selected.mode == EncoderMode::Software {
                        ui.label("仅软件编码");
                    } else {
                        self.media_inventory
                            .draw(ui, "host-encoder-gpu", &mut selected.gpu, true);
                    }
                },
            );
            let tier1_direct = {
                static TIER1: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                *TIER1.get_or_init(crate::platform::display::direct_display::tier1_supported)
            };
            if tier1_direct {
                form_row(
                    ui,
                    "物理屏隔离接管",
                    "当前 Windows 版本原生支持显示器专用化，关闭显示屏与超级屏时将自动接管隔离的物理屏显示独立画面",
                    |ui| {
                        ui.label(RichText::new("已自动启用（系统原生）").color(GREEN));
                    },
                );
                let dd_status = host.status().direct_display;
                if dd_status.tier == 1 {
                    ui.label(
                        RichText::new(format!(
                            "当前状态：已通过系统原生专用化接管 {} 台物理显示器",
                            dd_status.target_count
                        ))
                        .small()
                        .color(GREEN),
                    );
                } else if let Some(note) = dd_status.note {
                    ui.label(RichText::new(note).small().color(theme::AMBER));
                }
            }
            // Linux has no per-process GPU scheduling class to set.
            if crate::platform::encoder::GPU_SCHEDULING {
                #[cfg(windows)]
                let hags_auto = crate::platform::windows::gpu_scheduling::nvidia_hags_active();
                #[cfg(not(windows))]
                let hags_auto = false;
                form_row(
                    ui,
                    "GPU 调度",
                    if selected.gpu_compatibility {
                        "遇到显卡驱动冻结时使用；重连后生效"
                    } else if hags_auto {
                        "检测到 NVIDIA + Windows HAGS，将自动使用兼容调度避免驱动抢占；重连后生效"
                    } else {
                        "改善游戏满载时的串流流畅度；重连后生效"
                    },
                    |ui| {
                        egui::ComboBox::from_id_salt("host-gpu-scheduling")
                            .width(238.)
                            .selected_text(if selected.gpu_compatibility {
                                "兼容优先"
                            } else {
                                "流畅优先（推荐）"
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut selected.gpu_compatibility,
                                    false,
                                    "流畅优先（推荐）",
                                );
                                ui.selectable_value(
                                    &mut selected.gpu_compatibility,
                                    true,
                                    "兼容优先",
                                )
                                .on_hover_text("降低 GPU 调度优先级以兼容部分显卡驱动，游戏满载时可能降低串流流畅度。");
                            });
                    },
                );
            }
            let restriction = super::super::media_preferences::limits_title(
                selected.mode,
                (selected.codec != EncoderCodec::Automatic).then(|| selected.codec.label()),
            );
            egui::CollapsingHeader::new(restriction)
                .id_salt("host-codec-limits")
                .show(ui, |ui| {
                    form_row(ui, "编码方式", "", |ui| {
                        egui::ComboBox::from_id_salt("host-encoder-mode")
                            .width(238.)
                            .selected_text(selected.mode.label())
                            .show_ui(ui, |ui| {
                                for mode in EncoderMode::ALL {
                                    let ok = available(EncodingSettings { mode, ..selected });
                                    ui.add_enabled_ui(ok, |ui| {
                                        ui.selectable_value(&mut selected.mode, mode, mode.label())
                                            .on_disabled_hover_text(
                                                "当前格式限制或本机显卡能力不支持此编码方式",
                                            );
                                    });
                                }
                            });
                    });
                    form_row(ui, "格式限制", "", |ui| {
                        egui::ComboBox::from_id_salt("host-encoder-codec")
                            .width(238.)
                            .selected_text(if selected.codec == EncoderCodec::Automatic {
                                "不限制"
                            } else {
                                selected.codec.label()
                            })
                            .show_ui(ui, |ui| {
                                for codec in EncoderCodec::ALL {
                                    let ok = available(EncodingSettings { codec, ..selected });
                                    ui.add_enabled_ui(ok, |ui| {
                                        ui.selectable_value(
                                            &mut selected.codec,
                                            codec,
                                            if codec == EncoderCodec::Automatic {
                                                "不限制"
                                            } else {
                                                codec.label()
                                            },
                                        )
                                        .on_disabled_hover_text(
                                            "当前编码方式或本机显卡能力不支持此格式",
                                        );
                                    });
                                }
                            });
                    });
                });
            if selected != original {
                match host.set_encoding_settings(selected) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
        }
        let status = host.as_ref().map(|host| host.status()).unwrap_or_default();

        let message = if status.message.is_empty() {
            "已禁止被控"
        } else {
            &status.message
        };
        let message = if status.saving {
            format!("{message} · 正在保存设置…")
        } else {
            message.to_owned()
        };
        let action = if status.session_active {
            Some("断开连接")
        } else if allowed && !status.ready && status.error.is_some() {
            Some("重试")
        } else {
            None
        };
        if crate::ui::controls::status_row(
            ui,
            &message,
            if status.connected { GREEN } else { MUTED },
            action,
        ) && let Some(host) = host
        {
            if status.session_active {
                host.disconnect();
            } else {
                host.retry();
            }
        }
        for (source, error) in [
            ("host-settings-error", status.settings_error),
            ("host-session-error", status.error),
        ] {
            // Service maintenance intentionally stops the resident endpoint;
            // its temporary polling failure is not a settings failure.
            if self.maintenance_busy() {
                crate::ui::controls::clear_notice(ui.ctx(), (source, self.login_generation));
                continue;
            }
            crate::ui::controls::observe_notice(
                ui.ctx(),
                (source, self.login_generation),
                "被控设置",
                crate::ui::controls::DialogIcon::Error,
                error.as_deref(),
            );
        }
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }
}
