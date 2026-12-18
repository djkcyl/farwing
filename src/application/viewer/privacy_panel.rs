//! Viewer top-bar Privacy & Security popover panel (Privacy Screen + Cloud Screensaver + Mute + Auto-Lock).
use crate::{
    account::api::screensaver::{
        MAX_CUSTOM_SCREENSAVER_BYTES, MIN_CUSTOM_SCREENSAVER_HEIGHT, MIN_CUSTOM_SCREENSAVER_WIDTH,
        ReviewStatus, ScreensaverDetail, download_screensaver_image,
        query_screensaver_review_status,
    },
    features::stream_control::{PrivacyScreenMode, StreamControlHandle},
    ui::{
        controls::menu_row,
        theme::{
            ACCENT, AMBER, BG, COMPACT_TEXT, GREEN, HOVER, LINE, MUTED, PANEL_RADIUS, RED, SMALL,
            SURFACE, TEXT, TINY,
        },
    },
};
use egui::{
    Align, ColorImage, FontId, RichText, Sense, Stroke, TextureHandle, TextureOptions, vec2,
};
use std::{
    collections::{HashMap, HashSet},
    io::Read as _,
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

const PANEL_WIDTH: f32 = 304.0;
const ROW_HEIGHT: f32 = crate::ui::theme::MENU_HEIGHT;
const NOTICE_TTL: Duration = Duration::from_secs(4);

enum BgEvent {
    DetailLoaded {
        generation: u64,
        result: Result<ScreensaverDetail, String>,
    },
    SelectionSaved {
        generation: u64,
        selected_type: String,
        selected_preset_id: String,
        result: Result<(), String>,
    },
    ThumbLoaded {
        url: String,
        image: ColorImage,
    },
    ThumbFailed {
        url: String,
    },
    CustomUploaded(Result<String, String>),
    ReviewUpdated {
        generation: u64,
        url: String,
        status: ReviewStatus,
        from_upload_poll: bool,
    },
    ReviewPollFinished {
        generation: u64,
    },
    FilePicked(Option<PathBuf>),
}

#[derive(Default)]
pub(in crate::application::viewer) struct PrivacyPanelUi {
    pub(in crate::application::viewer) open: bool,
    was_open: bool,
    screensaver_page: bool,
    detail: Option<ScreensaverDetail>,
    detail_generation: u64,
    save_generation: u64,
    review_generation: u64,
    review_polling_url: Option<String>,
    loading_detail: bool,
    saving: bool,
    uploading: bool,
    picking_file: bool,
    local_error: Option<String>,
    local_notice: Option<(Instant, String)>,
    review_status: Option<(String, ReviewStatus)>,
    thumbs: HashMap<String, TextureHandle>,
    thumbs_in_flight: HashSet<String>,
    thumbs_failed: HashSet<String>,
    events_tx: Option<mpsc::Sender<BgEvent>>,
    events_rx: Option<mpsc::Receiver<BgEvent>>,
}

impl PrivacyPanelUi {
    fn sender(&mut self) -> mpsc::Sender<BgEvent> {
        if let Some(tx) = &self.events_tx {
            return tx.clone();
        }
        let (tx, rx) = mpsc::channel();
        self.events_tx = Some(tx.clone());
        self.events_rx = Some(rx);
        tx
    }

    fn set_notice(&mut self, msg: impl Into<String>) {
        self.local_notice = Some((Instant::now(), msg.into()));
    }

    fn clear_feedback(&mut self) {
        self.local_error = None;
        self.local_notice = None;
    }

    fn active_notice(&self, ctx: &egui::Context) -> Option<&str> {
        let (at, text) = self.local_notice.as_ref()?;
        let elapsed = at.elapsed();
        if elapsed >= NOTICE_TTL {
            return None;
        }
        ctx.request_repaint_after(NOTICE_TTL - elapsed);
        Some(text.as_str())
    }

    fn prune_thumbs(&mut self) {
        let Some(detail) = &self.detail else {
            self.thumbs.clear();
            return;
        };
        let mut active: HashSet<&str> = detail
            .presets
            .iter()
            .filter(|p| !p.image_url.is_empty())
            .map(|p| p.image_url.as_str())
            .collect();
        if !detail.custom_image.is_empty() {
            active.insert(detail.custom_image.as_str());
        }
        self.thumbs.retain(|url, _| active.contains(url.as_str()));
    }

    fn drain_events(&mut self, ctx: &egui::Context, handle: &StreamControlHandle) {
        let mut received = Vec::new();
        if let Some(rx) = &self.events_rx {
            while let Ok(ev) = rx.try_recv() {
                received.push(ev);
            }
        }
        for ev in received {
            match ev {
                BgEvent::DetailLoaded { generation, result } => {
                    if generation != self.detail_generation {
                        continue;
                    }
                    self.loading_detail = false;
                    match result {
                        Ok(detail) => {
                            let custom_url = detail.custom_image.clone();
                            self.detail = Some(detail);
                            self.local_error = None;
                            self.prune_thumbs();
                            if !custom_url.is_empty() {
                                // Preserve any already-running post-upload review poll for the same URL.
                                if self.review_polling_url.as_deref() != Some(custom_url.as_str()) {
                                    self.start_review_query(ctx, handle, custom_url, false);
                                }
                            } else {
                                self.review_status = None;
                                self.review_polling_url = None;
                            }
                            self.ensure_thumbnails(ctx, handle);
                        }
                        Err(err) => {
                            self.local_error = Some(err);
                        }
                    }
                }
                BgEvent::SelectionSaved {
                    generation,
                    selected_type,
                    selected_preset_id,
                    result,
                } => {
                    if generation != self.save_generation {
                        continue;
                    }
                    self.saving = false;
                    match result {
                        Ok(()) => {
                            if let Some(detail) = &mut self.detail {
                                detail.selected_type = selected_type;
                                detail.selected_preset_id = selected_preset_id;
                            }
                            self.local_error = None;
                            if let Err(err) = handle.request_update_screensaver() {
                                self.set_notice(format!("屏保已保存（未通知被控端：{err}）"));
                            } else {
                                self.set_notice("屏保已保存并通知被控端更新");
                            }
                        }
                        Err(err) => {
                            self.local_error = Some(format!("保存屏保失败：{err}"));
                        }
                    }
                }
                BgEvent::ThumbLoaded { url, image } => {
                    self.thumbs_in_flight.remove(&url);
                    self.thumbs_failed.remove(&url);
                    let still_needed = self.detail.as_ref().is_some_and(|d| {
                        d.custom_image == url || d.presets.iter().any(|p| p.image_url == url)
                    });
                    if still_needed {
                        let tex = ctx.load_texture(
                            format!("screensaver-thumb-{url}"),
                            image,
                            TextureOptions::LINEAR,
                        );
                        self.thumbs.insert(url, tex);
                    }
                }
                BgEvent::ThumbFailed { url } => {
                    self.thumbs_in_flight.remove(&url);
                    self.thumbs_failed.insert(url);
                }
                BgEvent::CustomUploaded(res) => {
                    self.uploading = false;
                    match res {
                        Ok(url) => {
                            if let Some(detail) = &mut self.detail {
                                detail.custom_image = url.clone();
                            }
                            self.local_error = None;
                            self.set_notice("自定义图片已上传，正在查询审核状态…");
                            self.review_status = Some((url.clone(), ReviewStatus::Reviewing));
                            self.thumbs.remove(&url);
                            self.thumbs_failed.remove(&url);
                            self.prune_thumbs();
                            self.ensure_thumbnails(ctx, handle);
                            self.start_review_query(ctx, handle, url, true);
                            self.start_save_selection(ctx, handle, "custom".into(), None);
                        }
                        Err(err) => {
                            self.local_error = Some(err);
                        }
                    }
                }
                BgEvent::ReviewUpdated {
                    generation,
                    url,
                    status,
                    from_upload_poll,
                } => {
                    if generation != self.review_generation {
                        continue;
                    }
                    let current_custom = self
                        .detail
                        .as_ref()
                        .map(|d| d.custom_image.as_str())
                        .unwrap_or_default();
                    if current_custom != url {
                        continue;
                    }
                    self.review_status = Some((url, status));
                    if status != ReviewStatus::Reviewing {
                        self.review_polling_url = None;
                    }
                    if from_upload_poll {
                        if status == ReviewStatus::Approved {
                            self.set_notice("自定义屏保已审核通过");
                            let _ = handle.request_update_screensaver();
                        } else if status == ReviewStatus::Rejected {
                            self.local_error = Some("自定义屏保图片审核未通过，请更换图片".into());
                        }
                    }
                }
                BgEvent::ReviewPollFinished { generation } => {
                    if generation == self.review_generation {
                        self.review_polling_url = None;
                    }
                }
                BgEvent::FilePicked(path) => {
                    self.picking_file = false;
                    if let Some(path) = path {
                        if self.open {
                            self.start_upload_custom(ctx, handle, path);
                        }
                    }
                }
            }
            ctx.request_repaint();
        }
    }

    fn start_fetch_detail(&mut self, ctx: &egui::Context, handle: &StreamControlHandle) {
        if self.loading_detail || self.saving || self.uploading || self.picking_file {
            return;
        }
        let Some(sc) = handle.screensaver_context() else {
            self.local_error = Some("当前会话不支持云端屏保配置".into());
            return;
        };
        self.loading_detail = true;
        self.local_error = None;
        // Allow previously failed thumbnails to retry without duplicating still-running downloads.
        self.thumbs_failed.clear();
        self.detail_generation = self.detail_generation.wrapping_add(1);
        let generation = self.detail_generation;
        let tx = self.sender();
        let repaint = ctx.clone();
        sc.runtime.spawn(async move {
            let res = tokio::select! {
                _ = sc.cancel.cancelled() => return,
                res = sc.client.screensaver_detail(&sc.device_id) => res,
            }
            .map_err(|e| format!("读取屏保配置失败：{e:#}"));
            let _ = tx.send(BgEvent::DetailLoaded {
                generation,
                result: res,
            });
            repaint.request_repaint();
        });
    }

    fn start_save_selection(
        &mut self,
        ctx: &egui::Context,
        handle: &StreamControlHandle,
        selected_type: String,
        selected_preset_id: Option<String>,
    ) {
        if self.saving {
            return;
        }
        let Some(sc) = handle.screensaver_context() else {
            self.local_error = Some("当前会话不支持保存云端屏保".into());
            return;
        };
        self.saving = true;
        self.local_error = None;
        self.save_generation = self.save_generation.wrapping_add(1);
        let generation = self.save_generation;
        let tx = self.sender();
        let repaint = ctx.clone();
        let preset_for_event = selected_preset_id.clone().unwrap_or_default();
        let type_for_event = selected_type.clone();
        sc.runtime.spawn(async move {
            let res = tokio::select! {
                _ = sc.cancel.cancelled() => return,
                res = sc.client.save_screensaver_selection(
                    &sc.device_id,
                    &selected_type,
                    selected_preset_id.as_deref(),
                ) => res,
            }
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgEvent::SelectionSaved {
                generation,
                selected_type: type_for_event,
                selected_preset_id: preset_for_event,
                result: res,
            });
            repaint.request_repaint();
        });
    }

    fn start_pick_file(&mut self, ctx: &egui::Context, owner_raw: Option<usize>) {
        if self.picking_file || self.uploading || self.saving || self.loading_detail {
            return;
        }
        self.picking_file = true;
        self.local_error = None;
        let tx = self.sender();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("screensaver-file-picker".into())
            .spawn(move || {
                let path = pick_image_file_dialog(owner_raw);
                let _ = tx.send(BgEvent::FilePicked(path));
                repaint.request_repaint();
            });
        if let Err(error) = spawned {
            self.picking_file = false;
            self.local_error = Some(format!("打开文件选择器失败：{error}"));
        }
    }

    fn start_upload_custom(
        &mut self,
        ctx: &egui::Context,
        handle: &StreamControlHandle,
        path: PathBuf,
    ) {
        if self.uploading || self.saving {
            return;
        }
        let Some(sc) = handle.screensaver_context() else {
            self.local_error = Some("当前会话不支持上传自定义屏保".into());
            return;
        };
        self.uploading = true;
        self.local_error = None;
        self.set_notice("正在校验并上传自定义屏保…");
        let tx = self.sender();
        let repaint = ctx.clone();
        sc.runtime.spawn(async move {
            let validation = tokio::task::spawn_blocking(move || validate_custom_image(&path))
                .await
                .map_err(|_| "图片校验任务中断".to_owned())
                .and_then(|r| r);
            if sc.cancel.is_cancelled() {
                return;
            }
            let bytes = match validation {
                Ok(bytes) => bytes,
                Err(err) => {
                    let _ = tx.send(BgEvent::CustomUploaded(Err(err)));
                    repaint.request_repaint();
                    return;
                }
            };
            let res = tokio::select! {
                _ = sc.cancel.cancelled() => return,
                res = sc.client.upload_custom_screensaver(&sc.device_id, bytes) => res,
            }
            .map_err(|e| format!("上传自定义屏保失败：{e:#}"));
            let _ = tx.send(BgEvent::CustomUploaded(res));
            repaint.request_repaint();
        });
    }

    fn start_review_query(
        &mut self,
        ctx: &egui::Context,
        handle: &StreamControlHandle,
        url: String,
        poll_until_done: bool,
    ) {
        let Some(sc) = handle.screensaver_context() else {
            return;
        };
        self.review_generation = self.review_generation.wrapping_add(1);
        let generation = self.review_generation;
        self.review_polling_url = poll_until_done.then(|| url.clone());
        let tx = self.sender();
        let repaint = ctx.clone();
        sc.runtime.spawn(async move {
            let max_attempts = if poll_until_done { 15 } else { 1 };
            let mut consecutive_errors = 0u32;
            for attempt in 0..max_attempts {
                if attempt > 0 {
                    tokio::select! {
                        _ = sc.cancel.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
                let queried = tokio::select! {
                    _ = sc.cancel.cancelled() => return,
                    res = query_screensaver_review_status(&url) => res,
                };
                match queried {
                    Ok(status) => {
                        consecutive_errors = 0;
                        let done = status != ReviewStatus::Reviewing;
                        let _ = tx.send(BgEvent::ReviewUpdated {
                            generation,
                            url: url.clone(),
                            status,
                            from_upload_poll: poll_until_done,
                        });
                        repaint.request_repaint();
                        if done {
                            break;
                        }
                    }
                    Err(error) => {
                        consecutive_errors += 1;
                        tracing::debug!(
                            %error,
                            attempt,
                            consecutive_errors,
                            "screensaver review_status query failed"
                        );
                        if !poll_until_done || consecutive_errors >= 3 {
                            break;
                        }
                    }
                }
            }
            if poll_until_done {
                let _ = tx.send(BgEvent::ReviewPollFinished { generation });
                repaint.request_repaint();
            }
        });
    }

    fn ensure_thumbnails(&mut self, ctx: &egui::Context, handle: &StreamControlHandle) {
        let Some(detail) = &self.detail else {
            return;
        };
        let Some(sc) = handle.screensaver_context() else {
            return;
        };
        let mut urls: Vec<String> = detail
            .presets
            .iter()
            .filter(|p| !p.image_url.is_empty())
            .map(|p| p.image_url.clone())
            .collect();
        if !detail.custom_image.is_empty() {
            urls.push(detail.custom_image.clone());
        }
        for url in urls {
            if self.thumbs.contains_key(&url)
                || self.thumbs_failed.contains(&url)
                || !self.thumbs_in_flight.insert(url.clone())
            {
                continue;
            }
            let tx = self.sender();
            let repaint = ctx.clone();
            let cancel = sc.cancel.clone();
            sc.runtime.spawn(async move {
                let bytes = tokio::select! {
                    _ = cancel.cancelled() => return,
                    res = download_screensaver_image(&url) => res,
                };
                let Ok(bytes) = bytes else {
                    let _ = tx.send(BgEvent::ThumbFailed { url });
                    repaint.request_repaint();
                    return;
                };
                let decoded = tokio::task::spawn_blocking(move || decode_thumbnail(&bytes)).await;
                if cancel.is_cancelled() {
                    return;
                }
                if let Ok(Some(image)) = decoded {
                    let _ = tx.send(BgEvent::ThumbLoaded { url, image });
                } else {
                    let _ = tx.send(BgEvent::ThumbFailed { url });
                }
                repaint.request_repaint();
            });
        }
    }
}

pub(in crate::application::viewer) fn show_privacy_panel_window(
    ctx: &egui::Context,
    handle: &StreamControlHandle,
    state: &mut PrivacyPanelUi,
    owner_hwnd: Option<usize>,
    anchor_offset: egui::Vec2,
) {
    state.drain_events(ctx, handle);
    let snapshot = handle.snapshot();
    if !state.open {
        if state.was_open {
            state.was_open = false;
            state.screensaver_page = false;
            state.clear_feedback();
        }
        return;
    }
    state.was_open = true;

    if ctx.input(|input| input.key_pressed(egui::Key::Escape))
        && !egui::Popup::is_any_open(ctx)
        && !ctx.any_popup_open()
        && !ctx.text_edit_focused()
        && ctx.memory(|m| m.top_modal_layer().is_none())
    {
        if state.screensaver_page {
            state.screensaver_page = false;
            state.clear_feedback();
        } else {
            state.open = false;
        }
    }

    let mut open = state.open;
    let mut close = false;
    egui::Window::new("隐私与安全")
        .id(egui::Id::new("runtime-privacy-security-window"))
        .open(&mut open)
        .collapsible(false)
        .auto_sized()
        .title_bar(false)
        .anchor(egui::Align2::RIGHT_TOP, anchor_offset)
        .default_width(PANEL_WIDTH + 24.0)
        .frame(
            egui::Frame::new()
                .fill(BG)
                .stroke(Stroke::new(1.0, LINE))
                .corner_radius(PANEL_RADIUS)
                .inner_margin(egui::Margin::symmetric(12, 8)),
        )
        .show(ctx, |ui| {
            crate::application::viewer::stream_menu::menu_style(ui);
            ui.set_width(PANEL_WIDTH);

            // Header bar
            ui.horizontal(|ui| {
                if state.screensaver_page
                    && crate::ui::controls::back_icon_button(
                        ui,
                        "返回隐私与安全",
                        crate::ui::controls::COMPACT_HEIGHT,
                    )
                    .clicked()
                {
                    state.screensaver_page = false;
                    state.clear_feedback();
                }
                ui.label(
                    RichText::new(if state.screensaver_page {
                        "设置隐私屏保"
                    } else {
                        "隐私与安全"
                    })
                    .size(COMPACT_TEXT)
                    .strong(),
                );
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if crate::ui::controls::close_button(
                        ui,
                        "关闭",
                        crate::ui::controls::COMPACT_HEIGHT,
                    )
                    .clicked()
                    {
                        close = true;
                    }
                    if state.screensaver_page {
                        let refresh_enabled =
                            !state.saving && !state.uploading && !state.picking_file;
                        let refresh_resp = ui
                            .add_enabled_ui(refresh_enabled, |ui| {
                                crate::ui::controls::refresh_icon_button(
                                    ui,
                                    "重新拉取云端屏保配置",
                                    crate::ui::controls::COMPACT_HEIGHT,
                                    state.loading_detail,
                                )
                            })
                            .inner
                            .on_disabled_hover_text("正在保存或上传屏保，请稍候");
                        if refresh_resp.clicked() {
                            state.start_fetch_detail(ctx, handle);
                        }
                    }
                });
            });

            ui.add_space(4.0);
            separator(ui);
            ui.add_space(4.0);

            if state.screensaver_page {
                draw_screensaver_page(ctx, ui, handle, &snapshot.privacy, state, owner_hwnd);
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("privacy-main-scroll")
                    .max_height((ctx.content_rect().height() - 150.0).max(140.0))
                    .show(ui, |ui| {
                        draw_main_privacy_page(ctx, ui, handle, &snapshot, state);
                    });
            }
        });

    if close {
        open = false;
    }
    if !open {
        state.was_open = false;
        state.screensaver_page = false;
        state.clear_feedback();
    }
    state.open = open;
}

