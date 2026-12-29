//! Pieces of the chat page: painted icons, avatars and group icons, rich
//! message text (the Markdown subset with emoji images and mentions), times.
use crate::features::chat::markdown::{Block, Inline, Names};
use crate::features::chat::state::ChatState;
use crate::features::chat::{ChatService, ImageKey, emoji};
use crate::i18n::t;
use crate::ui::theme::{ACCENT, LINE, TEXT};
use egui::{Color32, Pos2, Rect, RichText, Sense, Stroke, vec2};
use farwing_protocol::chat::{ChatUser, GroupState, Id, Status};

pub(crate) use farwing_ui::chat::{Glyph, badge, card_frame, glyph_button, muted, paint_glyph};

/// The "live" pill's width.
#[cfg(windows)]
pub(crate) fn live_width(p: &egui::Painter) -> f32 {
    p.layout_no_wrap(t().voice.live.to_owned(), egui::FontId::proportional(10.5), Color32::WHITE).size().x + 10.0
}

/// The red "live" pill after a name; its width.
#[cfg(windows)]
pub(crate) fn paint_live(p: &egui::Painter, right_center: Pos2) -> f32 {
    let galley = p.layout_no_wrap(t().voice.live.to_owned(), egui::FontId::proportional(10.5), Color32::WHITE);
    let size = vec2(galley.size().x + 10.0, 16.0);
    let rect = Rect::from_min_size(Pos2::new(right_center.x - size.x, right_center.y - size.y / 2.0), size);
    p.rect_filled(rect, 4.0, crate::ui::theme::RED);
    p.galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
    size.x
}

pub(super) fn status_color(status: Status) -> Option<Color32> {
    match status {
        Status::Online => Some(crate::ui::theme::GREEN),
        Status::Idle => Some(crate::ui::theme::AMBER),
        Status::Dnd => Some(crate::ui::theme::RED),
        Status::Invisible => Some(crate::ui::theme::DISABLED),
        Status::Offline => None,
    }
}

pub(super) fn status_text(status: Status) -> &'static str {
    let c = &t().chat;
    match status {
        Status::Online => c.status_online,
        Status::Idle => c.status_idle,
        Status::Dnd => c.status_dnd,
        Status::Invisible => c.status_invisible,
        Status::Offline => c.status_offline,
    }
}

pub(crate) fn display_name(user: &ChatUser, nickname: &str) -> String {
    if user.gone && user.username.is_empty() {
        return t().chat.gone_user.to_owned();
    }
    if nickname.is_empty() { user.display_name().to_owned() } else { nickname.to_owned() }
}

fn initial(name: &str) -> String {
    name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "?".into())
}

/// A round avatar (the picture, or the name's first letter) with status.
pub(crate) fn avatar(ui: &mut egui::Ui, chat: &ChatService, user: &ChatUser, size: f32, status: Option<Status>) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    paint_avatar(ui, chat, rect, user, status);
    response
}

pub(crate) fn paint_avatar(ui: &egui::Ui, chat: &ChatService, rect: Rect, user: &ChatUser, status: Option<Status>) {
    let p = ui.painter();
    let texture = (!user.avatar.is_empty())
        .then(|| chat.image(&ImageKey::Avatar(user.user_id.clone(), user.avatar.clone())))
        .flatten();
    match texture {
        Some(t) => {
            egui::Image::new(&t)
                .corner_radius(rect.width() / 2.0)
                .paint_at(ui, rect);
        }
        None => {
            p.circle_filled(rect.center(), rect.width() / 2.0, crate::ui::theme::ACTIVE);
            let name = if user.gone && user.username.is_empty() { "?".to_owned() } else { initial(user.display_name()) };
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                name,
                egui::FontId::proportional(rect.width() * 0.42),
                TEXT,
            );
        }
    }
    if let Some(color) = status.and_then(status_color) {
        let r = (rect.width() * 0.16).max(4.5);
        let at = rect.right_bottom() - vec2(r * 0.8, r * 0.8);
        p.circle_filled(at, r + 2.0, crate::ui::theme::SIDEBAR);
        p.circle_filled(at, r, color);
    }
}

pub(super) fn group_icon(ui: &mut egui::Ui, chat: &ChatService, id: Id, name: &str, icon: &str, size: f32, square: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    paint_group_icon(ui, chat, rect, id, name, icon, square);
    response
}

pub(super) fn paint_group_icon(ui: &egui::Ui, chat: &ChatService, rect: Rect, id: Id, name: &str, icon: &str, square: bool) {
    let radius = if square { 12.0 } else { rect.width() / 2.0 };
    let texture = (!icon.is_empty()).then(|| chat.image(&ImageKey::Icon(id, icon.to_owned()))).flatten();
    match texture {
        Some(t) => {
            egui::Image::new(&t).corner_radius(radius).paint_at(ui, rect);
        }
        None => {
            ui.painter().rect_filled(rect, radius, crate::ui::theme::SURFACE);
            let short: String = name.chars().take(2).collect();
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                short,
                egui::FontId::proportional(rect.width() * 0.3),
                TEXT,
            );
        }
    }
}

