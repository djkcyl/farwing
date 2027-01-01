//! Shared borderless window chrome and native fallback background.
use super::controls::{ViewerCaptionIcon as TitleIcon, viewer_caption_button as title_icon_button};
#[cfg(windows)]
use super::gfx::window_hwnd;
use winit::window::{ResizeDirection, Window};

#[cfg(windows)]
#[path = "chrome_native_windows.rs"]
mod native;
#[cfg(not(windows))]
#[path = "chrome_native_linux.rs"]
mod native;

pub(crate) use native::{
    WindowMoveState, WindowResizeState, cancel_pointer_operation, configure_dwm_window,
    finish_pointer_handoff, is_window_chromeless, set_fullscreen, set_window_chromeless,
    update_borderless_resize, update_nonmodal_window_move,
};
// Windows positions borderless windows itself and keeps them below the work
// area's top; X11 and Wayland window managers do that on their own.
#[cfg(not(windows))]
pub(crate) use native::begin_borderless_resize;
#[cfg(windows)]
pub(crate) use native::constrain_drag_position;

pub(crate) struct TitleBarAlert {
    pub source: String,
    pub duration: String,
}

fn title_bar_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(crate::ui::theme::SIDEBAR)
        .inner_margin(crate::ui::theme::WINDOW_TITLE_MARGIN)
        .stroke(egui::Stroke::new(
            crate::ui::theme::WINDOW_TITLE_STROKE,
            crate::ui::theme::LINE,
        ))
}

pub(crate) fn title_bar_height() -> f32 {
    crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT + title_bar_frame().total_margin().sum().y
}

pub(crate) fn title_bar_panel<R>(
    ui: &mut egui::Ui,
    id: &'static str,
    height: f32,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    title_bar_panel_alert(ui, id, height, false, contents)
}

pub(crate) fn title_bar_panel_alert<R>(
    ui: &mut egui::Ui,
    id: &'static str,
    height: f32,
    alert: bool,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let clip = ui.clip_rect();
    let bottom = ui.available_rect_before_wrap().top() + height;
    // The native video child starts exactly at this boundary. Frame-edge
    // antialiasing must not escape into its first row at fractional DPI.
    ui.set_clip_rect(clip.intersect(egui::Rect::from_min_max(
        clip.min,
        egui::pos2(clip.right(), bottom),
    )));
    let result = egui::Panel::top(id)
        .frame(if alert {
            title_bar_frame()
                .fill(crate::ui::theme::CONTROLLED_TITLE_BG)
                .stroke(egui::Stroke::new(
                    crate::ui::theme::WINDOW_TITLE_STROKE,
                    crate::ui::theme::CONTROLLED_TITLE_LINE,
                ))
        } else {
            title_bar_frame()
        })
        .exact_size(height)
        .show(ui, contents);
    ui.set_clip_rect(clip);
    result
}

pub(crate) fn window_title_bar(
    ui: &mut egui::Ui,
    window: &Window,
    alias: &str,
    move_state: Option<&mut WindowMoveState>,
    tooltips: bool,
) -> bool {
    window_title_bar_alert(ui, window, alias, move_state, tooltips, None)
}

/// 同 [`window_title_bar`]，只是标题那一格让调用方自己画。
///
/// 播放器窗口要在这儿放设备切换菜单（Windows 的 caption 也是这么做的），而设备列表
/// 只有它自己知道。除了这一格，拖动、品牌图标、窗口按钮都照旧。
///
/// 目前只有 Linux 的播放器用它：Windows 播放器整条 caption 都是自己画的
/// （`windows_presenter/chrome.rs`），不经过 [`window_title_bar`]。
#[cfg_attr(windows, allow(dead_code, reason = "Windows 播放器自己画 caption"))]
pub(crate) fn window_title_bar_with_identity(
    ui: &mut egui::Ui,
    window: &Window,
    alias: &str,
    move_state: Option<&mut WindowMoveState>,
    tooltips: bool,
    identity: &mut dyn FnMut(&mut egui::Ui),
) -> bool {
    window_title_bar_impl(
        ui,
        window,
        alias,
        move_state,
        tooltips,
        None,
        Some(identity),
    )
}

