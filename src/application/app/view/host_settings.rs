use super::*;
use crate::features::host::audio::{
    Application, AudioApps, AudioMode, Inventory, Selection, mode_label,
};
use crate::i18n::t;

/// The session limit and forwarding mode dropdowns share one width.
const LIMIT_COMBO_WIDTH: f32 = 200.0;
const AUDIO_APP_MENU_HEIGHT: f32 = 320.0;
const AUDIO_APP_MENU_WIDTH: f32 = 354.0;

#[derive(Default)]
pub(super) struct AudioAppMenu {
    search: String,
    selected_only: bool,
}

fn audio_capture_settings(
    ui: &mut egui::Ui,
    selection: &mut Selection,
    inventory: &Inventory,
    menu: &mut AudioAppMenu,
) {
    let text = &t().settings;
    let hint = if inventory.applications.is_some() {
        text.audio_mode_hint
    } else if let Some(error) = inventory.error.as_deref() {
        error
    } else if inventory.updated.is_none() {
        text.reading_devices
    } else {
        t().system.audio_app_unavailable
    };
    let mode = &mut selection.apps.mode;
    form_row(ui, text.audio_capture_mode, hint, |ui| {
        egui::ComboBox::from_id_salt("host-audio-mode")
            .width(238.0)
            .selected_text(mode_label(*mode))
            .show_ui(ui, |ui| {
                ui.selectable_value(mode, AudioMode::System, mode_label(AudioMode::System));
                ui.add_enabled_ui(inventory.applications.is_some(), |ui| {
                    for choice in [AudioMode::Exclude, AudioMode::Only] {
                        ui.selectable_value(mode, choice, mode_label(choice));
                    }
                });
            });
    });
    if *mode != AudioMode::System {
        audio_app_picker(ui, &mut selection.apps, inventory, menu);
        return;
    }
    let original_device = selection.device.clone();
    let selected_device = &mut selection.device;
    let selected_name = match original_device.as_ref() {
        None => text.system_default_device.to_owned(),
        Some(device) => inventory
            .devices
            .iter()
            .find(|d| d.id == device.id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| {
                if inventory.updated.is_some() && inventory.error.is_none() {
                    (text.device_disconnected)(&device.name)
                } else {
                    device.name.clone()
                }
            }),
    };
    form_row(ui, text.audio_capture_device, "", |ui| {
        egui::ComboBox::from_id_salt("host-audio-device")
            .width(238.0)
            .truncate()
            .selected_text(&selected_name)
            .show_ui(ui, |ui| {
                ui.selectable_value(selected_device, None, text.system_default_device);
                for device in &inventory.devices {
                    ui.push_id(&device.id, |ui| {
                        let chosen = selected_device.as_ref().is_some_and(|d| d.id == device.id);
                        if ui.selectable_label(chosen, &device.name).clicked() {
                            *selected_device = Some(device.clone());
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
                    ui.label(text.reading_devices);
                } else if inventory.devices.is_empty() {
                    ui.label(text.no_playback_devices);
                }
            });
    });
}

fn audio_app_picker(
    ui: &mut egui::Ui,
    apps: &mut AudioApps,
    inventory: &Inventory,
    menu: &mut AudioAppMenu,
) {
    let text = &t().settings;
    let running = inventory.applications.as_deref().unwrap_or_default();
    let selected = apps.selected().unwrap();
    let chosen = |name: &str| selected.iter().find(|s| s.eq_ignore_ascii_case(name));
    let only = apps.mode == AudioMode::Only;
    let label = if only {
        text.audio_apps_only
    } else {
        text.audio_apps_exclude
    };
    let hint = if selected.is_empty() {
        if only {
            text.audio_apps_silent
        } else {
            text.audio_apps_unfiltered
        }
    } else if only && !running.iter().any(|app| chosen(&app.name).is_some()) {
        text.audio_apps_waiting
    } else if !only
        && (selected.len() > 1
            || running
                .iter()
                .any(|app| app.multiple && chosen(&app.name).is_some()))
    {
        text.audio_apps_exclude_hint
    } else {
        text.audio_apps_hint
    };
    let summary = match selected.len() {
        0 => t().common.none.to_owned(),
        1 => selected.first().unwrap().clone(),
        count => (text.audio_apps_selected)(count),
    };
    form_row(ui, label, hint, |ui| {
        let popup = egui::ComboBox::from_id_salt("host-audio-apps")
            .width(238.0)
            .height(AUDIO_APP_MENU_HEIGHT)
            .truncate()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .selected_text(summary)
            .show_ui(ui, |ui| menu.show(ui, apps, running));
        if popup.inner.is_none() {
            *menu = AudioAppMenu::default();
        }
    });
}

impl AudioAppMenu {
    fn show(&mut self, ui: &mut egui::Ui, apps: &mut AudioApps, running: &[Application]) {
        let text = &t().settings;
        let selected = apps.selected().unwrap().clone();
        // Keep search and actions fixed even when only one result is visible.
        ui.set_min_height(AUDIO_APP_MENU_HEIGHT);
        ui.set_width(AUDIO_APP_MENU_WIDTH);
        ui.add(
            singleline_input(&mut self.search)
                .hint_text(text.audio_apps_search)
                .desired_width(f32::INFINITY),
        );
        ui.horizontal(|ui| {
            if selected.is_empty() {
                self.selected_only = false;
            }
            ui.add_enabled_ui(!selected.is_empty(), |ui| {
                let count = (text.audio_apps_filter)(selected.len());
                if ui.toggle_value(&mut self.selected_only, count).clicked() {
                    self.search.clear();
                }
            });
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui.button(t().common.done).clicked() {
                    ui.close();
                }
                if ui
                    .add_enabled(
                        !selected.is_empty(),
                        egui::Button::new(text.audio_apps_clear),
                    )
                    .clicked()
                {
                    for name in &selected {
                        apps.select(name, false);
                    }
                    self.selected_only = false;
                }
            });
        });
        let query = self.search.trim().to_ascii_lowercase();
        egui::ScrollArea::vertical()
            .id_salt(("host-audio-results", self.selected_only))
            .max_height(AUDIO_APP_MENU_HEIGHT - 94.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                let mut found = false;
                let mut row = |name: &str, state: &str| {
                    let saved = selected.iter().find(|s| s.eq_ignore_ascii_case(name));
                    if (self.selected_only && saved.is_none())
                        || !name.to_ascii_lowercase().contains(&query)
                    {
                        return;
                    }
                    found = true;
                    let mut checked = saved.is_some();
                    let label = if state.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{name} · {state}")
                    };
                    let response = ui.push_id(name, |ui| ui.checkbox(&mut checked, label));
                    if response.inner.on_hover_text(name).changed() {
                        apps.select(saved.map_or(name, String::as_str), checked);
                    }
                };
                for name in &selected {
                    if !running
                        .iter()
                        .any(|app| app.name.eq_ignore_ascii_case(name))
                    {
                        row(name, text.audio_apps_offline);
                    }
                }
                for app in running {
                    let state = if app.multiple {
                        text.audio_apps_multiple
                    } else if app.playing {
                        text.audio_apps_playing
                    } else {
                        ""
                    };
                    row(&app.name, state);
                }
                if !found {
                    ui.label(text.audio_apps_empty);
                }
            });
    }
}