fn draw_main_privacy_page(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    handle: &StreamControlHandle,
    snapshot: &crate::features::stream_control::StreamControlSnapshot,
    state: &mut PrivacyPanelUi,
) {
    let privacy = &snapshot.privacy;
    let busy = privacy.pending.is_some();

    ui.horizontal(|ui| {
        ui.label(RichText::new("隐私屏模式").size(SMALL).color(MUTED));
        if let Some(pending) = privacy.pending {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.spinner();
                ui.label(
                    RichText::new(format!("正在切换到{}…", pending.label()))
                        .size(TINY)
                        .color(ACCENT),
                );
            });
        } else if privacy.mode.is_active() {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("已开启 · {}", privacy.mode.label()))
                        .size(TINY)
                        .color(GREEN),
                );
            });
        }
    });
    ui.add_space(4.0);

    // Off (不启用)
    let off_enabled =
        snapshot.ready && !busy && (privacy.normal_supported || privacy.mode.is_active());
    let off_resp = menu_row(
        ui,
        "不启用",
        "正常显示画面",
        Some(privacy.mode == PrivacyScreenMode::Off),
        off_enabled,
        false,
    );
    if off_resp.clicked() && privacy.mode != PrivacyScreenMode::Off {
        state.clear_feedback();
        if let Err(err) = handle.set_privacy_mode(PrivacyScreenMode::Off, "privacy_status_panel") {
            state.local_error = Some(err.to_string());
        }
    }
    if !off_enabled {
        off_resp.on_hover_text(if !snapshot.ready {
            "正在等待连接就绪"
        } else if busy {
            "正在切换隐私屏，请稍候"
        } else {
            "当前设备不支持隐私屏控制"
        });
    }

    // Enhanced Privacy (关闭显示屏)
    let enhanced_detail = if privacy.enhanced_entitlement_locked {
        "需权益"
    } else {
        "关闭物理显示器"
    };
    let enhanced_enabled = snapshot.ready && !busy && privacy.enhanced_supported;
    let enhanced_resp = menu_row(
        ui,
        "关闭显示屏",
        enhanced_detail,
        Some(privacy.mode == PrivacyScreenMode::Enhanced),
        enhanced_enabled,
        false,
    );
    if enhanced_resp.clicked() && privacy.mode != PrivacyScreenMode::Enhanced {
        state.clear_feedback();
        if let Err(err) =
            handle.set_privacy_mode(PrivacyScreenMode::Enhanced, "privacy_status_panel")
        {
            state.local_error = Some(err.to_string());
        }
    }
    if !enhanced_enabled && !busy {
        enhanced_resp.on_hover_text(if !snapshot.ready {
            "等待连接就绪"
        } else if privacy.enhanced_entitlement_locked {
            "当前账号权益未开通关闭显示屏"
        } else {
            "当前被控端不支持关闭显示屏"
        });
    }

    // Normal Privacy (隐私屏保)
    let normal_enabled = snapshot.ready && !busy && privacy.normal_supported;
    let normal_resp = menu_row(
        ui,
        "隐私屏保",
        "防窥遮罩 / 屏保",
        Some(privacy.mode == PrivacyScreenMode::Normal),
        normal_enabled,
        false,
    );
    if normal_resp.clicked() && privacy.mode != PrivacyScreenMode::Normal {
        state.clear_feedback();
        if let Err(err) = handle.set_privacy_mode(PrivacyScreenMode::Normal, "privacy_status_panel")
        {
            state.local_error = Some(err.to_string());
        }
    }
    if !normal_enabled && !busy {
        normal_resp.on_hover_text(if !snapshot.ready {
            "等待连接就绪"
        } else {
            "当前被控端或会话暂不支持隐私屏保"
        });
    }

    if privacy.mode.is_active() {
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new("被控端已屏蔽本机键鼠；按 Ctrl+Alt+Shift+P 可立即退出并锁屏。")
                    .size(TINY)
                    .color(MUTED),
            )
            .wrap(),
        );
    }

    // Screensaver settings entry
    ui.add_space(4.0);
    let ss_detail = if privacy.screensaver_updating {
        "同步中…"
    } else {
        "预设 / 自定义"
    };
    let ss_resp = menu_row(
        ui,
        "设置隐私屏保",
        ss_detail,
        None,
        privacy.screensaver_supported,
        true,
    );
    if ss_resp.clicked() {
        state.screensaver_page = true;
        state.clear_feedback();
        handle.clear_privacy_error();
        if state.detail.is_none() {
            state.start_fetch_detail(ctx, handle);
        }
    }
    if !privacy.screensaver_supported {
        ss_resp.on_hover_text("当前设备或会话不支持云端隐私屏保");
    }

    // Error / notice feedback
    let active_error = state.local_error.as_deref().or(privacy.error.as_deref());
    let active_notice = state.active_notice(ctx).or(privacy.notice.as_deref());
    if let Some(error) = active_error {
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(error).size(TINY).color(RED));
        });
    } else if let Some(notice) = active_notice {
        ui.add_space(6.0);
        ui.label(RichText::new(notice).size(TINY).color(GREEN));
    }

    // Consolidated Security & Sound section (5A)
    let supports_mute =
        handle.supports_feature(crate::account::feature_ability::Feature::RemoteMute);
    let supports_lock =
        handle.supports_feature(crate::account::feature_ability::Feature::DisconnectLock);
    if supports_mute || supports_lock {
        ui.add_space(6.0);
        separator(ui);
        ui.add_space(6.0);
        ui.label(RichText::new("声音与锁屏保护").size(SMALL).color(MUTED));
        ui.add_space(2.0);
        let can_sys = snapshot.ready;
        let can_sys_reason = "正在等待连接就绪";
        ui.add_enabled_ui(can_sys, |ui| {
            if supports_mute {
                let mut muted = snapshot.remote_mute_system;
                if switch_row(ui, "被控端静音", &mut muted)
                    .on_hover_text("静音或恢复被控端本机扬声器")
                    .on_disabled_hover_text(can_sys_reason)
                    .changed()
                    && let Err(e) = handle.send_simple_action(if muted { 14 } else { 16 }, None)
                {
                    state.local_error = Some(e.to_string());
                }
                if muted {
                    let mut permanent = snapshot.remote_mute_permanent;
                    if switch_row(ui, "断开后保持静音", &mut permanent)
                        .on_hover_text("开启后断开连接不会自动取消被控端静音")
                        .on_disabled_hover_text(can_sys_reason)
                        .changed()
                        && let Err(e) =
                            handle.send_simple_action(if permanent { 17 } else { 18 }, None)
                    {
                        state.local_error = Some(e.to_string());
                    }
                }
            }
            if supports_lock {
                let mut auto_lock = snapshot.remote_auto_lock;
                if switch_row(ui, "断开后自动锁屏", &mut auto_lock)
                    .on_hover_text("断开远控连接后自动锁定被控端屏幕")
                    .on_disabled_hover_text(can_sys_reason)
                    .changed()
                    && let Err(e) =
                        handle.send_simple_action(19, Some(if auto_lock { 2 } else { 1 }))
                {
                    state.local_error = Some(e.to_string());
                }
            }
        });
    }
}

