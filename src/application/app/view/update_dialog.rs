use super::*;
use crate::application::app::updates::State;

enum DialogActionResult {
    None,
    Dismiss,
    StartDownload,
    CancelDownload,
    ApplyNow,
    OpenBrowser(String),
}

impl DeviceCenterApp {
    pub(in crate::application::app) fn update_applying_overlay(&mut self, ctx: &egui::Context) {
        let State::Applying { info, started } = &self.updates.state else {
            return;
        };
        let elapsed = started.elapsed();
        let version = info.version.clone();
        let mut cancel_wait = false;
        egui::Modal::new(egui::Id::new("client-release-applying"))
            .frame(dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(
                    theme::REMOTE_UPGRADE_WIDTH
                        .min((ctx.content_rect().width() - 80.0).max(260.0)),
                );
                crate::ui::controls::dialog_header(
                    ui,
                    "正在更新 OpenUUYC",
                    crate::ui::controls::DialogIcon::Waiting,
                    false,
                );
                ui.label(
                    RichText::new(format!("正在安装 OpenUUYC v{version} 并重启…"))
                        .size(theme::COMPACT_TEXT),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("正在通知远程会话、替换程序与后台服务，完成后将自动重新打开。")
                        .size(theme::SMALL)
                        .color(MUTED),
                );
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!("已耗时 {} 秒", elapsed.as_secs()))
                            .size(theme::SMALL)
                            .color(MUTED),
                    );
                    if elapsed >= Duration::from_secs(30) {
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            cancel_wait = ui
                                .add(crate::ui::controls::secondary("取消等待"))
                                .clicked();
                        });
                    }
                });
            });
        if cancel_wait {
            self.updates
                .fail_apply("等待更新程序超时，请重试或前往 GitHub 手动下载。".into());
        } else {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    pub(in crate::application::app) fn update_dialog(&mut self, ctx: &egui::Context) {
        if !self.updates.dialog_open {
            return;
        }
        let id = egui::Id::new("client-release-update");
        let notice_modal = egui::Id::new("operation-notice-modal");
        let top_modal = ctx.memory(|memory| memory.top_modal_layer().map(|layer| layer.id));
        // Let account confirmations and existing popups finish first, while keeping
        // the dialog mounted underneath a nested operation notice.
        if top_modal.is_some_and(|top| top != id && top != notice_modal)
            || (top_modal != Some(id)
                && top_modal != Some(notice_modal)
                && egui::Popup::is_any_open(ctx))
        {
            return;
        }
        if self.updates.state.release_info().is_none() {
            self.updates.dialog_open = false;
            return;
        }
        let active_sessions = !self.viewers.active.is_empty()
            || self
                .host
                .as_ref()
                .is_some_and(|h| h.status().connected || h.status().session_active);
        let action = render_release_modal(ctx, &self.updates.state, active_sessions);
        match action {
            DialogActionResult::None => {}
            DialogActionResult::Dismiss => {
                self.updates.dialog_open = false;
            }
            DialogActionResult::StartDownload => {
                self.updates.start_download(false, ctx);
            }
            DialogActionResult::CancelDownload => {
                self.updates.cancel_download();
            }
            DialogActionResult::ApplyNow => {
                self.updates.start_apply(ctx);
            }
            DialogActionResult::OpenBrowser(url) => {
                ctx.open_url(egui::OpenUrl::new_tab(url));
                self.updates.dialog_open = false;
            }
        }
    }
}

fn format_speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1_048_576.0 {
        format!("{:.1} MB/s", bytes_per_sec / 1_048_576.0)
    } else if bytes_per_sec >= 1024.0 {
        format!("{:.0} KB/s", bytes_per_sec / 1024.0)
    } else {
        format!("{:.0} B/s", bytes_per_sec.max(0.0))
    }
}