/// An emoji image of height `size` (the emoji itself while it loads).
fn emoji_image(ui: &mut egui::Ui, chat: &ChatService, key: &str, text: &str, size: f32) {
    match chat.image(&ImageKey::Emoji(key.to_owned())) {
        Some(t) => {
            ui.add(egui::Image::new(&t).fit_to_exact_size(vec2(size, size)))
                .on_hover_text(text);
        }
        None => {
            ui.label(RichText::new(text).size(size * 0.8));
        }
    }
}

/// One line of plain text with emoji pictures (a reply's preview), cut at
/// the width.
pub(super) fn emoji_line(ui: &mut egui::Ui, chat: &ChatService, text: &str, size: f32, color: Color32) -> egui::Response {
    let clip = ui.available_rect_before_wrap();
    let short: String = text.chars().take(160).collect();
    let inner = ui.scope(|ui| {
        ui.set_clip_rect(clip.intersect(ui.clip_rect()));
        ui.spacing_mut().item_spacing.x = 0.0;
        for piece in emoji::pieces(&short) {
            match piece {
                emoji::Piece::Text(s) => {
                    ui.add(egui::Label::new(RichText::new(s).size(size).color(color)).extend().selectable(false));
                }
                emoji::Piece::Emoji { text, key } => emoji_image(ui, chat, &key, text, size * 1.3),
            }
        }
    });
    ui.interact(inner.response.rect.intersect(clip), ui.id().with("emoji-line"), Sense::click())
}

/// What a click in rich text asks for.
pub(super) enum RichAction {
    User(String, Pos2),
    Link(String),
}

#[derive(Clone, Copy, Default)]
struct Style {
    bold: bool,
    italic: bool,
    strike: bool,
    spoiler_hidden: bool,
}

struct Ctx<'a> {
    chat: &'a ChatService,
    state: &'a ChatState,
    group: Option<&'a GroupState>,
    size: f32,
    spoilers: &'a mut std::collections::HashSet<(Id, usize)>,
    message: Id,
    spoiler_index: usize,
    action: Option<RichAction>,
}

fn styled(text: &str, style: Style, size: f32) -> RichText {
    let mut r = RichText::new(text).size(size).color(TEXT);
    if style.bold {
        r = r.strong();
    }
    if style.italic {
        r = r.italics();
    }
    if style.strike {
        r = r.strikethrough();
    }
    if style.spoiler_hidden {
        r = r.color(Color32::from_rgb(58, 66, 82)).background_color(Color32::from_rgb(58, 66, 82));
    }
    r
}

fn text_run(ui: &mut egui::Ui, cx: &mut Ctx<'_>, text: &str, style: Style) {
    for piece in emoji::pieces(text) {
        match piece {
            emoji::Piece::Text(s) => {
                ui.add(egui::Label::new(styled(s, style, cx.size)).wrap());
            }
            emoji::Piece::Emoji { text, key } => {
                if style.spoiler_hidden {
                    ui.label(styled("▒▒", style, cx.size));
                } else {
                    emoji_image(ui, cx.chat, &key, text, cx.size * 1.35);
                }
            }
        }
    }
}

fn chip(ui: &mut egui::Ui, text: &str, color: Color32, size: f32) -> egui::Response {
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .size(size)
                .color(color)
                .background_color(Color32::from_rgba_unmultiplied(75, 136, 235, 46)),
        )
        .sense(Sense::click()),
    )
}