impl DeviceCenterApp {
    pub(super) fn notification_settings(&mut self, ui: &mut egui::Ui) {
        let text = &t().settings;
        section(ui, text.section_notifications);
        let mut mode = self.notifications.mode;
        form_row(
            ui,
            text.notification_style,
            "",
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
            if ui.button(text.retry_notifications).clicked() {
                self.notifications.set_mode(mode);
            }
        }
        if ui
            .add_enabled(
                self.notifications.available(),
                crate::ui::controls::secondary(text.show_notifications),
            )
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
            self.status = StatusMessage::error(t().settings.host_save_failed);
        }
    }
    pub(super) fn host_settings(&mut self, ui: &mut egui::Ui) {
        ui.add_enabled_ui(!self.center_ui.components.busy(), |ui| {
            self.host_settings_controls(ui)
        });
        self.wol_setup_dialog(ui.ctx());
    }
    fn host_access_settings(&mut self, ui: &mut egui::Ui, host: &crate::features::host::Handle) {
        // Remote power and Wake-on-LAN go through the account's server.
        let account = !host.is_guest();
        let original_images = host.annotation_images_allowed();
        let mut images = original_images;
        let mut files = host.file_transfer_allowed();
        let mut ports = host.port_mapping_allowed();
        let mut power = host.power_allowed();
        let mut wol = host.wol_allowed();
        let mut clipboard = host.clipboard_settings();
        let mut max_participants = host.max_participants();
        let mut forwarding = host.forwarding_mode();
        let before = (files, ports, power, wol, clipboard, max_participants, forwarding);
        let enabled = usize::from(images)
            + usize::from(clipboard.enabled)
            + usize::from(clipboard.enabled && clipboard.files)
            + usize::from(files)
            + usize::from(ports)
            + if account {
                usize::from(power) + usize::from(wol)
            } else {
                0
            };
        let total = if account { 7 } else { 5 };
        let id = egui::Id::new(("host-access-settings", self.login_generation));
        let mut open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
        let text = &t().settings;
        form_row(
            ui,
            text.access_permissions,
            &(text.permissions_enabled)(enabled, total),
            |ui| {
                if ui
                    .add(crate::ui::controls::secondary(if open {
                        text.collapse
                    } else {
                        text.expand
                    }))
                    .clicked()
                {
                    open = !open;
                }
            },
        );
        ui.data_mut(|data| data.insert_temp(id, open));
        if open {
            crate::ui::controls::section_frame()
                .inner_margin(theme::DIALOG_MARGIN)
                .show(ui, |ui| {
                    ui.columns(2, |columns| {
                        let ui = &mut columns[0];
                        ui.label(RichText::new(text.files_and_clipboard).strong());
                        ui.checkbox(&mut images, text.annotation_images)
                            .on_hover_text(text.annotation_images_hint);
                        ui.checkbox(&mut files, text.file_transfer);
                        ui.checkbox(&mut clipboard.enabled, text.clipboard_sync);
                        ui.add_enabled_ui(clipboard.enabled, |ui| {
                            ui.checkbox(&mut clipboard.files, text.clipboard_files);
                        });
                        let ui = &mut columns[1];
                        ui.label(RichText::new(text.system_and_network).strong());
                        ui.checkbox(&mut ports, text.port_forwarding);
                        if account {
                            ui.checkbox(&mut power, text.power_control);
                            ui.checkbox(&mut wol, text.wol_assistance);
                        }
                    });
                    ui.add_space(theme::MENU_GROUP_GAP);
                    egui::Grid::new("host-session-limits")
                        .num_columns(2)
                        .spacing(egui::vec2(12.0, 6.0))
                        .show(ui, |ui| {
                            ui.label(text.max_participants);
                            egui::ComboBox::from_id_salt("host-max-participants")
                                .width(LIMIT_COMBO_WIDTH)
                                .selected_text((text.people)(max_participants))
                                .show_ui(ui, |ui| {
                                    for limit in 1..=farwing_protocol::limits::MAX_PARTICIPANTS {
                                        ui.selectable_value(
                                            &mut max_participants,
                                            limit,
                                            (text.people)(limit),
                                        );
                                    }
                                });
                            ui.end_row();
                            if account {
                                use crate::features::host::forwarding::Mode;
                                let label = |mode| match mode {
                                    Mode::E2ee => text.forwarding_e2ee,
                                    Mode::Compatible => text.forwarding_compatible,
                                };
                                ui.label(text.forwarding);
                                egui::ComboBox::from_id_salt("host-forwarding-mode")
                                    .width(LIMIT_COMBO_WIDTH)
                                    .selected_text(label(forwarding))
                                    .show_ui(ui, |ui| {
                                        for mode in [Mode::E2ee, Mode::Compatible] {
                                            ui.selectable_value(&mut forwarding, mode, label(mode));
                                        }
                                    });
                                ui.end_row();
                            }
                        });
                });
            ui.add_space(theme::MENU_GROUP_GAP);
        }
        let results = [
            (images != original_images).then(|| host.set_annotation_images_allowed(images)),
            (files != before.0).then(|| host.set_file_transfer_allowed(files)),
            (ports != before.1).then(|| host.set_port_mapping_allowed(ports)),
            (power != before.2).then(|| host.set_power_allowed(power)),
            (wol != before.3).then(|| host.set_wol_allowed(wol)),
            (clipboard != before.4).then(|| host.set_clipboard_settings(clipboard)),
            (max_participants != before.5).then(|| host.set_max_participants(max_participants)),
            (forwarding != before.6).then(|| host.set_forwarding_mode(forwarding)),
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
    /// The background service, as it matters to others connecting.
    pub(super) fn service_row(&mut self, ui: &mut egui::Ui) {
        let Some(reach) = self.center_ui.components.reach() else {
            return;
        };
        let mut install = false;
        let mut manage = false;
        let text = &t().settings;
        form_row(ui, text.background_service, reach.state, |ui| match reach.action {
            Some(label) => install = ui.add(crate::ui::controls::primary(label)).clicked(),
            None => manage = ui.add(crate::ui::controls::secondary(text.manage)).clicked(),
        });
        if install {
            self.center_ui.components.request_install();
        }
        if manage {
            self.center_ui.page = Page::Settings;
            self.center_ui.settings_tab = super::settings::SettingsTab::Service;
        }
    }
    fn host_settings_controls(&mut self, ui: &mut egui::Ui) {
        let host = self.host.clone();
        let mut allowed = host.as_ref().is_some_and(|h| h.allowed());
        let text = &t().settings;
        section(ui, text.section_connections);
        form_row(
            ui,
            text.allow_connections,
            "",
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
        self.service_row(ui);
        self.direct_settings(ui);
        if let Some(host) = host.as_ref() {
            section(ui, text.section_permissions);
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
            self.host_camera_settings(ui, host);
            section(ui, text.section_video_audio);
            let inventory = host.audio_devices();
            let mut quality = host.audio_quality();
            let mut quality_changed = false;
            form_row(
                ui,
                text.audio_quality,
                "",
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
                text.default_audio_devices,
                "",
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
            let original = host.audio_selection();
            let mut selection = original.clone();
            audio_capture_settings(ui, &mut selection, &inventory, &mut self.center_ui.audio_app_menu);
            if selection != original {
                match host.set_audio_selection(selection) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
            let mut exclude = host.exclude_calls();
            form_row(ui, "", "", |ui| {
                ui.checkbox(&mut exclude, text.exclude_call_audio);
            });
            if exclude != host.exclude_calls() {
                match host.set_exclude_calls(exclude) {
                    Ok(()) => self.save_host_settings(),
                    Err(error) => self.status = StatusMessage::error(error.to_string()),
                }
            }
            use crate::media::publish::{EncoderCodec, EncoderMode, EncodingSettings};
            let original = host.encoding_settings();
            let mut selected = original;
            let capabilities = host.capabilities();
            let backend = crate::media::publish::backend_filter();
            let available = |settings: EncodingSettings| {
                settings.validate().is_ok()
                    && capabilities
                        .as_ref()
                        .is_none_or(|caps| caps.codecs.iter().any(|cap| settings.accepts(cap, backend)))
            };
            form_row(
                ui,
                text.codec,
                "",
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
                text.encoder,
                "",
                |ui| {
                    if selected.mode == EncoderMode::Software {
                        ui.label(text.software_encoding_only);
                    } else {
                        self.media_inventory
                            .draw(ui, "host-encoder-gpu", &mut selected.gpu, true);
                    }
                },
            );
            form_row(
                ui,
                text.gpu_scheduling,
                "",
                |ui| {
                    egui::ComboBox::from_id_salt("host-gpu-scheduling")
                        .width(238.)
                        .selected_text(if selected.gpu_compatibility {
                            text.prefer_compatibility
                        } else {
                            text.prefer_smoothness
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut selected.gpu_compatibility,
                                false,
                                text.prefer_smoothness,
                            );
                            ui.selectable_value(
                                &mut selected.gpu_compatibility,
                                true,
                                text.prefer_compatibility,
                            );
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
                    form_row(ui, text.encoding_mode, "", |ui| {
                        egui::ComboBox::from_id_salt("host-encoder-mode")
                            .width(238.)
                            .selected_text(selected.mode.label())
                            .show_ui(ui, |ui| {
                                for mode in EncoderMode::ALL {
                                    ui.add_enabled_ui(
                                        available(EncodingSettings { mode, ..selected }),
                                        |ui| {
                                            ui.selectable_value(
                                                &mut selected.mode,
                                                mode,
                                                mode.label(),
                                            );
                                        },
                                    );
                                }
                            });
                    });
                    form_row(ui, text.codec_restriction, "", |ui| {
                        egui::ComboBox::from_id_salt("host-encoder-codec")
                            .width(238.)
                            .selected_text(if selected.codec == EncoderCodec::Automatic {
                                text.unrestricted
                            } else {
                                selected.codec.label()
                            })
                            .show_ui(ui, |ui| {
                                for codec in EncoderCodec::ALL {
                                    ui.add_enabled_ui(
                                        available(EncodingSettings { codec, ..selected }),
                                        |ui| {
                                            ui.selectable_value(
                                                &mut selected.codec,
                                                codec,
                                                if codec == EncoderCodec::Automatic {
                                                    text.unrestricted
                                                } else {
                                                    codec.label()
                                                },
                                            );
                                        },
                                    );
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
            text.host_disabled
        } else {
            &status.message
        };
        let message = if status.saving {
            (text.saving_settings)(message)
        } else {
            message.to_owned()
        };
        // Listed participants each have their own disconnect button below.
        let listed = !status.connections.is_empty();
        let action = if status.session_active {
            (!listed).then_some(t().common.disconnect)
        } else if allowed && !status.ready && status.error.is_some() {
            Some(t().common.retry)
        } else {
            None
        };
        if crate::ui::controls::status_row(
            ui,
            &message,
            if status.connected { GREEN } else { MUTED },
            action,
        ) && let Some(host) = host.as_ref()
        {
            if status.session_active {
                host.disconnect();
            } else {
                host.retry();
            }
        }
        if listed {
            let participants = super::super::controlled_caption::participants(
                &status,
                self.devices.as_ref(),
                self.catalog.as_ref(),
            );
            if let Some(action) =
                super::super::controlled_caption::participants_list(ui, &participants)
            {
                self.participant_action(ui.ctx(), action);
            }
        }
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }

    /// Failures of the host (a connection it could not take, settings it
    /// could not apply), shown as they happen on any page.
    pub(in crate::application::app) fn host_notices(&mut self, ctx: &egui::Context) {
        let status = self.host.as_ref().map(|host| host.status()).unwrap_or_default();
        for (source, error) in [
            ("host-settings-error", status.settings_error),
            ("host-session-error", status.error),
        ] {
            // Service maintenance intentionally stops the resident endpoint;
            // its temporary polling failure is not a settings failure.
            if self.center_ui.components.busy() {
                crate::ui::controls::clear_notice(ctx, (source, self.login_generation));
                continue;
            }
            crate::ui::controls::observe_notice(
                ctx,
                (source, self.login_generation),
                t().settings.tab_host,
                crate::ui::controls::DialogIcon::Error,
                error.as_deref(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Order, PointerButton, Pos2, RawInput, Rect};

    #[test]
    fn clearing_an_audio_app_search_keeps_the_full_popup_height() {
        let ctx = egui::Context::default();
        theme::configure(&ctx);
        let inventory = Inventory {
            applications: Some(
                (0..24)
                    .map(|n| Application {
                        name: if n == 0 {
                            format!("{}.exe", "long-program-name".repeat(8))
                        } else {
                            format!("player{n}.exe")
                        },
                        playing: false,
                        multiple: false,
                    })
                    .collect(),
            ),
            updated: Some(Instant::now()),
            ..Default::default()
        };
        let mut selection = AudioApps {
            mode: AudioMode::Only,
            ..Default::default()
        };
        let mut frame = |events, query: &str| {
            let mut menu = AudioAppMenu {
                search: query.to_owned(),
                ..Default::default()
            };
            let mut row = Rect::NOTHING;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                audio_app_picker(ui, &mut selection, &inventory, &mut menu);
                row = ui.min_rect();
            });
            output.textures_delta.clear();
            row
        };
        let size = || {
            ctx.memory(|mem| {
                let popup = mem
                    .areas()
                    .top_layer_id(Order::Foreground)
                    .expect("open picker");
                mem.area_rect(popup.id).unwrap().size()
            })
        };
        let pos = frame(vec![], "").right_center() - vec2(32.0, 0.0);
        let click = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(vec![Event::PointerMoved(pos), click(true)], "");
        frame(vec![click(false)], "");
        frame(vec![], "");
        let initial = size();
        assert!(initial.y >= AUDIO_APP_MENU_HEIGHT);
        assert!(initial.x <= AUDIO_APP_MENU_WIDTH + 24.0, "{initial:?}");
        for query in ["player12.exe", "no-match"] {
            frame(vec![], query);
            frame(vec![], "");
            frame(vec![], "");
            assert_eq!(size(), initial);
        }
        assert!(selection.included.is_empty());
    }
}