fn draw_screensaver_page(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    handle: &StreamControlHandle,
    privacy: &crate::features::stream_control::PrivacyScreenSnapshot,
    state: &mut PrivacyPanelUi,
    owner_hwnd: Option<usize>,
) {
    if state.loading_detail {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(
                RichText::new("正在加载云端屏保配置…")
                    .size(SMALL)
                    .color(MUTED),
            );
        });
        return;
    }

    let Some(detail) = state.detail.clone() else {
        ui.label(RichText::new("未能获取屏保配置。").size(SMALL).color(MUTED));
        if let Some(err) = state.local_error.as_deref().or(privacy.error.as_deref()) {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(err).size(TINY).color(RED));
            });
        }
        ui.add_space(6.0);
        if ui
            .add(crate::ui::controls::secondary("重试加载").min_size(vec2(64.0, ROW_HEIGHT)))
            .clicked()
        {
            state.start_fetch_detail(ctx, handle);
        }
        return;
    };

    let busy = state.saving || state.uploading || state.picking_file;
    let mut select_action: Option<(String, Option<String>)> = None;
    let mut trigger_upload = false;

    egui::ScrollArea::vertical()
        .id_salt("privacy-screensaver-scroll")
        .max_height((ctx.content_rect().height() - 170.0).clamp(140.0, 360.0))
        .show(ui, |ui| {
            // Pure black option
            let is_black = detail.selected_type == "black"
                || (detail.selected_type.is_empty() && detail.selected_preset_id.is_empty());
            if screensaver_card(
                ui,
                "纯黑屏保",
                "始终显示纯黑色防窥画面",
                ThumbState::PureBlack,
                is_black,
                !busy,
            )
            .clicked()
            {
                select_action = Some(("black".into(), None));
            }
            ui.add_space(6.0);

            // Cloud presets
            for (idx, preset) in detail.presets.iter().enumerate() {
                let selected = detail.selected_type == "preset"
                    && detail.selected_preset_id == preset.preset_id;
                let thumb = thumb_state(state, &preset.image_url);
                let title = format!("官方预设 {}", idx + 1);
                let sub = if preset.vertical_url.is_empty() {
                    "横屏适配"
                } else {
                    "横竖屏自适应"
                };
                if screensaver_card(ui, &title, sub, thumb, selected, !busy).clicked() {
                    select_action = Some(("preset".into(), Some(preset.preset_id.clone())));
                }
                ui.add_space(6.0);
            }

            // Custom screensaver section
            separator(ui);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("自定义屏保").size(SMALL).color(MUTED));
                if let Some((url, status)) = &state.review_status
                    && *url == detail.custom_image
                {
                    let color = match status {
                        ReviewStatus::Approved => GREEN,
                        ReviewStatus::Rejected => RED,
                        ReviewStatus::Reviewing => AMBER,
                        ReviewStatus::Other(_) => MUTED,
                    };
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(status.label()).size(TINY).color(color));
                    });
                }
            });
            ui.add_space(4.0);

            if !detail.custom_image.is_empty() {
                let is_custom = detail.selected_type == "custom";
                let thumb = thumb_state(state, &detail.custom_image);
                let resp = screensaver_card(
                    ui,
                    "已上传的自定义屏保",
                    if privacy.custom_screensaver_allowed {
                        "点击应用到被控端"
                    } else {
                        "需要自定义屏保权益"
                    },
                    thumb,
                    is_custom,
                    !busy && privacy.custom_screensaver_allowed,
                );
                if resp.clicked() {
                    select_action = Some(("custom".into(), None));
                }
                ui.add_space(6.0);
            }

            let upload_enabled = !busy && privacy.custom_screensaver_allowed;
            let upload_btn = ui
                .add_enabled(
                    upload_enabled,
                    crate::ui::controls::secondary(if state.uploading {
                        "正在上传自定义图片…"
                    } else {
                        "上传自定义图片…"
                    })
                    .min_size(vec2(ui.available_width(), ROW_HEIGHT)),
                )
                .on_hover_text("支持 JPG / PNG，大小 ≤ 2 MB，分辨率 ≥ 1920×1080")
                .on_disabled_hover_text(if !privacy.custom_screensaver_allowed {
                    "当前账号权益未开通自定义隐私屏保"
                } else {
                    "正在处理中…"
                });
            if upload_btn.clicked() {
                trigger_upload = true;
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new("格式：JPG / PNG · 大小 ≤ 2 MB · 分辨率 ≥ 1920×1080")
                    .size(TINY)
                    .color(MUTED),
            );
        });

    if let Some((kind, preset_id)) = select_action {
        state.start_save_selection(ctx, handle, kind, preset_id);
    }
    if trigger_upload {
        state.start_pick_file(ctx, owner_hwnd);
    }

    if let Some(err) = state.local_error.as_deref().or(privacy.error.as_deref()) {
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(err).size(TINY).color(RED));
        });
    } else if let Some(notice) = state.active_notice(ctx).or(privacy.notice.as_deref()) {
        ui.add_space(6.0);
        ui.label(RichText::new(notice).size(TINY).color(GREEN));
    }
}

