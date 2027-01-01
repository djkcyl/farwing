//! Viewer caption and window geometry.
use super::screen_windows::ScreenTabBar;
use crate::application::viewer::connection_tabs::{ConnectionTabState, ConnectionTabs};
use crate::application::viewer::{PrivacyPanelUi, StreamControlUi};
use crate::application::viewer_shortcuts::Action as ViewerShortcut;
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::{ClipboardStatus, StreamControlHandle};
use crate::platform::graphics::window_hwnd;
use crate::ui::chrome::{
    WindowMoveState, WindowResizeState, borderless_resize_request, paint_brand_logo,
    title_bar_height_pixels, update_borderless_resize, update_nonmodal_window_move, window_buttons,
};
use crate::ui::controls::{
    ViewerCaptionIcon as TitleIcon, ViewerCaptionState as TitleIconState,
    viewer_caption_button as title_icon_button,
    viewer_caption_button_state as title_icon_button_state,
};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::window::{ResizeDirection, Window};

pub(in crate::application::viewer) struct PlayerTitleBar<'a> {
    pub(in crate::application::viewer) screens: &'a mut ScreenTabBar,
    pub(in crate::application::viewer) connections: &'a ConnectionTabs,
    pub(in crate::application::viewer) window: &'a Window,
    pub(in crate::application::viewer) title: &'a str,
    pub(in crate::application::viewer) performance: &'a PerformanceMonitor,
    pub(in crate::application::viewer) stream_control: &'a StreamControlHandle,
    pub(in crate::application::viewer) stream_control_ui: &'a mut StreamControlUi,
    pub(in crate::application::viewer) privacy_panel: &'a mut PrivacyPanelUi,
    pub(in crate::application::viewer) plugin_menu_open: &'a mut bool,
    pub(in crate::application::viewer) annotation_panel_open: bool,
    pub(in crate::application::viewer) move_state: Option<&'a mut WindowMoveState>,
}

pub(super) fn draw_connection_tabs(
    ui: &mut egui::Ui,
    window: &Window,
    connections: &ConnectionTabs,
) {
    let strip = ui.max_rect();
    egui::ScrollArea::horizontal()
        .id_salt("connection-tabs")
        .auto_shrink([false, false])
        .max_width(ui.available_width())
        .scroll_source(
            egui::scroll_area::ScrollSource::SCROLL_BAR
                | egui::scroll_area::ScrollSource::MOUSE_WHEEL,
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                for tab in connections.snapshot() {
                    let selected = connections.active_key().as_deref() == Some(tab.key.as_str());
                    let pending = matches!(tab.state, ConnectionTabState::Connecting { .. });
                    let label = match &tab.state {
                        ConnectionTabState::Connecting { .. } => format!("{} · …", tab.alias),
                        ConnectionTabState::Ready => tab.alias.clone(),
                        ConnectionTabState::Failed { .. } => format!("{} · !", tab.alias),
                    };
                    let tab_tooltip = match &tab.state {
                        ConnectionTabState::Connecting { detail }
                        | ConnectionTabState::Failed { detail } => detail.as_str(),
                        ConnectionTabState::Ready => "切换设备；拖出或右键可独立开窗",
                    };
                    let (response, close_clicked) = ui
                        .push_id(("connection-tab", tab.key.as_str()), |ui| {
                            crate::ui::controls::screen_tab(
                                ui,
                                &label,
                                tab_tooltip,
                                selected,
                                pending,
                                true,
                                Some("断开并关闭设备标签"),
                            )
                        })
                        .inner;
                    if close_clicked {
                        connections.request_close(tab.key.clone());
                    } else if response.clicked() {
                        connections.request_select(tab.key.clone());
                    }
                    response.context_menu(|ui| {
                        super::super::stream_menu::menu_style(ui);
                        ui.set_width(crate::ui::theme::CONTEXT_MENU_WIDTH);
                        let can_detach = connections.len() > 1;
                        let detach = crate::ui::controls::menu_row(
                            ui,
                            "在独立窗口打开",
                            "",
                            None,
                            can_detach,
                            false,
                        );
                        if !can_detach {
                            detach.on_hover_text("当前窗口仅剩一个设备标签");
                        } else if detach.clicked() {
                            connections.request_detach(tab.key.clone(), None);
                            ui.close();
                        }
                    });
                    if response.drag_started()
                        && let Ok(hwnd) = window_hwnd(window)
                    {
                        connections.set_dragging(Some(tab.key.clone()));
                        unsafe {
                            windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
                        }
                    }
                    if response.drag_stopped() {
                        connections.set_dragging(None);
                        let mut point = windows::Win32::Foundation::POINT::default();
                        if unsafe {
                            windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point)
                        }
                        .is_ok()
                            && let Ok(origin) = window.inner_position()
                        {
                            let ppp = ui.ctx().pixels_per_point();
                            let local = egui::pos2(
                                (point.x - origin.x) as f32 / ppp,
                                (point.y - origin.y) as f32 / ppp,
                            );
                            let caption = egui::Rect::from_min_max(
                                egui::pos2(0.0, 0.0),
                                egui::pos2(window.inner_size().width as f32 / ppp, strip.bottom()),
                            );
                            if !caption.contains(local) {
                                connections.request_detach(
                                    tab.key.clone(),
                                    Some(PhysicalPosition::new(point.x - 100, point.y - 18)),
                                );
                            }
                        }
                        let _ = unsafe {
                            windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture()
                        };
                    }
                }
            });
        });
    if connections.release_stale_drag(ui.ctx().input(|input| input.pointer.primary_down())) {
        let _ = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture() };
    }
}