pub(crate) fn window_title_bar_alert(
    ui: &mut egui::Ui,
    window: &Window,
    alias: &str,
    move_state: Option<&mut WindowMoveState>,
    tooltips: bool,
    alert: Option<&TitleBarAlert>,
) -> bool {
    window_title_bar_impl(ui, window, alias, move_state, tooltips, alert, None)
}

fn window_title_bar_impl(
    ui: &mut egui::Ui,
    window: &Window,
    alias: &str,
    move_state: Option<&mut WindowMoveState>,
    tooltips: bool,
    alert: Option<&TitleBarAlert>,
    identity: Option<&mut dyn FnMut(&mut egui::Ui)>,
) -> bool {
    ui.set_min_height(crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT);
    let rect = egui::Rect::from_min_size(
        ui.available_rect_before_wrap().min,
        egui::vec2(
            ui.available_width(),
            crate::ui::theme::WINDOW_TITLE_CONTENT_HEIGHT,
        ),
    );
    let can_maximize = window.fullscreen().is_some()
        || (window.is_resizable()
            && window
                .enabled_buttons()
                .contains(winit::window::WindowButtons::MAXIMIZE));
    let (caption_rect, controls_rect) = title_regions(rect, can_maximize);
    // 调用方自己画标题那一格时（播放器的设备切换按钮），拖动区和 Windows 的
    // `player-title-drag` 一样从那一格右边开始，免得按住设备按钮一拖就拖动了窗口；
    // 那一格要先画出来才知道有多宽，所以拖动区放到后面登记（两者不重叠，先后无所谓）。
    let mut move_state = move_state;
    let has_identity = identity.is_some();
    let mut drag = if !has_identity {
        Some(title_drag(ui, window, caption_rect, move_state.take()))
    } else {
        None
    };
    let brand_rect = if alert.is_some() {
        egui::Rect::from_min_max(
            caption_rect.min,
            egui::pos2(
                (caption_rect.left()
                    + crate::ui::theme::CONTROLLED_TITLE_BRAND_MAX.min(rect.width() * 0.25))
                .min(caption_rect.right()),
                caption_rect.bottom(),
            ),
        )
    } else {
        caption_rect
    };
    // 让调用方画标题时（设备切换按钮），这一格也要像 Windows 的 caption 那样封顶，
    // 否则长别名会一直画到屏标签那一行上。
    let brand_rect = if identity.is_some() {
        egui::Rect::from_min_max(
            brand_rect.min,
            egui::pos2(
                (brand_rect.left()
                    + crate::ui::theme::VIEWER_IDENTITY_MAX_WIDTH.min(brand_rect.width()))
                .min(brand_rect.right()),
                brand_rect.max.y,
            ),
        )
    } else {
        brand_rect
    };
    let mut caption = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(brand_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    caption.set_clip_rect(brand_rect);
    paint_brand_logo(&mut caption);
    match identity {
        Some(draw) => {
            draw(&mut caption);
            let start = caption
                .min_rect()
                .right()
                .clamp(caption_rect.left(), caption_rect.right());
            drag = Some(title_drag(
                ui,
                window,
                egui::Rect::from_min_max(egui::pos2(start, caption_rect.top()), caption_rect.max),
                move_state.take(),
            ));
        }
        None => {
            caption.add(
                egui::Label::new(
                    egui::RichText::new(alias)
                        .size(crate::ui::theme::SMALL)
                        .color(crate::ui::theme::TEXT),
                )
                .truncate()
                .show_tooltip_when_elided(tooltips),
            );
        }
    }
    if let Some(alert) = alert {
        let margin = crate::ui::theme::WINDOW_TITLE_MARGIN;
        let centered = rect.translate(egui::vec2(
            (f32::from(margin.right) - f32::from(margin.left)) * 0.5,
            0.0,
        ));
        let inset = (brand_rect.right() - centered.left())
            .max(centered.right() - controls_rect.left())
            + crate::ui::theme::CONTROLLED_TITLE_GAP;
        let symmetric = centered.shrink2(egui::vec2(inset, 0.0));
        let available = egui::Rect::from_min_max(
            egui::pos2(
                brand_rect.right() + crate::ui::theme::CONTROLLED_TITLE_GAP,
                rect.top(),
            ),
            egui::pos2(
                controls_rect.left() - crate::ui::theme::CONTROLLED_TITLE_GAP,
                rect.bottom(),
            ),
        );
        if let Some(alert_rect) = paint_title_alert(ui, alert, symmetric, available)
            && let Some(drag) = drag
            && tooltips
            && ui.rect_contains_pointer(alert_rect)
            && !drag.dragged()
        {
            drag.on_hover_text_at_pointer(format!("{} · {}", alert.source, alert.duration));
        }
    }
    let mut controls = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(controls_rect.shrink2(egui::vec2(4.0, 0.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    controls.spacing_mut().item_spacing.x = 4.0;
    let close = window_buttons_impl(&mut controls, window, tooltips);
    ui.allocate_rect(rect, egui::Sense::hover());
    close
}

/// 标题栏上能拖动窗口的那一片。
fn title_drag(
    ui: &mut egui::Ui,
    window: &Window,
    area: egui::Rect,
    move_state: Option<&mut WindowMoveState>,
) -> egui::Response {
    let drag = ui.interact(
        area,
        ui.id().with("window-title-drag"),
        egui::Sense::click_and_drag(),
    );
    if let Some(state) = move_state {
        update_nonmodal_window_move(ui.ctx(), window, &drag, state);
    } else if handle_title_drag(window, &drag) && window.has_focus() {
        if window.drag_window().is_ok() {
            ui.ctx().stop_dragging();
        }
    }
    drag
}

pub(crate) fn paint_title_alert(
    ui: &egui::Ui,
    alert: &TitleBarAlert,
    symmetric: egui::Rect,
    available: egui::Rect,
) -> Option<egui::Rect> {
    if available.width() <= 0.0 {
        return None;
    }
    let color = crate::ui::theme::CONTROLLED_TITLE_TEXT;
    let font = egui::FontId::proportional(crate::ui::theme::COMPACT_TEXT);
    let suffix =
        ui.painter()
            .layout_no_wrap(format!("  ·  {}", alert.duration), font.clone(), color);
    let unwrapped = ui
        .painter()
        .layout_no_wrap(alert.source.clone(), font.clone(), color);
    let rect =
        if symmetric.width() > 0.0 && unwrapped.size().x + suffix.size().x <= symmetric.width() {
            symmetric
        } else {
            available
        };
    let width = (rect.width() - suffix.size().x).max(0.0);
    let mut job = egui::text::LayoutJob::simple(alert.source.clone(), font, color, width);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let source = ui.painter().layout_job(job);
    let total = source.size().x + suffix.size().x;
    let x = (rect.center().x - total / 2.0).max(rect.left());
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    painter.galley(
        egui::pos2(x, rect.center().y - source.size().y / 2.0),
        source.clone(),
        color,
    );
    painter.galley(
        egui::pos2(x + source.size().x, rect.center().y - suffix.size().y / 2.0),
        suffix,
        color,
    );
    Some(egui::Rect::from_min_max(
        egui::pos2(x, rect.top()),
        egui::pos2((x + total).min(rect.right()), rect.bottom()),
    ))
}

fn title_regions(rect: egui::Rect, maximize: bool) -> (egui::Rect, egui::Rect) {
    let width = crate::ui::theme::WINDOW_CONTROLS_WIDTH
        - if maximize {
            0.0
        } else {
            crate::ui::theme::VIEWER_CAPTION_BUTTON + 4.0
        };
    let controls_left = (rect.right() - width).max(rect.left());
    (
        egui::Rect::from_min_max(rect.min, egui::pos2(controls_left, rect.bottom())),
        egui::Rect::from_min_max(egui::pos2(controls_left, rect.top()), rect.max),
    )
}

pub(crate) fn paint_brand_logo(ui: &mut egui::Ui) {
    let key = egui::Id::new("window-brand-logo");
    let texture = ui
        .ctx()
        .data(|data| data.get_temp::<egui::TextureHandle>(key))
        .unwrap_or_else(|| {
            let texture = crate::ui::branding::load_texture(ui.ctx());
            ui.ctx()
                .data_mut(|data| data.insert_temp(key, texture.clone()));
            texture
        });
    let (rect, _) = ui.allocate_exact_size(
        egui::Vec2::splat(crate::ui::theme::WINDOW_LOGO_SIZE),
        egui::Sense::hover(),
    );
    crate::ui::branding::paint(ui.painter(), rect, &texture);
}

pub(crate) fn handle_title_drag(window: &Window, response: &egui::Response) -> bool {
    if window.fullscreen().is_some() {
        return false;
    }
    if response.double_clicked() {
        if window.is_resizable()
            && window
                .enabled_buttons()
                .contains(winit::window::WindowButtons::MAXIMIZE)
        {
            window.set_maximized(!window.is_maximized());
        }
        false
    } else {
        response.drag_started()
    }
}

pub(crate) fn window_buttons(ui: &mut egui::Ui, window: &Window) -> bool {
    window_buttons_impl(ui, window, true)
}
fn window_buttons_impl(ui: &mut egui::Ui, window: &Window, tooltips: bool) -> bool {
    let expanded = window.is_maximized() || window.fullscreen().is_some();
    let minimize = title_icon_button(
        ui,
        TitleIcon::Minimize,
        false,
        if tooltips { "最小化" } else { "" },
    );
    if minimize.clicked() {
        window.set_minimized(true);
    }
    if window.fullscreen().is_some()
        || (window.is_resizable()
            && window
                .enabled_buttons()
                .contains(winit::window::WindowButtons::MAXIMIZE))
    {
        let maximize = title_icon_button(
            ui,
            if expanded {
                TitleIcon::Restore
            } else {
                TitleIcon::Maximize
            },
            false,
            if !tooltips {
                ""
            } else if window.fullscreen().is_some() {
                "退出全屏"
            } else if expanded {
                "还原"
            } else {
                "最大化"
            },
        );
        if maximize.clicked() {
            if window.fullscreen().is_some() {
                set_fullscreen(window, None);
            } else {
                if window.is_resizable()
                    && window
                        .enabled_buttons()
                        .contains(winit::window::WindowButtons::MAXIMIZE)
                {
                    window.set_maximized(!window.is_maximized());
                }
            }
        }
    }
    title_icon_button(
        ui,
        TitleIcon::Close,
        false,
        if !tooltips {
            ""
        } else if window.fullscreen().is_some() {
            // Only a player window goes fullscreen.
            "关闭当前串流窗口"
        } else {
            "关闭"
        },
    )
    .clicked()
}

pub(crate) const RESIZE_EDGE_PX: f32 = 6.0;
pub(crate) const RESIZE_CORNER_PX: f32 = 12.0;

#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "Used directly on Windows and via hovered_resize_direction."
    )
)]
pub(super) fn resize_cursor(direction: ResizeDirection) -> egui::CursorIcon {
    match direction {
        ResizeDirection::North | ResizeDirection::South => egui::CursorIcon::ResizeVertical,
        ResizeDirection::East | ResizeDirection::West => egui::CursorIcon::ResizeHorizontal,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => egui::CursorIcon::ResizeNwSe,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => egui::CursorIcon::ResizeNeSw,
    }
}

fn resize_hit(rect: egui::Rect, pos: egui::Pos2, chromeless: bool) -> Option<ResizeDirection> {
    if !rect.contains(pos) {
        return None;
    }
    let edge = RESIZE_EDGE_PX;
    let corner = RESIZE_CORNER_PX;
    let left = pos.x - rect.min.x;
    let right = rect.max.x - pos.x;
    let top = pos.y - rect.min.y;
    let bottom = rect.max.y - pos.y;

    let near_left = left < edge;
    let near_right = right < edge;
    let near_top = top < edge;
    let near_bottom = bottom < edge;

    if !near_left && !near_right && !near_top && !near_bottom {
        if left < corner && bottom < corner {
            return Some(ResizeDirection::SouthWest);
        }
        if right < corner && bottom < corner {
            return Some(ResizeDirection::SouthEast);
        }
        if left < corner && top < corner {
            return Some(ResizeDirection::NorthWest);
        }
        if chromeless && right < corner && top < corner {
            return Some(ResizeDirection::NorthEast);
        }
        return None;
    }
    if (near_top && left < corner) || (near_left && top < corner) {
        Some(ResizeDirection::NorthWest)
    } else if (near_top && right < corner) || (near_right && top < corner) {
        Some(ResizeDirection::NorthEast)
    } else if (near_bottom && left < corner) || (near_left && bottom < corner) {
        Some(ResizeDirection::SouthWest)
    } else if (near_bottom && right < corner) || (near_right && bottom < corner) {
        Some(ResizeDirection::SouthEast)
    } else if near_top {
        Some(ResizeDirection::North)
    } else if near_bottom {
        Some(ResizeDirection::South)
    } else if near_left {
        Some(ResizeDirection::West)
    } else {
        Some(ResizeDirection::East)
    }
}

pub(super) fn hovered_resize_direction(
    ui: &mut egui::Ui,
    window: &Window,
) -> Option<(ResizeDirection, egui::Pos2)> {
    let ctx = ui.ctx().clone();
    let hit_id = ui.id().with("window-resize-hit");
    let primary_pressed = ctx.input(|i| i.pointer.primary_pressed());
    let blocked = egui::Popup::is_any_open(&ctx)
        || ctx.any_popup_open()
        || ctx.memory(|m| m.top_modal_layer().is_some())
        || (!primary_pressed && ctx.dragged_id().is_some_and(|id| id != hit_id));
    if blocked {
        return None;
    }
    let pos = ctx.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()))?;
    let blocker_layer = egui::LayerId::new(
        egui::Order::Foreground,
        ui.id().with("window-resize-blocker"),
    );
    if ctx
        .layer_id_at(pos)
        .is_some_and(|layer| layer.order != egui::Order::Background && layer.id != blocker_layer.id)
    {
        return None;
    }
    let direction = resize_hit(ctx.content_rect(), pos, is_window_chromeless(window))?;
    // Place a zero-radius foreground hit blocker directly under the cursor so
    // underlying drag regions (title bar / clean window surface) cannot also
    // claim this border press, without inflating the border via interact_radius.
    let mut blocker = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(ctx.content_rect())
            .layer_id(blocker_layer),
    );
    blocker.style_mut().interaction.interact_radius = 0.0;
    let _ = blocker
        .interact(
            egui::Rect::from_center_size(pos, egui::vec2(2.0, 2.0)),
            hit_id,
            egui::Sense::click_and_drag(),
        )
        .on_hover_cursor(resize_cursor(direction));
    ctx.set_cursor_icon(resize_cursor(direction));
    Some((direction, pos))
}

pub(crate) fn borderless_resize_request(
    ui: &mut egui::Ui,
    window: &Window,
) -> Option<ResizeDirection> {
    if !window.is_resizable() || window.is_maximized() || window.fullscreen().is_some() {
        return None;
    }
    let (direction, _) = hovered_resize_direction(ui, window)?;
    if ui.ctx().input(|i| i.pointer.primary_pressed()) {
        ui.ctx().stop_dragging();
        Some(direction)
    } else {
        None
    }
}

pub(crate) fn title_bar_height_pixels(window: &Window) -> u32 {
    if window.fullscreen().is_some() || is_window_chromeless(window) {
        0
    } else {
        // Include the egui frame's padding and stroke. Round outward so a
        // fractional-DPI border cannot paint over the first video row.
        title_bar_height_at_scale(window.scale_factor())
    }
}

fn title_bar_height_at_scale(scale: f64) -> u32 {
    (f64::from(title_bar_height()) * scale).ceil().max(1.0) as u32
}