fn inline(ui: &mut egui::Ui, cx: &mut Ctx<'_>, nodes: &[Inline], style: Style) {
    for n in nodes {
        match n {
            Inline::Text(s) => text_run(ui, cx, s, style),
            Inline::Break => {
                ui.end_row();
            }
            Inline::Code(s) => {
                ui.label(RichText::new(s).code().size(cx.size * 0.92));
            }
            Inline::Bold(c) => inline(ui, cx, c, Style { bold: true, ..style }),
            Inline::Italic(c) => inline(ui, cx, c, Style { italic: true, ..style }),
            Inline::Strike(c) => inline(ui, cx, c, Style { strike: true, ..style }),
            Inline::Spoiler(c) => {
                let key = (cx.message, cx.spoiler_index);
                cx.spoiler_index += 1;
                let hidden = !cx.spoilers.contains(&key);
                let before = ui.min_rect();
                let start = ui.cursor().min;
                inline(ui, cx, c, Style { spoiler_hidden: hidden, ..style });
                if hidden {
                    let area = Rect::from_min_max(start, ui.min_rect().max.max(before.max));
                    let response = ui.interact(area, ui.id().with(key), Sense::click());
                    if response.on_hover_text(t().chat.spoiler).clicked() {
                        cx.spoilers.insert(key);
                    }
                }
            }
            Inline::Link { href, children } => {
                let label: String = crate::features::chat::markdown::plain(children, &cx.state.names(cx.group));
                let response = ui
                    .add(egui::Label::new(RichText::new(label).size(cx.size).color(ACCENT).underline()).sense(Sense::click()))
                    .on_hover_text(href.as_str());
                if response.clicked() {
                    cx.action = Some(RichAction::Link(href.clone()));
                }
            }
            Inline::User(id) => {
                let name = cx.state.names(cx.group).user(id);
                let response = chip(ui, &format!("@{name}"), Color32::from_rgb(156, 192, 255), cx.size);
                if response.clicked() {
                    cx.action = Some(RichAction::User(id.clone(), response.rect.left_bottom()));
                }
            }
            Inline::Role(id) => {
                let role = cx.group.and_then(|g| g.roles.iter().find(|r| r.id.to_string() == *id));
                let color = role
                    .filter(|r| r.color != 0)
                    .map_or(Color32::from_rgb(156, 192, 255), |r| rgb(r.color));
                chip(ui, &format!("@{}", cx.state.names(cx.group).role(id)), color, cx.size);
            }
            Inline::Channel(id) => {
                chip(ui, &format!("#{}", cx.state.names(cx.group).channel(id)), Color32::from_rgb(156, 192, 255), cx.size);
            }
            Inline::Everyone => {
                chip(ui, &format!("@{}", t().chat.mention_all), Color32::from_rgb(156, 192, 255), cx.size);
            }
            Inline::Here => {
                chip(ui, &format!("@{}", t().chat.mention_here), Color32::from_rgb(156, 192, 255), cx.size);
            }
        }
    }
}

pub(super) fn rgb(color: u32) -> Color32 {
    Color32::from_rgb((color >> 16) as u8, (color >> 8) as u8, color as u8)
}

/// A message's text, laid out in `ui`; what a click asked for.
#[allow(clippy::too_many_arguments)]
pub(super) fn rich(
    ui: &mut egui::Ui,
    chat: &ChatService,
    state: &ChatState,
    group: Option<&GroupState>,
    content: &str,
    message: Id,
    spoilers: &mut std::collections::HashSet<(Id, usize)>,
) -> Option<RichAction> {
    let mut cx = Ctx {
        chat,
        state,
        group,
        size: crate::ui::theme::BODY,
        spoilers,
        message,
        spoiler_index: 0,
        action: None,
    };
    if emoji::only_emoji(content) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for p in emoji::pieces(content) {
                if let emoji::Piece::Emoji { text, key } = p {
                    emoji_image(ui, chat, &key, text, 40.0);
                }
            }
        });
        return None;
    }
    for block in crate::features::chat::markdown::parse(content) {
        match block {
            Block::Paragraph(nodes) => {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    inline(ui, &mut cx, &nodes, Style::default());
                });
            }
            Block::Quote(nodes) => {
                egui::Frame::new()
                    .inner_margin(egui::Margin { left: 10, right: 0, top: 1, bottom: 1 })
                    .show(ui, |ui| {
                        let start = ui.cursor().min;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                            inline(ui, &mut cx, &nodes, Style::default());
                        });
                        let end = ui.min_rect().bottom();
                        ui.painter().line_segment(
                            [Pos2::new(start.x - 8.0, start.y), Pos2::new(start.x - 8.0, end)],
                            Stroke::new(3.0, LINE),
                        );
                    });
            }
            Block::Code { text, .. } => {
                egui::Frame::new()
                    .fill(Color32::from_rgb(18, 22, 28))
                    .stroke(Stroke::new(1.0, LINE))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(egui::Label::new(RichText::new(text).monospace().size(13.0).color(TEXT)).wrap());
                    });
            }
        }
    }
    cx.action
}

/// A message's time: "14:05" today, else with the date.
pub(super) fn time_text(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    let Some(at) = Local.timestamp_millis_opt(ms).single() else { return String::new() };
    let now = Local::now();
    let hm = at.format("%H:%M").to_string();
    if at.date_naive() == now.date_naive() {
        hm
    } else if Some(at.date_naive()) == now.date_naive().pred_opt() {
        format!("{} {hm}", t().chat.yesterday)
    } else {
        format!("{} {hm}", at.format("%Y/%m/%d"))
    }
}

pub(super) fn day_text(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    let Some(at) = Local.timestamp_millis_opt(ms).single() else { return String::new() };
    let now = Local::now();
    if at.date_naive() == now.date_naive() {
        t().chat.today.to_owned()
    } else if Some(at.date_naive()) == now.date_naive().pred_opt() {
        t().chat.yesterday.to_owned()
    } else {
        at.format("%Y/%m/%d").to_string()
    }
}

pub(super) fn day_of(ms: i64) -> i64 {
    use chrono::{Datelike, Local, TimeZone};
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map_or(0, |d| i64::from(d.year()) * 400 + i64::from(d.ordinal()))
}