pub(in crate::application::viewer) fn player_title_bar(
    ui: &mut egui::Ui,
    mut bar: PlayerTitleBar<'_>,
) -> PlayerChromeAction {
    ui.set_min_height(crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT);
    let mut action = PlayerChromeAction::default();
    let stats = bar.performance.snapshot();
    let rect = egui::Rect::from_min_size(
        ui.available_rect_before_wrap().min,
        egui::vec2(
            ui.available_width(),
            crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT,
        ),
    );
    const VIEW_ACTIONS_WIDTH: f32 = crate::ui::theme::VIEWER_ACTIONS_WIDTH;
    let title = bar.title.trim_start_matches(crate::VIEWER_TITLE_PREFIX);
    let title_width = if bar.screens.device_switch.is_some() {
        crate::ui::controls::viewer_device_button_width(ui, title)
    } else {
        ui.painter()
            .layout_no_wrap(
                title.into(),
                egui::FontId::proportional(crate::ui::theme::BODY),
                crate::ui::theme::TEXT,
            )
            .size()
            .x
    };
    let has_connection_tabs = bar.connections.len() > 1;
    let has_display_tabs = !bar.screens.tabs.is_empty();
    let has_tabs = has_connection_tabs || has_display_tabs;
    let identity_max = if has_tabs && rect.width() < 960.0 {
        140.0
    } else {
        crate::ui::theme::VIEWER_IDENTITY_MAX_WIDTH
    };
    let identity_width =
        (crate::ui::theme::WINDOW_LOGO_SIZE + ui.spacing().item_spacing.x + title_width)
            .min(identity_max);
    let controls_rect = egui::Rect::from_min_max(
        egui::pos2(
            rect.max.x - crate::ui::theme::WINDOW_CONTROLS_WIDTH,
            rect.min.y,
        ),
        rect.max,
    );
    let actions_rect = egui::Rect::from_min_max(
        egui::pos2(controls_rect.min.x - VIEW_ACTIONS_WIDTH, rect.min.y),
        egui::pos2(controls_rect.min.x, rect.max.y),
    );
    let identity_rect = egui::Rect::from_min_size(
        rect.min,
        egui::vec2(
            identity_width.min((actions_rect.min.x - rect.min.x).max(0.0)),
            rect.height(),
        ),
    );
    let content_rect = egui::Rect::from_min_max(
        egui::pos2(
            identity_rect.max.x + crate::ui::theme::VIEWER_IDENTITY_GAP,
            rect.min.y,
        ),
        egui::pos2(actions_rect.min.x, rect.max.y),
    );
    let min_tabs_width = if has_connection_tabs && has_display_tabs {
        232.0
    } else if has_tabs {
        136.0
    } else {
        0.0
    };
    let available_for_metrics = (content_rect.width() - min_tabs_width).max(0.0);
    let metrics_width = if available_for_metrics >= 110.0 {
        available_for_metrics.min(184.0)
    } else {
        0.0
    };
    let metrics_rect = egui::Rect::from_min_max(
        egui::pos2(content_rect.max.x - metrics_width, rect.min.y),
        content_rect.max,
    );
    let tabs_rect =
        egui::Rect::from_min_max(content_rect.min, egui::pos2(metrics_rect.min.x, rect.max.y));
    let tab_group_gap = if has_connection_tabs && has_display_tabs && tabs_rect.width() > 24.0 {
        12.0
    } else {
        0.0
    };
    let connection_tabs_width = if has_connection_tabs {
        ((tabs_rect.width() - tab_group_gap).max(0.0) * 0.52)
            .clamp(105.0, 230.0)
            .min((tabs_rect.width() - tab_group_gap).max(0.0))
    } else {
        0.0
    };
    let connection_tabs_rect = egui::Rect::from_min_size(
        tabs_rect.min,
        egui::vec2(connection_tabs_width, tabs_rect.height()),
    );
    let display_tabs_rect = egui::Rect::from_min_max(
        egui::pos2(connection_tabs_rect.max.x + tab_group_gap, tabs_rect.min.y),
        tabs_rect.max,
    );

    // Register the caption background before the tabs. Actual tab buttons
    // take priority for detach gestures; unused tab space and stream metrics
    // remain part of the draggable caption. Keep action buttons outside it.
    let drag = ui.interact(
        egui::Rect::from_min_max(
            egui::pos2(
                if bar.screens.device_switch.is_some() {
                    identity_rect.max.x
                } else {
                    rect.min.x
                },
                rect.min.y,
            ),
            metrics_rect.max,
        ),
        ui.id().with("player-title-drag"),
        egui::Sense::click_and_drag(),
    );
    if bar.window.fullscreen().is_none()
        && let Some(state) = bar.move_state.as_deref_mut()
    {
        update_nonmodal_window_move(ui.ctx(), bar.window, &drag, state);
    }

    let mut identity = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(identity_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    identity.set_clip_rect(identity_rect);
    paint_brand_logo(&mut identity);
    if let Some(switcher) = &bar.screens.device_switch {
        let response = crate::ui::controls::viewer_device_button(
            &mut identity,
            bar.title.trim_start_matches(crate::VIEWER_TITLE_PREFIX),
        );
        switcher.menu(&response, bar.window.id());
    } else {
        identity.add(
            egui::Label::new(
                egui::RichText::new(bar.title.trim_start_matches(crate::VIEWER_TITLE_PREFIX))
                    .size(crate::ui::theme::BODY)
                    .strong()
                    .color(crate::ui::theme::TEXT),
            )
            .truncate(),
        );
    }

    crate::ui::controls::viewer_caption_separator(
        ui,
        egui::pos2(
            identity_rect.right() + crate::ui::theme::VIEWER_IDENTITY_GAP / 2.0,
            rect.center().y,
        ),
    );

    if connection_tabs_width > 0.0 {
        let mut tabs_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(connection_tabs_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        tabs_ui.set_clip_rect(connection_tabs_rect);
        draw_connection_tabs(&mut tabs_ui, bar.window, bar.connections);
    } else if bar.connections.release_stale_drag(false) {
        let _ = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture() };
    }
    if tab_group_gap > 0.0 {
        crate::ui::controls::viewer_caption_separator(
            ui,
            egui::pos2(
                connection_tabs_rect.max.x + tab_group_gap / 2.0,
                rect.center().y,
            ),
        );
    }
    if !bar.screens.tabs.is_empty() {
        let mut tabs = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(display_tabs_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        tabs.set_clip_rect(display_tabs_rect);
        bar.screens.draw(&mut tabs, bar.window, bar.stream_control);
    } else {
        bar.screens.cancel_drag();
    }
    if metrics_rect.width() > 0.0 {
        let codec_info = if stats.video_format.contains("264") || stats.video_format.contains("265")
        {
            &stats.video_format
        } else {
            &stats.video_codec
        };
        let codec = if codec_info.contains("AV1") {
            "AV1"
        } else if codec_info.contains("265") || codec_info.contains("HEVC") {
            "H.265"
        } else if codec_info.contains("264") || codec_info.contains("AVC") {
            "H.264"
        } else {
            "—"
        };
        let parameters = stats.decoded_resolution.map_or_else(
            || "等待画面".to_owned(),
            |(width, height)| {
                format!(
                    "{width}×{height} · {:.0} FPS · {codec}",
                    stats.actual_fps.max(1.0)
                )
            },
        );
        let mut metrics = ui.new_child(egui::UiBuilder::new().max_rect(metrics_rect).layout(
            egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
        ));
        metrics.set_clip_rect(metrics_rect);
        metrics
            .add(
                egui::Label::new(
                    egui::RichText::new(parameters)
                        .size(crate::ui::theme::TINY)
                        .color(crate::ui::theme::MUTED),
                )
                .truncate()
                .show_tooltip_when_elided(false),
            )
            .on_hover_text(&stats.video_format);
    }

    let mut actions = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(actions_rect.shrink2(egui::vec2(4.0, 0.0)))
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    actions.spacing_mut().item_spacing.x = 4.0;
    let quality_button = title_icon_button(
        &mut actions,
        TitleIcon::Quality,
        bar.stream_control_ui.open,
        "画质与串流设置",
    );
    if quality_button.clicked() {
        bar.stream_control_ui.open = !bar.stream_control_ui.open;
        if bar.stream_control_ui.open {
            *bar.plugin_menu_open = false;
            bar.privacy_panel.open = false;
        }
    }
    let control = bar.stream_control.snapshot();
    let privacy_active = control.privacy.mode.is_active();
    let privacy_visual = if bar.privacy_panel.open {
        TitleIconState::Active
    } else if control.privacy.error.is_some() {
        TitleIconState::Standby { warning: true }
    } else if privacy_active {
        TitleIconState::Active
    } else if control.privacy.pending.is_some()
        || control.remote_mute_system
        || control.remote_auto_lock
    {
        TitleIconState::Standby { warning: false }
    } else {
        TitleIconState::Off
    };
    let privacy_hint = if let Some(pending) = control.privacy.pending {
        format!("隐私与安全：正在切换到{}…", pending.label())
    } else if let Some(error) = control.privacy.error.as_deref() {
        if privacy_active {
            format!(
                "隐私与安全：已开启{} · {error}（点击管理）",
                control.privacy.mode.label()
            )
        } else {
            format!("隐私与安全：{error}（点击管理）")
        }
    } else if privacy_active {
        format!(
            "隐私与安全：已开启{}（点击管理）",
            control.privacy.mode.label()
        )
    } else if control.remote_mute_system && control.remote_auto_lock {
        "隐私与安全：被控端已静音 · 断开自动锁屏（点击管理）".to_owned()
    } else if control.remote_mute_system {
        "隐私与安全：被控端已静音（点击管理）".to_owned()
    } else if control.remote_auto_lock {
        "隐私与安全：已开启断开自动锁屏（点击管理）".to_owned()
    } else {
        "隐私屏、屏保、被控端静音与自动锁屏".to_owned()
    };
    if title_icon_button_state(
        &mut actions,
        TitleIcon::Privacy,
        privacy_visual,
        &privacy_hint,
    )
    .clicked()
    {
        bar.privacy_panel.open = !bar.privacy_panel.open;
        if bar.privacy_panel.open {
            bar.stream_control_ui.open = false;
            *bar.plugin_menu_open = false;
        }
    }
    if title_icon_button(
        &mut actions,
        TitleIcon::Plugins,
        *bar.plugin_menu_open,
        "节点图插件",
    )
    .clicked()
    {
        *bar.plugin_menu_open = !*bar.plugin_menu_open;
        if *bar.plugin_menu_open {
            bar.stream_control_ui.open = false;
            bar.privacy_panel.open = false;
        }
    }
    let annotation = bar.stream_control.annotation_snapshot();
    let annotation_blocking = annotation.enabled || annotation.toggling;
    let annotation_hint = if annotation.toggling {
        "正在切换批注状态…"
    } else if !annotation.enabled && annotation.uncertain {
        "批注状态未确认：点击展开工具栏以结束并重置批注"
    } else if annotation.enabled && bar.annotation_panel_open {
        "批注中：点击隐藏工具栏（结束批注请点工具栏结束按钮）"
    } else if annotation.enabled {
        "批注中：点击展开工具栏"
    } else {
        "开启批注（将暂停键鼠控制）"
    };
    let annotation_disabled_hint = if annotation.toggling {
        "正在切换批注状态…"
    } else if !control.ready {
        "正在等待连接就绪"
    } else {
        "当前设备暂不支持批注"
    };
    action.toggle_annotation = actions
        .add_enabled_ui(
            !annotation.toggling
                && (annotation.enabled
                    || annotation.uncertain
                    || annotation.supported
                    || control.ready && bar.stream_control.remote_upgrade().is_some()),
            |ui| {
                title_icon_button(
                    ui,
                    TitleIcon::Annotation,
                    annotation.enabled,
                    annotation_hint,
                )
            },
        )
        .inner
        .on_disabled_hover_text(annotation_disabled_hint)
        .clicked();
    let is_fullscreen = bar.window.fullscreen().is_some();
    let fullscreen_key = crate::application::viewer_shortcuts::label(ViewerShortcut::Fullscreen);
    let fullscreen_hint = if is_fullscreen {
        if fullscreen_key != "未绑定" {
            format!("退出全屏（{fullscreen_key}）")
        } else {
            "退出全屏".to_owned()
        }
    } else if fullscreen_key != "未绑定" {
        format!("切换全屏（{fullscreen_key}）")
    } else {
        "切换全屏".to_owned()
    };
    action.toggle_fullscreen = title_icon_button(
        &mut actions,
        if is_fullscreen {
            TitleIcon::ExitFullscreen
        } else {
            TitleIcon::Fullscreen
        },
        is_fullscreen,
        &fullscreen_hint,
    )
    .clicked();
    let one_to_one_enabled =
        !bar.window.is_maximized() && !is_fullscreen && stats.decoded_resolution.is_some();
    let one_to_one_disabled_hint = if is_fullscreen {
        "请先退出全屏"
    } else if bar.window.is_maximized() {
        "请先还原窗口"
    } else {
        "正在等待视频画面"
    };
    action.one_to_one = actions
        .add_enabled_ui(one_to_one_enabled, |ui| {
            title_icon_button(
                ui,
                TitleIcon::OneToOne,
                false,
                "1:1 实际像素（固定左上角，空间不足时等比缩小）",
            )
        })
        .inner
        .on_disabled_hover_text(one_to_one_disabled_hint)
        .clicked();
    let mic = bar.stream_control.microphone().snapshot();
    let mic_hint = if mic.pending {
        "麦克风：等待远端确认"
    } else if let Some(error) = mic.error.as_deref() {
        error
    } else if mic.capturing {
        "正在将麦克风发送到远端，点击关闭"
    } else if mic.enabled {
        "麦克风已开启，等待远端应用使用，点击关闭"
    } else {
        "将所选麦克风发送到远端（设备可在高级设置中切换）"
    };

    // 动作区是从右往左排的，先加的落在右边，所以这里的代码顺序和屏幕上的左右
    // 顺序相反：剪贴板写在麦克风前头，显示出来才在麦克风右边。
    // 剪贴板按设备记住偏好，随时可切换；同步仅在开启键鼠控制且通道/对端就绪时生效。
    let clip_status = bar.stream_control.clipboard_status();
    let clip_enabled = !matches!(clip_status, ClipboardStatus::Disabled { .. });
    let (clip_visual, clip_hint) = match &clip_status {
        ClipboardStatus::Disabled {
            control_active: true,
        } => (
            TitleIconState::Off,
            "剪贴板同步已关闭；点击开启，把本机剪贴板发送到远端并取回远端剪贴板".to_owned(),
        ),
        ClipboardStatus::Disabled {
            control_active: false,
        } => (
            TitleIconState::Off,
            "剪贴板同步已关闭；点击开启（开启键鼠控制后生效）".to_owned(),
        ),
        ClipboardStatus::Active => (TitleIconState::Active, "剪贴板同步中，点击关闭".to_owned()),
        ClipboardStatus::WaitingForControl => (
            TitleIconState::Standby { warning: false },
            "剪贴板同步已开启，开启键鼠控制后生效，点击关闭".to_owned(),
        ),
        ClipboardStatus::PausedByAnnotation => (
            TitleIconState::Standby { warning: false },
            "剪贴板同步已开启，批注期间已暂停（关闭批注并恢复键鼠控制后生效），点击关闭".to_owned(),
        ),
        ClipboardStatus::RemoteUnsupported => (
            TitleIconState::Standby { warning: true },
            "剪贴板同步已开启，但远端未开启或不支持剪贴板同步，点击关闭".to_owned(),
        ),
        ClipboardStatus::WaitingForChannel => (
            TitleIconState::Standby { warning: false },
            "剪贴板同步已开启，等待通道就绪，点击关闭".to_owned(),
        ),
        ClipboardStatus::Error { active, message } => (
            TitleIconState::Standby { warning: true },
            if *active {
                format!("剪贴板同步异常：{message}（点击关闭）")
            } else {
                format!("剪贴板同步失败：{message}（点击关闭）")
            },
        ),
    };
    if title_icon_button_state(&mut actions, TitleIcon::Clipboard, clip_visual, &clip_hint)
        .clicked()
    {
        crate::ui::controls::clear_notice(actions.ctx(), "clipboard-request-error");
        match bar.stream_control.set_clipboard_enabled(!clip_enabled) {
            Ok(()) => crate::ui::controls::clear_notice(actions.ctx(), "clipboard-error"),
            Err(error) => crate::ui::controls::notice(
                actions.ctx(),
                "clipboard-request-error",
                "剪贴板同步",
                crate::ui::controls::DialogIcon::Error,
                error.to_string(),
            ),
        }
    }

    let mic_available = bar.stream_control.microphone_available();
    let mic_visual = if !mic.enabled {
        TitleIconState::Off
    } else if mic.error.is_some() {
        TitleIconState::Standby { warning: true }
    } else if mic.capturing {
        TitleIconState::Active
    } else {
        TitleIconState::Standby { warning: false }
    };
    let mic_disabled_hint = if !control.ready {
        "正在等待连接就绪"
    } else if !mic_available {
        "当前设备不支持或未协商麦克风"
    } else if annotation_blocking {
        "批注期间已暂停键鼠控制，请先结束批注"
    } else {
        "请先开启键鼠控制"
    };
    if actions
        .add_enabled_ui(
            mic.enabled
                || (mic_available
                    && control.ready
                    && control.mouse_mode != crate::features::remote_input::MouseMode::View),
            |ui| title_icon_button_state(ui, TitleIcon::Microphone, mic_visual, mic_hint),
        )
        .inner
        .on_disabled_hover_text(mic_disabled_hint)
        .clicked()
    {
        crate::ui::controls::clear_notice(actions.ctx(), "microphone-request-error");
        match bar.stream_control.set_microphone_enabled(!mic.enabled) {
            // Reset after acceptance so an identical rejection arriving before
            // the next frame is shown again. A local rejection must not re-arm
            // an old asynchronous error that is still in the microphone state.
            Ok(()) => crate::ui::controls::clear_notice(actions.ctx(), "microphone-error"),
            Err(error) => crate::ui::controls::notice(
                actions.ctx(),
                "microphone-request-error",
                "麦克风",
                crate::ui::controls::DialogIcon::Error,
                error.to_string(),
            ),
        }
    }
    let enabled = control.mouse_mode != crate::features::remote_input::MouseMode::View
        || control.mouse_pending;
    let mouse_disabled_hint = if annotation_blocking {
        "批注期间已暂停键鼠控制，请先结束批注"
    } else {
        "正在等待连接就绪"
    };
    action.toggle_mouse = actions
        .add_enabled_ui(enabled || (control.ready && !annotation_blocking), |ui| {
            let release_key =
                crate::application::viewer_shortcuts::label(ViewerShortcut::ReleaseMouse);
            let hint = if bar.stream_control.mouse().transport_recovering() {
                "键鼠控制正在自动恢复；点击取消".into()
            } else if bar.stream_control.mouse().waiting_for_neutral() {
                if release_key != "未绑定" {
                    format!("等待松开全部键鼠；退出控制快捷键：{release_key}")
                } else {
                    "等待松开全部键鼠".into()
                }
            } else if enabled {
                if release_key != "未绑定" {
                    format!("退出控制（{release_key}）")
                } else {
                    "退出控制".into()
                }
            } else {
                if bar.stream_control.mouse().keyboard_supported() {
                    "开启键鼠控制".into()
                } else {
                    "开启鼠标控制（此平台暂未适配键盘）".into()
                }
            };

            title_icon_button(ui, TitleIcon::Mouse, enabled, &hint)
        })
        .inner
        .on_disabled_hover_text(mouse_disabled_hint)
        .clicked();

    let mut controls = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(controls_rect.shrink2(egui::vec2(4.0, 0.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    controls.spacing_mut().item_spacing.x = 4.0;
    if bar.window.fullscreen().is_some() {
        if title_icon_button(&mut controls, TitleIcon::Minimize, false, "最小化").clicked() {
            bar.window.set_minimized(true);
        }
        action.exit_fullscreen =
            title_icon_button(&mut controls, TitleIcon::Restore, false, &fullscreen_hint).clicked();
        action.close = title_icon_button(&mut controls, TitleIcon::Close, false, "关闭").clicked();
    } else {
        action.close = window_buttons(&mut controls, bar.window);
    }
    ui.painter().line_segment(
        [
            egui::pos2(controls_rect.min.x, rect.min.y + 8.0),
            egui::pos2(controls_rect.min.x, rect.max.y - 8.0),
        ],
        egui::Stroke::new(1.0, crate::ui::theme::LINE),
    );
    ui.advance_cursor_after_rect(rect);
    action
}

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::application::viewer) struct PlayerChromeAction {
    pub(in crate::application::viewer) exit_fullscreen: bool,
    pub(in crate::application::viewer) toggle_fullscreen: bool,
    pub(in crate::application::viewer) toggle_clean_window: bool,
    pub(in crate::application::viewer) open_stream_settings: bool,
    pub(in crate::application::viewer) close: bool,
    pub(in crate::application::viewer) one_to_one: bool,
    pub(in crate::application::viewer) toggle_mouse: bool,
    pub(in crate::application::viewer) toggle_annotation: bool,
}

pub(super) fn show_clean_toolbar(
    ui: &mut egui::Ui,
    inner_width: f32,
    bar: PlayerTitleBar<'_>,
) -> PlayerChromeAction {
    use crate::application::viewer::fullscreen_chrome::{COMPACT_BAR_THRESHOLD, clean_exit_button};
    if inner_width < COMPACT_BAR_THRESHOLD {
        let mut action = PlayerChromeAction::default();
        ui.set_min_height(crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT);
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if clean_exit_button(ui) {
                action.toggle_clean_window = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                action.close = title_icon_button(ui, TitleIcon::Close, false, "关闭").clicked();
                let is_fullscreen = bar.window.fullscreen().is_some();
                if is_fullscreen {
                    action.exit_fullscreen =
                        title_icon_button(ui, TitleIcon::Restore, false, "退出全屏").clicked();
                } else {
                    if title_icon_button(ui, TitleIcon::Minimize, false, "最小化").clicked() {
                        bar.window.set_minimized(true);
                    }
                    action.toggle_fullscreen =
                        title_icon_button(ui, TitleIcon::Fullscreen, false, "切换全屏").clicked();
                }
                if title_icon_button(
                    ui,
                    TitleIcon::Quality,
                    bar.stream_control_ui.open,
                    "画质与串流设置",
                )
                .clicked()
                {
                    bar.stream_control_ui.open = !bar.stream_control_ui.open;
                    if bar.stream_control_ui.open {
                        *bar.plugin_menu_open = false;
                        bar.privacy_panel.open = false;
                    }
                }
                let one_to_one_ok = !bar.window.is_maximized()
                    && !is_fullscreen
                    && bar.performance.snapshot().decoded_resolution.is_some();
                action.one_to_one = ui
                    .add_enabled_ui(one_to_one_ok, |ui| {
                        title_icon_button(ui, TitleIcon::OneToOne, false, "1:1 实际像素")
                    })
                    .inner
                    .clicked();
            });
        });
        return action;
    }

    let mut action = PlayerChromeAction::default();
    let mut exit_clicked = false;
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if clean_exit_button(ui) {
            exit_clicked = true;
        }
        let remaining = ui.available_width().max(200.0);
        ui.allocate_ui_with_layout(
            egui::vec2(remaining, crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                action = player_title_bar(ui, bar);
            },
        );
    });
    action.toggle_clean_window |= exit_clicked;
    action
}

