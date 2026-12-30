use super::*;
use crate::application::app::updates::State;

#[derive(Clone, Copy)]
pub(super) enum LegalDocument {
    License,
    ThirdParty,
}

impl DeviceCenterApp {
    pub(super) fn about_page(&mut self, ui: &mut egui::Ui) {
        if self.center_ui.legal_document.is_some() {
            self.legal_document(ui);
            return;
        }
        ui.label(RichText::new("关于").size(crate::ui::theme::TITLE).strong());
        ui.add_space(28.0);
        crate::ui::controls::page_scroll("about-page").show(ui, |ui| {
            ui.horizontal(|ui| {
                let (icon, _) = ui.allocate_exact_size(vec2(88.0, 88.0), Sense::hover());
                crate::ui::branding::paint(ui.painter(), icon, &self.brand_texture);
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    ui.add_space(5.0);
                    about_title(ui, &mut self.center_ui.stream_easter_egg);
                    ui.label(
                        RichText::new("兼容 UU 远程协议的独立第三方 Rust 客户端")
                            .size(crate::ui::theme::BODY)
                            .color(MUTED),
                    );
                    ui.label(
                        RichText::new(format!(
                            "v{}  ·  {} {}",
                            env!("CARGO_PKG_VERSION"),
                            "Windows",
                            std::env::consts::ARCH
                        ))
                        .size(crate::ui::theme::SMALL)
                        .color(MUTED),
                    );
                });
            });

            ui.add_space(28.0);
            ui.separator();
            ui.add_space(20.0);
            self.about_updates(ui);
            ui.add_space(20.0);
            ui.separator();
            ui.add_space(20.0);

            ui.label(
                RichText::new("项目链接")
                    .size(crate::ui::theme::SECTION)
                    .strong(),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.hyperlink_to("GitHub 项目", "https://github.com/djkcyl/farwing");
                ui.add_space(16.0);
                ui.hyperlink_to("版本发布", "https://github.com/djkcyl/farwing/releases");
            });

