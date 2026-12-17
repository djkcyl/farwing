use super::*;

impl DeviceCenterApp {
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
            if ui
                .add(crate::ui::controls::secondary("重试通知"))
                .clicked()
            {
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
        ui.add_enabled_ui(!self.center_ui.components.busy(), |ui| {
            self.host_settings_controls(ui)
        });
    }
    fn host_access_settings(&mut self, ui: &mut egui::Ui, host: &crate::features::host::Handle) {
        let guest = host.is_guest();
        let mut files = host.file_transfer_allowed();
        let mut ports = host.port_mapping_allowed();
        let mut terminal = host.terminal_allowed();
        let mut power = host.power_allowed();
        let mut wol = host.wol_allowed();
        let mut clipboard = host.clipboard_settings();
        let before = (files, ports, terminal, power, wol, clipboard);
        let enabled = usize::from(clipboard.enabled)
            + usize::from(clipboard.enabled && clipboard.files)
            + if guest {
                0
            } else {
                [files, ports, terminal, power, wol]
                    .into_iter()
                    .filter(|v| *v)
                    .count()
            };
        let total = if guest { 2 } else { 7 };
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
                        if !guest {
                            let ui = &mut columns[1];
                            ui.label(RichText::new("系统与网络").strong());
                            crate::ui::controls::switch_row(ui, "关机和重启", &mut power);
                            crate::ui::controls::switch_row(ui, "端口转发", &mut ports);
                            crate::ui::controls::switch_row(ui, "远程终端", &mut terminal);
                            crate::ui::controls::switch_row(ui, "局域网唤醒协助", &mut wol);
                        }
                    });
                });
            ui.add_space(theme::MENU_GROUP_GAP);
        }
        ui.separator();
        let results = [
            (files != before.0).then(|| host.set_file_transfer_allowed(files)),
            (ports != before.1).then(|| host.set_port_mapping_allowed(ports)),
            (terminal != before.2).then(|| host.set_terminal_allowed(terminal)),
            (power != before.3).then(|| host.set_power_allowed(power)),
            (wol != before.4).then(|| host.set_wol_allowed(wol)),
            (clipboard != before.5).then(|| host.set_clipboard_settings(clipboard)),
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
    /// 同账号设备的单独许可：总开关是默认值，这里只记住偏离它的选择。
    fn host_device_policies(&mut self, ui: &mut egui::Ui, host: &crate::features::host::Handle) {
        use crate::features::host::policy::DevicePolicy;
        if host.is_guest() {
            return;
        }
        let Some(devices) = self.devices.as_ref() else {
            return;
        };
        let policies = host.device_policies();
        let own = devices.current_device.device_id.clone();
        // 能当主控的不止「我的设备」：账号里的手机、平板、电视都会来连本机，
        // 设备详情页给出的也是同一份全集，这里不能只列一半。
        let mut seen = std::collections::BTreeSet::new();
        let mut candidates: Vec<(String, String)> = Vec::new();
        {
            let mut push = |device: &DeviceInfo| {
                if device.device_id != own && seen.insert(device.device_id.clone()) {
                    candidates.push((device.device_id.clone(), display_alias(device).to_owned()));
                }
            };
            for (_, device) in all_devices(devices) {
                push(device);
            }
            if let Some(catalog) = self.catalog.as_ref() {
                for (_, device) in catalog.groups.entries() {
                    push(device);
                }
            }
        }
        // 表里可能还留着已经不在账号里的设备，至少让它看得见、取消得掉。
        for device in policies.keys() {
            if seen.insert(device.clone()) {
                candidates.push((device.clone(), format!("已移除的设备 {device}")));
            }
        }
        if candidates.is_empty() {
            return;
        }
        let summary = if policies.is_empty() {
            "全部跟随上面的开关".to_owned()
        } else {
            format!("{} 台单独设置", policies.len())
        };
        let id = egui::Id::new(("host-device-policies", self.login_generation));
        let mut open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
        form_row_content(ui, "设备权限", &summary, |ui| {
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
        });
        ui.data_mut(|data| data.insert_temp(id, open));
        // 总开关关着时这里就是白名单：只有被放行的设备能连，本机因此保持在线。
        if !host.allowed() {
            let allowed = policies
                .values()
                .filter(|p| **p == DevicePolicy::Allow)
                .count();
            ui.label(
                RichText::new(if allowed > 0 {
                    format!(
                        "「允许被控」已关闭：只有这 {allowed} 台设备能连本机，本机保持在线可被控"
                    )
                } else {
                    "「允许被控」已关闭：同账号设备一律连不进来（远程协助不受影响）".into()
                })
                .small()
                .color(MUTED),
            );
        }
        if open {
            ui.add_space(4.0);
            crate::ui::controls::section_frame()
                .inner_margin(theme::DIALOG_MARGIN)
                .show(ui, |ui| {
                    for (device, alias) in candidates {
                        let current = policies.get(&device).copied().unwrap_or_default();
                        let mut selected = current;
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(alias).truncate())
                                .on_hover_text(&device);
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                egui::ComboBox::from_id_salt(("host-device-policy", &device))
                                    .width(160.0)
                                    .selected_text(selected.label())
                                    .show_ui(ui, |ui| {
                                        for item in DevicePolicy::ALL {
                                            ui.selectable_value(&mut selected, item, item.label());
                                        }
                                    });
                            });
                        });
                        if selected != current {
                            match host.set_device_policy(&device, selected) {
                                Ok(()) => self.save_host_settings(),
                                Err(error) => self.status = StatusMessage::error(error.to_string()),
                            }
                        }
                    }
                });
            ui.add_space(theme::MENU_GROUP_GAP);
        }
        ui.separator();
    }
    fn host_settings_controls(&mut self, ui: &mut egui::Ui) {
        section(ui, "被控设置");
        let host = self.host.clone();
        let mut allowed = host.as_ref().is_some_and(|h| h.allowed());
        form_row(
            ui,
            "允许被控",
            "新设备默认是否可以控制本机；关掉后只有下方单独设为「允许」的设备能连",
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
            self.host_device_policies(ui, host);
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
            let hags_auto = crate::platform::windows::gpu_scheduling::nvidia_hags_active();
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
                                        ui.selectable_value(
                                            &mut selected.mode,
                                            mode,
                                            mode.label(),
                                        )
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
        } else if host.as_ref().is_some_and(|h| h.requested())
            && !status.ready
            && status.error.is_some()
        {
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
            if self.center_ui.components.busy() {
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