pub(in crate::application::viewer) fn monitor_work_area(window: &Window) -> Option<RECT> {
    let hwnd = window_hwnd(window).ok()?;
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if monitor.0.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

fn work_area_size(work: RECT) -> PhysicalSize<u32> {
    PhysicalSize::new(
        (i64::from(work.right) - i64::from(work.left)).max(1) as u32,
        (i64::from(work.bottom) - i64::from(work.top)).max(1) as u32,
    )
}

fn client_limit(window: &Window, work: RECT) -> PhysicalSize<u32> {
    let outer = window.outer_size();
    let inner = window.inner_size();
    let available = work_area_size(work);
    PhysicalSize::new(
        available
            .width
            .saturating_sub(outer.width.saturating_sub(inner.width))
            .max(1),
        available
            .height
            .saturating_sub(outer.height.saturating_sub(inner.height))
            .max(1),
    )
}

fn bounded_video_minimum(
    scale: f64,
    maximum: PhysicalSize<u32>,
    chromeless: bool,
) -> PhysicalSize<u32> {
    let minimum = if chromeless {
        LogicalSize::new(240.0, 135.0)
    } else {
        LogicalSize::new(760.0, 520.0)
    }
    .to_physical::<u32>(scale);
    PhysicalSize::new(
        minimum.width.min(maximum.width),
        minimum.height.min(maximum.height),
    )
}

pub(super) fn video_window_minimum(window: &Window) -> PhysicalSize<u32> {
    let maximum = monitor_work_area(window).map_or(PhysicalSize::new(u32::MAX, u32::MAX), |work| {
        client_limit(window, work)
    });
    bounded_video_minimum(
        window.scale_factor(),
        maximum,
        crate::ui::chrome::is_window_chromeless(window),
    )
}

fn contained_position(
    work: RECT,
    size: PhysicalSize<u32>,
    center: (i64, i64),
) -> PhysicalPosition<i32> {
    // The center is doubled to retain half-pixel centers while resizing. Work
    // areas may start at negative coordinates or below a top/left taskbar.
    let x = (center.0 - i64::from(size.width)) / 2;
    let y = (center.1 - i64::from(size.height)) / 2;
    PhysicalPosition::new(
        x.clamp(
            i64::from(work.left),
            (i64::from(work.right) - i64::from(size.width)).max(i64::from(work.left)),
        ) as i32,
        y.clamp(
            i64::from(work.top),
            (i64::from(work.bottom) - i64::from(size.height)).max(i64::from(work.top)),
        ) as i32,
    )
}

pub(super) fn fit_window_in_work_area(window: &Window, centered: bool) {
    if window.is_maximized() || window.fullscreen().is_some() {
        return;
    }
    let Some(work) = monitor_work_area(window) else {
        return;
    };
    let outer = window.outer_size();
    let center = if centered {
        (
            i64::from(work.left) + i64::from(work.right),
            i64::from(work.top) + i64::from(work.bottom),
        )
    } else if let Ok(origin) = window.outer_position() {
        (
            2 * i64::from(origin.x) + i64::from(outer.width),
            2 * i64::from(origin.y) + i64::from(outer.height),
        )
    } else {
        return;
    };
    let maximum = client_limit(window, work);
    window.set_min_inner_size(Some(bounded_video_minimum(
        window.scale_factor(),
        maximum,
        crate::ui::chrome::is_window_chromeless(window),
    )));
    let size = window.inner_size();
    let target = PhysicalSize::new(
        size.width.min(maximum.width),
        size.height.min(maximum.height),
    );
    if target != size {
        let _ = window.request_inner_size(target);
    }
    window.set_outer_position(contained_position(work, window.outer_size(), center));
}

pub(super) fn contain_window_position(window: &Window) {
    if let Some(work) = monitor_work_area(window)
        && let Ok(origin) = window.outer_position()
    {
        let size = window.outer_size();
        let center = (
            2 * i64::from(origin.x) + i64::from(size.width),
            2 * i64::from(origin.y) + i64::from(size.height),
        );
        window.set_outer_position(contained_position(work, size, center));
    }
}

pub(in crate::application::viewer) fn constrain_window_aspect(
    window: &Window,
    size: PhysicalSize<u32>,
    video_size: Option<(u32, u32)>,
    last_window_size: &mut PhysicalSize<u32>,
    pending_aspect_size: &mut Option<PhysicalSize<u32>>,
) {
    // Programmatic size changes can leave older WM_SIZE events queued. They
    // must not undo a later size that has already been fitted to the work area.
    if size != window.inner_size() {
        return;
    }
    if size.width == 0 || size.height == 0 || window.is_maximized() || window.fullscreen().is_some()
    {
        *last_window_size = size;
        return;
    }
    if *pending_aspect_size == Some(size) {
        *pending_aspect_size = None;
        *last_window_size = size;
        return;
    }
    if *last_window_size == size {
        return;
    }
    let Some((video_width, video_height)) = video_size else {
        *last_window_size = size;
        return;
    };
    let title_height = title_bar_height_pixels(window);
    let width_changed = size.width.abs_diff(last_window_size.width);
    let height_changed = size.height.abs_diff(last_window_size.height);
    let desired = if width_changed >= height_changed {
        PhysicalSize::new(
            size.width,
            ((u64::from(size.width) * u64::from(video_height) + u64::from(video_width) / 2)
                / u64::from(video_width)) as u32
                + title_height,
        )
    } else {
        let content_height = size.height.saturating_sub(title_height).max(1);
        PhysicalSize::new(
            ((u64::from(content_height) * u64::from(video_width) + u64::from(video_height) / 2)
                / u64::from(video_height)) as u32,
            size.height,
        )
    };
    *last_window_size = size;
    if desired.width.abs_diff(size.width) > 1 || desired.height.abs_diff(size.height) > 1 {
        *pending_aspect_size = Some(desired);
        let _ = window.request_inner_size(desired);
    }
}

pub(in crate::application::viewer) fn fit_window_to_aspect(
    window: &Window,
    (video_width, video_height): (u32, u32),
    pending_aspect_size: &mut Option<PhysicalSize<u32>>,
) {
    if window.is_maximized() || window.fullscreen().is_some() {
        return;
    }
    let current = window.inner_size();
    let title_height = title_bar_height_pixels(window);
    let Some(work) = monitor_work_area(window) else {
        return;
    };
    let Ok(origin) = window.outer_position() else {
        return;
    };
    let outer = window.outer_size();
    let center = (
        2 * i64::from(origin.x) + i64::from(outer.width),
        2 * i64::from(origin.y) + i64::from(outer.height),
    );
    let maximum = client_limit(window, work);
    let minimum = bounded_video_minimum(
        window.scale_factor(),
        maximum,
        crate::ui::chrome::is_window_chromeless(window),
    );
    let scale = (f64::from(current.width.min(maximum.width)) / f64::from(video_width.max(1))).min(
        f64::from(maximum.height.saturating_sub(title_height).max(1))
            / f64::from(video_height.max(1)),
    );
    // When the UI minimum is wider/taller than the fitted video, keep the UI
    // usable and let the presenter letterbox instead of growing off-screen.
    let desired = PhysicalSize::new(
        ((f64::from(video_width) * scale).round() as u32).clamp(minimum.width, maximum.width),
        ((f64::from(video_height) * scale).round() as u32)
            .saturating_add(title_height)
            .clamp(minimum.height, maximum.height),
    );
    window.set_min_inner_size(Some(minimum));
    *pending_aspect_size = Some(desired);
    if desired != window.inner_size() {
        let _ = window.request_inner_size(desired);
    }
    window.set_outer_position(contained_position(work, window.outer_size(), center));
}

pub(in crate::application::viewer) fn resize_window_one_to_one(
    window: &Window,
    (video_width, video_height): (u32, u32),
    pending_aspect_size: &mut Option<PhysicalSize<u32>>,
) {
    let title_height = title_bar_height_pixels(window);
    let size = window.inner_size();
    let (max_width, max_height) = match (monitor_work_area(window), window.outer_position()) {
        (Some(work), Ok(origin)) => {
            let outer = window.outer_size();
            // Only grow to the right/bottom from the existing outer origin.
            // Reserve non-client pixels as well; never move the window to fit.
            (
                (work.right.saturating_sub(origin.x).max(1) as u32)
                    .saturating_sub(outer.width.saturating_sub(size.width))
                    .max(1),
                (work.bottom.saturating_sub(origin.y).max(1) as u32)
                    .saturating_sub(outer.height.saturating_sub(size.height))
                    .max(1),
            )
        }
        _ => (size.width.max(1), size.height.max(1)),
    };
    let max_content_height = max_height.saturating_sub(title_height).max(1);
    let scale = 1.0_f64
        .min(max_width as f64 / video_width.max(1) as f64)
        .min(max_content_height as f64 / video_height.max(1) as f64);
    let target = PhysicalSize::new(
        (video_width as f64 * scale).round().max(1.0) as u32,
        (video_height as f64 * scale).round().max(1.0) as u32 + title_height,
    );
    *pending_aspect_size = Some(target);
    let _ = window.request_inner_size(target);
}

pub(in crate::application::viewer) fn borderless_resize(
    ui: &mut egui::Ui,
    window: &Window,
    manual: Option<(&mut WindowResizeState, Option<(u32, u32)>)>,
) -> Option<ResizeDirection> {
    if let Some((state, aspect)) = manual {
        let _ = update_borderless_resize(ui, window, state, aspect);
        None
    } else {
        borderless_resize_request(ui, window)
    }
}