fn render_release_modal(
    ctx: &egui::Context,
    state: &State,
    active_sessions: bool,
) -> DialogActionResult {
    let Some(info) = state.release_info() else {
        return DialogActionResult::Dismiss;
    };
    let mut action = DialogActionResult::None;
    let response = egui::Modal::new(egui::Id::new("client-release-update"))
        .frame(dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(
                theme::UPDATE_DIALOG_WIDTH.min((ctx.content_rect().width() - 80.0).max(240.0)),
            );
            let (title, icon) = match state {
                State::ReadyToInstall { .. } => (
                    if info.prerelease {
                        "测试版已准备就绪"
                    } else {
                        "新版本已准备就绪"
                    },
                    crate::ui::controls::DialogIcon::Ready,
                ),
                State::Downloading { .. } => (
                    "正在下载更新",
                    crate::ui::controls::DialogIcon::Waiting,
                ),
                _ => (
                    if info.prerelease {
                        "发现测试版"
                    } else {
                        "发现新版本"
                    },
                    crate::ui::controls::DialogIcon::Required,
                ),
            };
            if crate::ui::controls::dialog_header(ui, title, icon, true) {
                action = DialogActionResult::Dismiss;
            }
            ui.label(
                RichText::new(format!("OpenUUYC v{}", info.version))
                    .size(theme::SECTION)
                    .strong(),
            );
            let mut subtitle = format!(
                "当前版本 {}",
                crate::application::app::updates::package::current_version_display()
            );
            if let Some(date) = &info.published {
                subtitle.push_str(&format!("  ·  发布于 {date}"));
            }
            ui.label(RichText::new(subtitle).size(theme::SMALL).color(MUTED));
            ui.add_space(16.0);
            ui.label(RichText::new("更新内容").strong());
            ui.add_space(8.0);
            egui::ScrollArea::vertical()
                .id_salt(("release-notes", info.version.as_str()))
                .max_height(
                    theme::RELEASE_NOTES_HEIGHT
                        .min((ctx.content_rect().height() - 330.0).max(80.0)),
                )
                .auto_shrink([false, true])
                .show(ui, |ui| crate::ui::controls::release_notes(ui, &info.notes));

            ui.add_space(12.0);
            match state {
                State::Available { download_error, .. } => {
                    if let Some(err) = download_error {
                        ui.label(
                            RichText::new(format!("下载失败：{err}"))
                                .size(theme::SMALL)
                                .color(RED),
                        );
                        ui.add_space(8.0);
                    }
                    if info.has_asset()
                        && openuuyc_bootstrap::release::official_public_key().is_some()
                    {
                        ui.horizontal(|ui| {
                            if ui
                                .link("改为浏览器下载")
                                .on_hover_text(&info.url)
                                .clicked()
                            {
                                action = DialogActionResult::OpenBrowser(info.url.clone());
                            }
                        });
                        ui.add_space(4.0);
                        let primary_label = if download_error.is_some() {
                            "重试下载"
                        } else {
                            "立即下载更新"
                        };
                        let (accept, later) = crate::ui::controls::dialog_actions(
                            ui,
                            Some(crate::ui::controls::DialogAction::new(primary_label)),
                            Some("稍后"),
                        );
                        if accept {
                            action = DialogActionResult::StartDownload;
                        } else if later {
                            action = DialogActionResult::Dismiss;
                        }
                    } else {
                        let (accept, later) = crate::ui::controls::dialog_actions(
                            ui,
                            Some(crate::ui::controls::DialogAction::new("前往下载")),
                            Some("稍后"),
                        );
                        if accept {
                            action = DialogActionResult::OpenBrowser(info.url.clone());
                        } else if later {
                            action = DialogActionResult::Dismiss;
                        }
                    }
                }
                State::Downloading {
                    downloaded,
                    total,
                    bytes_per_sec,
                    verifying,
                    ..
                } => {
                    let fraction = if *verifying {
                        1.0
                    } else if *total > 0 {
                        (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let progress_text = if *verifying {
                        "正在校验 SHA-256 与 Ed25519 数字签名…".to_owned()
                    } else if *total > 0 {
                        format!(
                            "{:.1} / {:.1} MiB  ({:.0}% · {})",
                            *downloaded as f64 / 1_048_576.0,
                            *total as f64 / 1_048_576.0,
                            fraction * 100.0,
                            format_speed(*bytes_per_sec)
                        )
                    } else {
                        format!(
                            "已下载 {:.1} MiB ({})",
                            *downloaded as f64 / 1_048_576.0,
                            format_speed(*bytes_per_sec)
                        )
                    };
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .text(progress_text)
                            .animate(!*verifying),
                    );
                    ui.add_space(8.0);
                    let (bg, cancel) = crate::ui::controls::dialog_actions(
                        ui,
                        Some(crate::ui::controls::DialogAction::new("后台继续")),
                        Some("取消下载"),
                    );
                    if bg {
                        action = DialogActionResult::Dismiss;
                    } else if cancel {
                        action = DialogActionResult::CancelDownload;
                    }
                }
                State::ReadyToInstall { apply_error, .. } => {
                    if let Some(err) = apply_error {
                        ui.label(
                            RichText::new(format!("安装失败：{err}"))
                                .size(theme::SMALL)
                                .color(RED),
                        );
                        ui.add_space(6.0);
                    } else {
                        ui.label(
                            RichText::new("安装包已完成 SHA-256 与 Ed25519 签名校验。")
                                .size(theme::SMALL)
                                .color(GREEN),
                        );
                        ui.add_space(6.0);
                    }
                    if active_sessions {
                        ui.label(
                            RichText::new(
                                "当前存在活动远程连接，更新将短暂中断并在完成后自动恢复被控。",
                            )
                            .size(theme::SMALL)
                            .color(AMBER),
                        );
                        ui.add_space(6.0);
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .link("前往 GitHub 发布页")
                            .on_hover_text(&info.url)
                            .clicked()
                        {
                            action = DialogActionResult::OpenBrowser(info.url.clone());
                        }
                    });
                    ui.add_space(4.0);
                    let (apply, later) = crate::ui::controls::dialog_actions(
                        ui,
                        Some(crate::ui::controls::DialogAction::new("立即重启更新")),
                        Some("稍后"),
                    );
                    if apply {
                        action = DialogActionResult::ApplyNow;
                    } else if later {
                        action = DialogActionResult::Dismiss;
                    }
                }
                _ => {}
            }
        });
    if matches!(action, DialogActionResult::None) && response.should_close() {
        return DialogActionResult::Dismiss;
    }
    action
}