#[derive(Clone, Copy)]
enum ThumbState<'a> {
    PureBlack,
    Loaded(&'a TextureHandle),
    Loading,
    Failed,
}

fn thumb_state<'a>(state: &'a PrivacyPanelUi, url: &str) -> ThumbState<'a> {
    if url.is_empty() {
        ThumbState::Failed
    } else if let Some(tex) = state.thumbs.get(url) {
        ThumbState::Loaded(tex)
    } else if state.thumbs_in_flight.contains(url) {
        ThumbState::Loading
    } else {
        ThumbState::Failed
    }
}

fn screensaver_card(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    thumb_state: ThumbState<'_>,
    selected: bool,
    enabled: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), 54.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let response = if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    };
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, selected, title)
    });
    let fill = if selected {
        crate::ui::theme::SELECTED
    } else if enabled && response.hovered() {
        HOVER
    } else {
        SURFACE
    };
    let border = if selected { ACCENT } else { LINE };
    ui.painter()
        .rect_filled(rect, crate::ui::theme::CONTROL_RADIUS, fill);
    ui.painter().rect_stroke(
        rect,
        crate::ui::theme::CONTROL_RADIUS,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );

    // Thumbnail preview box (16:9, 72x40)
    let thumb = egui::Rect::from_min_size(rect.min + vec2(7.0, 7.0), vec2(72.0, 40.0));
    let thumb_radius = crate::ui::theme::CONTROL_RADIUS.saturating_sub(1);
    match thumb_state {
        ThumbState::PureBlack => {
            ui.painter()
                .rect_filled(thumb, thumb_radius, egui::Color32::BLACK);
        }
        ThumbState::Loaded(tex) => {
            ui.painter()
                .rect_filled(thumb, thumb_radius, egui::Color32::BLACK);
            let size = tex.size_vec2();
            let uv = if size.x > 0.0 && size.y > 0.0 {
                let scale = (thumb.width() / size.x).max(thumb.height() / size.y);
                egui::Rect::from_center_size(egui::pos2(0.5, 0.5), thumb.size() / (size * scale))
            } else {
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
            };
            ui.painter()
                .image(tex.id(), thumb, uv, egui::Color32::WHITE);
        }
        ThumbState::Loading => {
            ui.painter()
                .rect_filled(thumb, thumb_radius, crate::ui::theme::SIDEBAR);
            ui.put(
                egui::Rect::from_center_size(thumb.center(), vec2(16.0, 16.0)),
                egui::Spinner::new().size(14.0).color(MUTED),
            );
        }
        ThumbState::Failed => {
            ui.painter()
                .rect_filled(thumb, thumb_radius, crate::ui::theme::SIDEBAR);
            crate::ui::controls::paint_close(
                ui.painter(),
                egui::Rect::from_center_size(thumb.center(), vec2(14.0, 14.0)),
                crate::ui::theme::DISABLED,
            );
        }
    }
    ui.painter().rect_stroke(
        thumb,
        thumb_radius,
        Stroke::new(0.5, LINE),
        egui::StrokeKind::Inside,
    );

    // Labels truncated cleanly to stay clear of the right-side checkmark
    let text_left = thumb.right() + 10.0;
    let text_max_width = (rect.right() - text_left - if selected { 28.0 } else { 10.0 }).max(0.0);
    let title_color = if enabled || selected {
        TEXT
    } else {
        crate::ui::theme::DISABLED
    };
    let sub_color = if enabled || selected {
        MUTED
    } else {
        crate::ui::theme::DISABLED
    };
    let mut title_job = egui::text::LayoutJob::simple_singleline(
        title.to_owned(),
        FontId::proportional(COMPACT_TEXT),
        title_color,
    );
    title_job.wrap.max_width = text_max_width;
    title_job.wrap.max_rows = 1;
    title_job.wrap.break_anywhere = true;
    let title_galley = ui.painter().layout_job(title_job);
    ui.painter().galley(
        egui::pos2(text_left, rect.top() + 18.0 - title_galley.size().y / 2.0),
        title_galley,
        title_color,
    );

    let mut sub_job = egui::text::LayoutJob::simple_singleline(
        subtitle.to_owned(),
        FontId::proportional(TINY),
        sub_color,
    );
    sub_job.wrap.max_width = text_max_width;
    sub_job.wrap.max_rows = 1;
    sub_job.wrap.break_anywhere = true;
    let sub_galley = ui.painter().layout_job(sub_job);
    ui.painter().galley(
        egui::pos2(text_left, rect.top() + 36.0 - sub_galley.size().y / 2.0),
        sub_galley,
        sub_color,
    );

    if selected {
        let c = rect.right_center() - vec2(14.0, 0.0);
        ui.painter().add(egui::Shape::line(
            vec![
                c + vec2(-4.0, 0.0),
                c + vec2(-1.0, 3.0),
                c + vec2(4.5, -3.5),
            ],
            Stroke::new(1.6, ACCENT),
        ));
    }
    response
}