            ui.add_space(28.0);
            ui.label(
                RichText::new("著作权、协议与许可")
                    .size(crate::ui::theme::SECTION)
                    .strong(),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new("本项目不代表网易，不主张拥有 UU 的协议、软件或标识权益。")
                    .size(crate::ui::theme::COMPACT_TEXT)
                    .color(MUTED),
            );
            ui.label(
                RichText::new(
                    "包含 FFmpeg 派生组件（LGPL-2.1-or-later）；第三方署名与许可独立适用。",
                )
                .size(crate::ui::theme::COMPACT_TEXT)
                .color(MUTED),
            );
            ui.horizontal_wrapped(|ui| {
                if ui.link("著作权与许可声明").clicked() {
                    self.center_ui.legal_document = Some(LegalDocument::License);
                }
                ui.add_space(16.0);
                if ui.link("第三方来源与许可").clicked() {
                    self.center_ui.legal_document = Some(LegalDocument::ThirdParty);
                }
            });
        });
    }

    fn legal_document(&mut self, ui: &mut egui::Ui) {
        let Some(document) = self.center_ui.legal_document else {
            return;
        };
        let (title, text) = match document {
            LegalDocument::License => (
                "Copyright and License Notice",
                include_str!("../../../../LICENSE"),
            ),
            LegalDocument::ThirdParty => (
                "Third-Party Notices and Licenses",
                concat!(
                    include_str!("../../../../THIRD_PARTY_NOTICES"),
                    "\n\nAppendix: SpeexDSP BSD license (Rust resampler adaptation)\n\n",
                    include_str!("../../../media/audio/COPYING.SpeexDSP"),
                    "\n\nAppendix: GNU LGPL 2.1 (covered components are licensed LGPL-2.1-or-later)\n\n",
                    include_str!("../../../media/decoder/COPYING.FFmpeg"),
                    "\n\nAppendix: OpenUUYC Display attribution and Microsoft Public License\n\n",
                    include_str!("../../../../drivers/display/UPSTREAM.md"),
                    "\n\n",
                    include_str!("../../../../drivers/display/LICENSE"),
                    "\n\nAppendix: OpenUUYC Audio attribution\n\n",
                    include_str!("../../../../drivers/audio/UPSTREAM.md"),
                    "\n\nAppendix: OxideAV MIT license (retained AVC/HEVC syntax primitives)\n\n",
                    include_str!("../../../../crates/codec/kernels/h264/COPYING.OxideAV"),
                    "\n\nAppendix: AV1 syntax (ChromiumOS adaptation, BSD-3-Clause)\n\n",
                    include_str!(
                        "../../../../crates/codec/kernels/av1/licenses/COPYING.ChromiumOS"
                    ),
                    "\n\nAppendix: AV1 syntax validation (dav1d adaptation)\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/COPYING.dav1d"),
                    "\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/COPYING.rav1d"),
                    "\n\nAppendix: AV1 Rust decoder API (MIT)\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/COPYING.rust-api"),
                    "\n\nAppendix: AV1 decoder SIMD contributions\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/COPYING.rav1e"),
                    "\n\n",
                    include_str!("../../../../crates/codec/kernels/av1/licenses/PATENTS.rav1e"),
                    "\n\n--- Bundled fonts ---\n\n",
                    include_str!("../../../../assets/fonts/LICENSE")
                ),
            ),
        };
        let back = crate::ui::controls::back_button(ui, "返回关于").clicked();
        ui.add_space(12.0);
        ui.label(RichText::new(title).size(theme::DIALOG_TITLE).strong());
        let can_escape = ui.ctx().memory(|m| m.top_modal_layer().is_none())
            && !egui::Popup::is_any_open(ui.ctx());
        if back
            || (can_escape
                && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
        {
            self.center_ui.legal_document = None;
            ui.ctx().request_repaint();
            return;
        }
        ui.add_space(18.0);
        ui.separator();
        ui.add_space(18.0);
        crate::ui::controls::page_scroll(("legal-page", title)).show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).monospace().size(crate::ui::theme::BODY))
                    .wrap()
                    .selectable(true),
            );
        });
    }

    fn about_updates(&mut self, ui: &mut egui::Ui) {
        crate::ui::controls::observe_notice(
            ui.ctx(),
            "client-update-error",
            "检查更新失败",
            crate::ui::controls::DialogIcon::Error,
            match &self.updates.state {
                State::Failed(error) => Some(error.as_str()),
                _ => None,
            },
        );
        let (message, color, can_open_dialog, button_label) = match &self.updates.state {
            State::Checking => {
                if let Some(secs) = self.updates.next_check_retry_wait() {
                    (
                        format!("等待网络就绪，{secs} 秒后自动重试检查…"),
                        MUTED,
                        false,
                        "立即重试",
                    )
                } else {
                    (
                        format!("正在检查最新{}…", self.updates.release_label()),
                        MUTED,
                        false,
                        "检查中…",
                    )
                }
            }
            State::Current => (
                format!("已是最新{}", self.updates.release_label()),
                GREEN,
                false,
                "检查更新",
            ),
            State::Ahead => (
                format!("当前版本高于已发布的最新{}", self.updates.release_label()),
                MUTED,
                false,
                "检查更新",
            ),
            State::NoRelease => (
                format!("暂无公开{}", self.updates.release_label()),
                MUTED,
                false,
                "检查更新",
            ),
            State::Failed(_) => (
                if let Some(secs) = self.updates.next_check_retry_wait() {
                    format!("未能检查更新（{secs} 秒后自动重试）")
                } else {
                    "未能检查更新".into()
                },
                RED,
                false,
                "检查更新",
            ),
            State::Available { info, .. } => (
                format!(
                    "发现{} v{}",
                    if info.prerelease {
                        "测试版"
                    } else {
                        "新版本"
                    },
                    info.version
                ),
                BLUE,
                true,
                "查看并更新",
            ),
            State::Downloading {
                info,
                downloaded,
                total,
                verifying,
                ..
            } => {
                let msg = if *verifying {
                    format!("正在校验 v{} 数字签名…", info.version)
                } else if *total > 0 {
                    let pct = ((*downloaded as f64 / *total as f64) * 100.0).clamp(0.0, 100.0);
                    format!(
                        "正在下载 v{}（{:.1}% · {:.1} / {:.1} MiB）",
                        info.version,
                        pct,
                        *downloaded as f64 / 1_048_576.0,
                        *total as f64 / 1_048_576.0
                    )
                } else {
                    format!(
                        "正在下载 v{}（{:.1} MiB）",
                        info.version,
                        *downloaded as f64 / 1_048_576.0
                    )
                };
                (msg, BLUE, true, "查看进度")
            }
            State::ReadyToInstall { info, .. } => (
                format!("v{} 已下载并验签完成，可立即重启更新", info.version),
                GREEN,
                true,
                "重启更新",
            ),
            State::Applying { info, .. } => (
                format!("正在应用 v{} 更新…", info.version),
                BLUE,
                false,
                "更新中…",
            ),
        };
        let busy = self.updates.is_check_in_flight()
            || matches!(self.updates.state, State::Applying { .. });
        let wait = self.updates.retry_wait();
        let enabled = !busy && (can_open_dialog || wait == 0);
        let mut clicked = false;
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 56.0), Sense::hover());
        let mut row_ui = ui.new_child(egui::UiBuilder::new().max_rect(row));
        row_ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            let response = ui.add_enabled(enabled, primary(button_label));
            clicked = response.clicked();
            if !enabled && !busy {
                response.on_disabled_hover_text(format!("{wait} 秒后可重新检查"));
            }
            let status_hover = match &self.updates.state {
                State::Failed(error) if !error.trim().is_empty() => {
                    format!("未能检查更新：{error}")
                }
                _ => message.clone(),
            };
            ui.with_layout(egui::Layout::top_down(Align::Min), |ui| {
                ui.label(RichText::new("软件更新").size(theme::SECTION).strong());
                ui.add(
                    egui::Label::new(
                        RichText::new(&message)
                            .size(theme::COMPACT_TEXT)
                            .color(color),
                    )
                    .truncate()
                    .show_tooltip_when_elided(false),
                )
                .on_hover_text(status_hover);
            });
        });
        if clicked {
            if can_open_dialog {
                self.updates.dialog_open = true;
            } else {
                self.updates.request(ui.ctx());
            }
        }
        let mut auto_dl = self.updates.auto_download();
        form_row_content(
            ui,
            "静默下载新版本",
            "发现新版本后自动在后台下载并校验签名，就绪后提示重启更新",
            |ui| {
                if crate::ui::controls::switch(ui, &mut auto_dl).changed() {
                    let _ = self.updates.set_auto_download(auto_dl, ui.ctx());
                }
            },
        );
        let mut allow = self.updates.allow_prerelease();
        form_row_content(
            ui,
            "允许测试版",
            "检查 alpha、beta、rc 等测试版更新",
            |ui| {
                if crate::ui::controls::switch(ui, &mut allow).changed() {
                    let _ = self.updates.set_allow_prerelease(allow, ui.ctx());
                }
            },
        );
        if let Some(error) = &self.updates.settings_error {
            ui.colored_label(AMBER, error);
        }
    }
}

