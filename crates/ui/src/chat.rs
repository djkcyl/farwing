//! Painted chat controls for channels, messages and calls.
use crate::theme::{self, ACCENT, LINE, MUTED, SURFACE, TEXT};
use egui::{Color32, Pos2, Rect, RichText, Sense, Stroke, vec2};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Hash,
    Speaker,
    Megaphone,
    Bubble,
    Plus,
    Link,
    Compass,
    Pin,
    Bell,
    People,
    Search,
    Reply,
    Pencil,
    Trash,
    Copy,
    Clip,
    Smile,
    Cross,
    Gear,
    Chevron,
    Down,
    File,
    PersonAdd,
    Mic,
    MicOff,
    Headset,
    HeadsetOff,
    Phone,
    PhoneDown,
    Camera,
    CameraOff,
    Screen,
}

pub fn paint_glyph(p: &egui::Painter, rect: Rect, glyph: Glyph, color: Color32) {
    let c = rect.center();
    let k = rect.height().min(rect.width()) / 20.0;
    let q = |x: f32, y: f32| c + vec2(x * k, y * k);
    let s = Stroke::new(1.4, color);
    match glyph {
        Glyph::Hash => {
            p.line_segment([q(-6.0, -3.0), q(7.0, -3.0)], s);
            p.line_segment([q(-7.0, 3.0), q(6.0, 3.0)], s);
            p.line_segment([q(-1.5, -8.0), q(-3.5, 8.0)], s);
            p.line_segment([q(3.5, -8.0), q(1.5, 8.0)], s);
        }
        Glyph::Speaker => {
            p.add(egui::Shape::closed_line(
                vec![q(-8.0, -3.0), q(-4.0, -3.0), q(1.0, -7.0), q(1.0, 7.0), q(-4.0, 3.0), q(-8.0, 3.0)],
                s,
            ));
            p.add(egui::Shape::line(vec![q(4.0, -3.5), q(5.5, 0.0), q(4.0, 3.5)], s));
            p.add(egui::Shape::line(vec![q(6.5, -6.5), q(9.0, 0.0), q(6.5, 6.5)], s));
        }
        Glyph::Megaphone => {
            p.add(egui::Shape::closed_line(
                vec![q(-8.0, -2.5), q(-4.0, -2.5), q(6.0, -7.5), q(6.0, 7.5), q(-4.0, 2.5), q(-8.0, 2.5)],
                s,
            ));
            p.line_segment([q(-4.0, 2.5), q(-2.5, 8.0)], s);
            p.line_segment([q(9.0, -2.0), q(9.0, 2.0)], s);
        }
        Glyph::Bubble => {
            p.add(egui::Shape::closed_line(
                vec![
                    q(-8.0, -7.0),
                    q(8.0, -7.0),
                    q(8.0, 4.0),
                    q(0.0, 4.0),
                    q(-5.0, 8.0),
                    q(-5.0, 4.0),
                    q(-8.0, 4.0),
                ],
                s,
            ));
        }
        Glyph::Plus => {
            p.line_segment([q(0.0, -7.0), q(0.0, 7.0)], s);
            p.line_segment([q(-7.0, 0.0), q(7.0, 0.0)], s);
        }
        Glyph::Link => {
            p.add(egui::Shape::line(vec![q(-1.0, -4.0), q(2.0, -7.0), q(7.0, -2.0), q(4.0, 1.0)], s));
            p.add(egui::Shape::line(vec![q(1.0, 4.0), q(-2.0, 7.0), q(-7.0, 2.0), q(-4.0, -1.0)], s));
            p.line_segment([q(-2.5, 2.5), q(2.5, -2.5)], s);
        }
        Glyph::Compass => {
            p.circle_stroke(c, 8.0 * k, s);
            p.add(egui::Shape::closed_line(vec![q(4.0, -4.0), q(1.5, 1.5), q(-4.0, 4.0), q(-1.5, -1.5)], s));
        }
        Glyph::Pin => {
            p.add(egui::Shape::closed_line(vec![q(-3.0, -8.0), q(3.0, -8.0), q(2.0, -2.0), q(5.0, 2.0), q(-5.0, 2.0), q(-2.0, -2.0)], s));
            p.line_segment([q(0.0, 2.0), q(0.0, 8.0)], s);
        }
        Glyph::Bell => {
            p.add(egui::Shape::closed_line(
                vec![q(-7.0, 5.0), q(-5.5, 2.0), q(-5.5, -3.0), q(-3.0, -7.0), q(0.0, -8.0), q(3.0, -7.0), q(5.5, -3.0), q(5.5, 2.0), q(7.0, 5.0)],
                s,
            ));
            p.line_segment([q(-2.0, 8.0), q(2.0, 8.0)], s);
        }
        Glyph::People => {
            p.circle_stroke(q(-3.0, -3.5), 3.5 * k, s);
            p.add(egui::Shape::line(vec![q(-9.0, 7.0), q(-8.0, 2.5), q(-3.0, 1.0), q(2.0, 2.5), q(3.0, 7.0)], s));
            p.circle_stroke(q(5.0, -2.0), 2.5 * k, s);
            p.add(egui::Shape::line(vec![q(5.0, 2.0), q(8.0, 3.0), q(9.0, 7.0)], s));
        }
        Glyph::Search => {
            p.circle_stroke(q(-2.0, -2.0), 6.0 * k, s);
            p.line_segment([q(2.5, 2.5), q(8.0, 8.0)], s);
        }
        Glyph::Reply => {
            p.add(egui::Shape::line(vec![q(-2.0, -7.0), q(-8.0, -1.0), q(-2.0, 5.0)], s));
            p.add(egui::Shape::line(vec![q(-8.0, -1.0), q(2.0, -1.0), q(7.0, 2.0), q(8.0, 8.0)], s));
        }
        Glyph::Pencil => {
            p.add(egui::Shape::closed_line(vec![q(-7.0, 7.0), q(-6.0, 2.0), q(4.0, -8.0), q(8.0, -4.0), q(-2.0, 6.0)], s));
        }
        Glyph::Trash => {
            p.line_segment([q(-7.0, -5.0), q(7.0, -5.0)], s);
            p.add(egui::Shape::line(vec![q(-5.0, -5.0), q(-4.0, 8.0), q(4.0, 8.0), q(5.0, -5.0)], s));
            p.add(egui::Shape::line(vec![q(-2.5, -5.0), q(-2.5, -8.0), q(2.5, -8.0), q(2.5, -5.0)], s));
        }
        Glyph::Copy => {
            p.rect_stroke(Rect::from_min_max(q(-3.0, -3.0), q(8.0, 8.0)), 1.5, s, egui::StrokeKind::Inside);
            p.add(egui::Shape::line(vec![q(-5.0, 4.0), q(-7.0, 4.0), q(-7.0, -7.0), q(4.0, -7.0), q(4.0, -5.0)], s));
        }
        Glyph::Clip => {
            p.add(egui::Shape::line(
                vec![q(6.0, -2.0), q(-1.0, 5.0), q(-4.5, 5.0), q(-6.0, 2.0), q(-6.0, 0.0), q(2.0, -8.0), q(5.0, -8.0), q(7.0, -5.0), q(-1.0, 3.0)],
                s,
            ));
        }
        Glyph::Smile => {
            p.circle_stroke(c, 8.0 * k, s);
            p.circle_filled(q(-3.0, -2.5), 1.0 * k, color);
            p.circle_filled(q(3.0, -2.5), 1.0 * k, color);
            p.add(egui::Shape::line(vec![q(-4.0, 2.0), q(-2.0, 4.0), q(2.0, 4.0), q(4.0, 2.0)], s));
        }
        Glyph::Cross => {
            p.line_segment([q(-6.0, -6.0), q(6.0, 6.0)], s);
            p.line_segment([q(6.0, -6.0), q(-6.0, 6.0)], s);
        }
        Glyph::Gear => {
            for (y, knob) in [(-6.0, -3.0), (0.0, 4.0), (6.0, -1.0)] {
                p.line_segment([q(-8.0, y), q(8.0, y)], s);
                p.circle_filled(q(knob, y), 2.2 * k, color);
            }
        }
        Glyph::Chevron => {
            p.add(egui::Shape::line(vec![q(-2.0, -5.0), q(3.0, 0.0), q(-2.0, 5.0)], s));
        }
        Glyph::Down => {
            p.add(egui::Shape::line(vec![q(-5.0, -2.0), q(0.0, 3.0), q(5.0, -2.0)], s));
        }
        Glyph::File => {
            p.add(egui::Shape::closed_line(vec![q(-6.0, -8.0), q(3.0, -8.0), q(6.0, -5.0), q(6.0, 8.0), q(-6.0, 8.0)], s));
        }
        Glyph::PersonAdd => {
            p.circle_stroke(q(-2.0, -3.0), 3.5 * k, s);
            p.add(egui::Shape::line(vec![q(-8.0, 7.0), q(-7.0, 2.5), q(-2.0, 1.0), q(3.0, 2.5), q(4.0, 7.0)], s));
            p.line_segment([q(7.0, -5.0), q(7.0, 1.0)], s);
            p.line_segment([q(4.0, -2.0), q(10.0, -2.0)], s);
        }
        Glyph::Mic | Glyph::MicOff => {
            p.rect_stroke(
                Rect::from_min_max(q(-3.0, -9.0), q(3.0, 2.0)),
                3.0 * k,
                s,
                egui::StrokeKind::Middle,
            );
            p.add(egui::Shape::line(
                vec![q(-6.5, -1.5), q(-6.0, 1.5), q(-4.0, 4.5), q(0.0, 6.0), q(4.0, 4.5), q(6.0, 1.5), q(6.5, -1.5)],
                s,
            ));
            p.line_segment([q(0.0, 6.0), q(0.0, 9.0)], s);
            if glyph == Glyph::MicOff {
                p.line_segment([q(-8.0, -8.0), q(8.0, 8.0)], Stroke::new(1.6, color));
            }
        }
        Glyph::Headset | Glyph::HeadsetOff => {
            p.add(egui::Shape::line(
                vec![q(-7.0, 3.0), q(-7.0, -1.0), q(-5.5, -5.5), q(-2.5, -7.5), q(2.5, -7.5), q(5.5, -5.5), q(7.0, -1.0), q(7.0, 3.0)],
                s,
            ));
            p.rect_stroke(Rect::from_min_max(q(-8.5, 1.0), q(-4.5, 8.0)), 1.5 * k, s, egui::StrokeKind::Middle);
            p.rect_stroke(Rect::from_min_max(q(4.5, 1.0), q(8.5, 8.0)), 1.5 * k, s, egui::StrokeKind::Middle);
            if glyph == Glyph::HeadsetOff {
                p.line_segment([q(-9.0, -8.0), q(9.0, 9.0)], Stroke::new(1.6, color));
            }
        }
        Glyph::Phone => {
            p.add(egui::Shape::closed_line(
                vec![
                    q(-7.0, -8.0),
                    q(-3.5, -8.0),
                    q(-2.0, -4.0),
                    q(-4.0, -2.0),
                    q(2.0, 4.0),
                    q(4.0, 2.0),
                    q(8.0, 3.5),
                    q(8.0, 7.0),
                    q(6.0, 9.0),
                    q(-1.0, 7.0),
                    q(-7.0, 1.0),
                    q(-9.0, -6.0),
                ],
                s,
            ));
        }
        Glyph::Camera | Glyph::CameraOff => {
            p.rect_stroke(Rect::from_min_max(q(-9.0, -5.5), q(3.5, 5.5)), 2.0 * k, s, egui::StrokeKind::Middle);
            p.add(egui::Shape::closed_line(vec![q(3.5, -1.5), q(9.0, -5.0), q(9.0, 5.0), q(3.5, 1.5)], s));
            if glyph == Glyph::CameraOff {
                p.line_segment([q(-9.0, -8.0), q(8.0, 8.0)], Stroke::new(1.6, color));
            }
        }
        Glyph::Screen => {
            p.rect_stroke(Rect::from_min_max(q(-9.0, -7.0), q(9.0, 5.0)), 1.5 * k, s, egui::StrokeKind::Middle);
            p.line_segment([q(0.0, 5.0), q(0.0, 8.5)], s);
            p.line_segment([q(-4.0, 8.5), q(4.0, 8.5)], s);
            p.add(egui::Shape::line(vec![q(-3.0, -1.0), q(0.0, -4.0), q(3.0, -1.0)], s));
            p.line_segment([q(0.0, -4.0), q(0.0, 2.5)], s);
        }
        Glyph::PhoneDown => {
            p.add(egui::Shape::closed_line(
                vec![
                    q(-10.0, 1.0),
                    q(-9.0, -3.0),
                    q(-4.0, -5.0),
                    q(4.0, -5.0),
                    q(9.0, -3.0),
                    q(10.0, 1.0),
                    q(9.0, 4.0),
                    q(5.0, 3.0),
                    q(4.0, 0.0),
                    q(-4.0, 0.0),
                    q(-5.0, 3.0),
                    q(-9.0, 4.0),
                ],
                s,
            ));
        }
    }
}

/// A small square button with a painted glyph.
pub fn glyph_button(ui: &mut egui::Ui, glyph: Glyph, hint: &str, active: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.painter().rect_filled(rect, 5.0, theme::HOVER);
    }
    let color = if active { ACCENT } else if hovered { TEXT } else { MUTED };
    paint_glyph(ui.painter(), rect.shrink(5.0), glyph, color);
    response.on_hover_text(hint)
}

/// A labelled frame for dialogs and panels.
pub fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(10, 8))
}

pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).size(theme::SMALL).color(MUTED)
}

pub fn badge(ui: &egui::Ui, at: Pos2, count: u32) {
    let text = if count > 99 { "99+".to_owned() } else { count.to_string() };
    let galley = ui.painter().layout_no_wrap(text, egui::FontId::proportional(10.5), Color32::WHITE);
    let w = (galley.size().x + 10.0).max(18.0);
    let rect = Rect::from_center_size(at, vec2(w, 17.0));
    ui.painter().rect_filled(rect.expand(2.0), 10.0, theme::SIDEBAR);
    ui.painter().rect_filled(rect, 9.0, theme::DANGER_FILL);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
}