fn separator(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, LINE),
    );
}

use crate::ui::controls::switch_row;

const MAX_DECODED_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;

fn decode_thumbnail(bytes: &[u8]) -> Option<ColorImage> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_DECODED_IMAGE_PIXELS {
        return None;
    }
    let img = image::load_from_memory(bytes).ok()?;
    let thumb = img.thumbnail(240, 135).to_rgba8();
    let size = [thumb.width() as usize, thumb.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, thumb.as_raw()))
}

fn validate_custom_image(path: &PathBuf) -> Result<bytes::Bytes, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png") {
        return Err("仅支持 JPG / JPEG / PNG 格式图片".into());
    }
    let file = std::fs::File::open(path).map_err(|e| format!("无法读取图片文件：{e}"))?;
    if let Ok(meta) = file.metadata() {
        if meta.len() == 0 {
            return Err("图片文件为空".into());
        }
        if meta.len() > MAX_CUSTOM_SCREENSAVER_BYTES as u64 {
            return Err("自定义屏保图片大小不能超过 2 MB".into());
        }
    }
    // Bounded read avoids unbounded allocation if the file grows between metadata() and read().
    let mut bytes = Vec::new();
    file.take((MAX_CUSTOM_SCREENSAVER_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取图片失败：{e}"))?;
    if bytes.is_empty() {
        return Err("图片文件为空".into());
    }
    if bytes.len() > MAX_CUSTOM_SCREENSAVER_BYTES {
        return Err("自定义屏保图片大小不能超过 2 MB".into());
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|_| "无法识别图片格式".to_owned())?;
    if !matches!(
        reader.format(),
        Some(image::ImageFormat::Jpeg | image::ImageFormat::Png)
    ) {
        return Err("图片内容不是有效的 JPG / PNG 格式".into());
    }
    let (w, h) = reader
        .into_dimensions()
        .map_err(|_| "无法解析图片分辨率".to_owned())?;
    if u64::from(w) * u64::from(h) > MAX_DECODED_IMAGE_PIXELS {
        return Err(format!(
            "图片像素过大（当前 {w}×{h}），请使用常规分辨率图片"
        ));
    }
    if w < MIN_CUSTOM_SCREENSAVER_WIDTH || h < MIN_CUSTOM_SCREENSAVER_HEIGHT {
        return Err(format!(
            "图片分辨率过低（当前 {w}×{h}，需至少 {MIN_CUSTOM_SCREENSAVER_WIDTH}×{MIN_CUSTOM_SCREENSAVER_HEIGHT}）"
        ));
    }
    Ok(bytes::Bytes::from(bytes))
}

#[cfg(not(windows))]
fn pick_image_file_dialog(_owner_raw: Option<usize>) -> Option<PathBuf> {
    use std::process::Command;

    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--title=选择自定义隐私屏保图片",
            "--file-filter=图片文件 (*.jpg;*.jpeg;*.png) | *.jpg *.jpeg *.png *.JPG *.JPEG *.PNG",
        ])
        .output()
    {
        if out.status.success() {
            let trimmed = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getopenfilename",
            ".",
            "*.jpg *.jpeg *.png *.JPG *.JPEG *.PNG|图片文件 (*.jpg;*.jpeg;*.png)",
            "--title",
            "选择自定义隐私屏保图片",
        ])
        .output()
        && out.status.success()
    {
        let trimmed = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }

    None
}

#[cfg(windows)]
fn pick_image_file_dialog(owner_raw: Option<usize>) -> Option<PathBuf> {
    let owner = owner_raw.map(|raw| windows::Win32::Foundation::HWND(raw as *mut std::ffi::c_void));
    use windows::{
        Win32::{
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            UI::Shell::{
                Common::COMDLG_FILTERSPEC, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog,
                IFileOpenDialog, SIGDN_FILESYSPATH,
            },
        },
        core::w,
    };
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let result = (|| -> windows::core::Result<PathBuf> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            let mut opts = dialog.GetOptions()?;
            opts |= FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM;
            dialog.SetOptions(opts)?;
            let filter = [COMDLG_FILTERSPEC {
                pszName: w!("图片文件 (*.jpg;*.jpeg;*.png)"),
                pszSpec: w!("*.jpg;*.jpeg;*.png"),
            }];
            dialog.SetFileTypes(&filter)?;
            dialog.SetTitle(w!("选择自定义隐私屏保图片"))?;
            dialog.Show(owner)?;
            let item = dialog.GetResult()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = pwstr.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(pwstr.0.cast()));
            path.ok_or_else(|| {
                windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)
            })
        })();
        if com_ok {
            CoUninitialize();
        }
        result.ok()
    }
}
