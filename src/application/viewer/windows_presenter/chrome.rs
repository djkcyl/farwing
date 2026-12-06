//! Viewer caption and window geometry.
use super::screen_windows::ScreenTabBar;
use crate::application::viewer::StreamControlUi;
use crate::application::viewer::connection_tabs::{ConnectionTabState, ConnectionTabs};
use crate::application::viewer_shortcuts::Action as ViewerShortcut;
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::StreamControlHandle;
use crate::platform::graphics::window_hwnd;
use crate::ui::chrome::{
    WindowMoveState, WindowResizeState, handle_title_drag, paint_brand_logo,
    title_bar_height_pixels, update_nonmodal_window_move, update_nonmodal_window_resize,
    window_buttons,
};
use crate::ui::controls::{
    ViewerCaptionIcon as TitleIcon, viewer_caption_button as title_icon_button,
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
    pub(in crate::application::viewer) plugin_menu_open: &'a mut bool,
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
                    let (response, close_clicked) = ui
                        .push_id(("connection-tab", tab.key.as_str()), |ui| {
                            crate::ui::controls::screen_tab(
                                ui, &label, selected, pending, true, true,
                            )
                        })
                        .inner;
                    if close_clicked {
                        connections.request_close(tab.key.clone());
                    } else if response.clicked() {
                        connections.request_select(tab.key.clone());
                    }
                    response.context_menu(|ui| {
                        if crate::ui::controls::menu_row(
                            ui,
                            "在独立窗口打开",
                            "",
                            None,
                            connections.len() > 1,
                            false,
                        )
                        .clicked()
                        {
                            connections.request_detach(tab.key.clone(), None);
                            ui.close();
                        }
                    });
                    if response.drag_started()
                        && let Ok(hwnd) = window_hwnd(window)
                    {
                        unsafe {
                            windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
                        }
                    }
                    if response.drag_stopped() {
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
                    response.on_hover_text(match &tab.state {
                        ConnectionTabState::Connecting { detail }
                        | ConnectionTabState::Failed { detail } => detail.as_str(),
                        ConnectionTabState::Ready => "切换设备；拖出或右键可独立开窗",
                    });
                }
            });
        });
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
    let identity_width =
        (crate::ui::theme::WINDOW_LOGO_SIZE + ui.spacing().item_spacing.x + title_width)
            .min(crate::ui::theme::VIEWER_IDENTITY_MAX_WIDTH);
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
    let metrics_rect = egui::Rect::from_min_max(
        egui::pos2(
            (content_rect.max.x - 184.0).max(content_rect.min.x),
            rect.min.y,
        ),
        content_rect.max,
    );
    let tabs_rect =
        egui::Rect::from_min_max(content_rect.min, egui::pos2(metrics_rect.min.x, rect.max.y));
    let connection_tabs_width = if bar.connections.len() > 1 {
        (tabs_rect.width() * 0.52)
            .clamp(105.0, 230.0)
            .min(tabs_rect.width())
    } else {
        0.0
    };
    let connection_tabs_rect = egui::Rect::from_min_size(
        tabs_rect.min,
        egui::vec2(connection_tabs_width, tabs_rect.height()),
    );
    let display_tabs_rect = egui::Rect::from_min_max(
        egui::pos2(connection_tabs_rect.max.x, tabs_rect.min.y),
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
    if bar.window.fullscreen().is_some() {
        // Floating fullscreen chrome must not move/maximize the playback window.
    } else if let Some(state) = bar.move_state.as_deref_mut() {
        update_nonmodal_window_move(ui.ctx(), bar.window, &drag, state);
    } else {
        action.drag_window = handle_title_drag(bar.window, &drag);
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
    }
    if !bar.screens.tabs.is_empty() {
        let mut tabs = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(display_tabs_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        tabs.set_clip_rect(display_tabs_rect);
        bar.screens.draw(&mut tabs, bar.window, bar.stream_control);
    }
    let codec_info = if stats.video_format.contains("264") || stats.video_format.contains("265") {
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
            .truncate(),
        )
        .on_hover_text(&stats.video_format);

    let mut actions = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(actions_rect.shrink2(egui::vec2(4.0, 0.0)))
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    actions.spacing_mut().item_spacing.x = 4.0;
    // Rightmost, so it stays reachable without a keyboard; the Linux player
    // has the same button in the same place.
    let fullscreen = bar.window.fullscreen().is_some();
    action.toggle_fullscreen = title_icon_button(
        &mut actions,
        if fullscreen {
            TitleIcon::ExitFullscreen
        } else {
            TitleIcon::Fullscreen
        },
        fullscreen,
        if fullscreen { "退出全屏" } else { "全屏" },
    )
    .clicked();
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
        }
    }
    if title_icon_button(
        &mut actions,
        TitleIcon::Plugins,
        *bar.plugin_menu_open,
        "插件",
    )
    .clicked()
    {
        *bar.plugin_menu_open = !*bar.plugin_menu_open;
        if *bar.plugin_menu_open {
            bar.stream_control_ui.open = false;
        }
    }
    let annotation = bar.stream_control.annotation_snapshot();
    action.toggle_annotation = actions
        .add_enabled_ui(
            !annotation.toggling
                && (annotation.enabled
                    || annotation.supported
                    || bar.stream_control.snapshot().ready
                        && bar.stream_control.remote_upgrade().is_some()),
            |ui| title_icon_button(ui, TitleIcon::Annotation, annotation.enabled, "批注"),
        )
        .inner
        .on_disabled_hover_text("当前设备暂不支持批注，或仍在连接中")
        .clicked();
    action.one_to_one = actions
        .add_enabled_ui(
            !bar.window.is_maximized() && bar.window.fullscreen().is_none(),
            |ui| {
                title_icon_button(
                    ui,
                    TitleIcon::OneToOne,
                    false,
                    "1:1 实际像素（固定左上角，空间不足时等比缩小）",
                )
            },
        )
        .inner
        .on_disabled_hover_text("请先还原窗口")
        .clicked();
    let control = bar.stream_control.snapshot();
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
    // 剪贴板按设备记住开没开，顶栏只是让你不用钻进串流设置的高级页。
    let clip = bar.stream_control.clipboard().snapshot();
    let clip_hint = if !clip.enabled {
        "同步剪贴板：把本机剪贴板发送到远端，并把远端剪贴板取回本机".to_owned()
    } else if let Some(error) = clip.error.as_deref() {
        error.to_owned()
    } else if clip.active {
        "剪贴板同步中，点击关闭".to_owned()
    } else {
        "剪贴板同步已开启，等待通道就绪，点击关闭".to_owned()
    };
    if actions
        .add_enabled_ui(
            clip.enabled
                || (control.ready
                    && control.mouse_mode != crate::features::remote_input::MouseMode::View),
            |ui| title_icon_button(ui, TitleIcon::Clipboard, clip.enabled, &clip_hint),
        )
        .inner
        .on_disabled_hover_text("请先连接并开启键鼠控制")
        .clicked()
    {
        crate::ui::controls::clear_notice(actions.ctx(), "clipboard-request-error");
        match bar.stream_control.set_clipboard_enabled(!clip.enabled) {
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

    if actions
        .add_enabled_ui(
            mic.enabled
                || (bar.stream_control.microphone_available()
                    && control.ready
                    && control.mouse_mode != crate::features::remote_input::MouseMode::View),
            |ui| title_icon_button(ui, TitleIcon::Microphone, mic.enabled, mic_hint),
        )
        .inner
        .on_disabled_hover_text("请先连接支持麦克风的 Windows 设备并开启键鼠控制")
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
    action.toggle_mouse = actions
        .add_enabled_ui(enabled || control.ready, |ui| {
            let hint = if bar.stream_control.mouse().transport_recovering() {
                "键鼠控制正在自动恢复；点击取消".into()
            } else if bar.stream_control.mouse().waiting_for_neutral() {
                format!(
                    "等待松开全部键鼠；退出控制快捷键：{}",
                    crate::application::viewer_shortcuts::label(ViewerShortcut::ReleaseMouse)
                )
            } else if enabled {
                format!(
                    "退出控制（{}）",
                    crate::application::viewer_shortcuts::label(ViewerShortcut::ReleaseMouse)
                )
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
            title_icon_button(&mut controls, TitleIcon::Restore, false, "退出全屏").clicked();
        action.close =
            title_icon_button(&mut controls, TitleIcon::Close, false, "关闭当前串流窗口").clicked();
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
    pub(in crate::application::viewer) close: bool,
    pub(in crate::application::viewer) one_to_one: bool,
    pub(in crate::application::viewer) toggle_mouse: bool,
    pub(in crate::application::viewer) toggle_annotation: bool,
    pub(in crate::application::viewer) drag_window: bool,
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

fn bounded_video_minimum(scale: f64, maximum: PhysicalSize<u32>) -> PhysicalSize<u32> {
    let minimum = LogicalSize::new(760.0, 520.0).to_physical::<u32>(scale);
    PhysicalSize::new(
        minimum.width.min(maximum.width),
        minimum.height.min(maximum.height),
    )
}

pub(super) fn video_window_minimum(window: &Window) -> PhysicalSize<u32> {
    let maximum = monitor_work_area(window).map_or(PhysicalSize::new(u32::MAX, u32::MAX), |work| {
        client_limit(window, work)
    });
    bounded_video_minimum(window.scale_factor(), maximum)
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
    window.set_min_inner_size(Some(bounded_video_minimum(window.scale_factor(), maximum)));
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
    let minimum = bounded_video_minimum(window.scale_factor(), maximum);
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
    mut manual: Option<(&mut WindowResizeState, Option<(u32, u32)>)>,
) -> Option<ResizeDirection> {
    let ctx = ui.ctx().clone();
    let mut requested = None;
    crate::ui::chrome::resize_regions(ui, window, |response, direction| {
        if let Some((state, aspect)) = manual.as_mut() {
            update_nonmodal_window_resize(&ctx, window, response, direction, state, *aspect);
        } else if response.drag_started() {
            requested = Some(direction);
        }
    });
    requested
}