fn about_title(
    ui: &mut egui::Ui,
    unlock: &mut crate::features::stream_control::easter_egg::Unlock,
) {
    use crate::features::stream_control::easter_egg;
    let title = RichText::new(crate::APP_NAME)
        .size(theme::TITLE)
        .strong()
        .color(TEXT);
    let (pos, mut galley, _) = egui::Label::new(title).selectable(false).layout_in_ui(ui);
    // Only the first glyph owns the click target. Paint the label ourselves
    // so hover, focus and repeated clicks reveal no button decoration.
    if let Some(glyph) = galley.rows.first().and_then(|row| row.glyphs.first()) {
        let rect = egui::Rect::from_min_size(pos, vec2(glyph.advance_width, galley.size().y));
        let response = ui.interact(rect, ui.id().with("about-title-o"), Sense::click());
        if response.clicked_by(egui::PointerButton::Primary)
            && response
                .interact_pointer_pos()
                .is_some_and(|p| rect.contains(p))
        {
            if let Err(error) = unlock.click() {
                crate::ui::controls::notice(
                    ui.ctx(),
                    "stream-easter-egg",
                    "开启失败",
                    crate::ui::controls::DialogIcon::Error,
                    error.to_string(),
                );
            }
        }
    }
    if easter_egg::enabled() {
        let mut job = (*galley.job).clone();
        let mut first = job.sections[0].clone();
        first.byte_range = egui::text::ByteIndex(0)..egui::text::ByteIndex(1);
        first.format.color = BLUE;
        job.sections[0].byte_range.start = egui::text::ByteIndex(1);
        job.sections.insert(0, first);
        galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
    }
    ui.painter().galley(pos, galley, TEXT);
}
