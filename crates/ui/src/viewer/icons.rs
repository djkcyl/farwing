use crate::theme;
use egui::{Color32, Rect, Stroke, pos2};
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AnnotationIcon {
    Pen,
    Line,
    Arrow,
    Rectangle,
    Ellipse,
    Stamp,
    Eraser,
    Undo,
    Redo,
    Clear,
    Board,
    Exit,
}

pub fn paint_annotation_icon(p: &egui::Painter, r: Rect, icon: AnnotationIcon, color: Color32) {
    let stroke = Stroke::new(theme::ICON_STROKE, color);
    let at = |x: f32, y: f32| pos2(r.left() + x * r.width(), r.top() + y * r.height());
    let line = |a, b| {
        p.line_segment([a, b], stroke);
    };
    match icon {
        AnnotationIcon::Pen => {
            p.add(egui::Shape::closed_line(
                vec![
                    at(0.1, 0.9),
                    at(0.15, 0.62),
                    at(0.72, 0.05),
                    at(0.95, 0.28),
                    at(0.38, 0.85),
                ],
                stroke,
            ));
            line(at(0.62, 0.15), at(0.85, 0.38));
        }
        AnnotationIcon::Line => line(at(0.1, 0.9), at(0.9, 0.1)),
        AnnotationIcon::Arrow => {
            line(at(0.1, 0.9), at(0.9, 0.1));
            line(at(0.4, 0.1), at(0.9, 0.1));
            line(at(0.9, 0.1), at(0.9, 0.6));
        }
        AnnotationIcon::Rectangle => {
            p.rect_stroke(r.shrink(1.0), 0, stroke, egui::StrokeKind::Inside);
        }
        AnnotationIcon::Ellipse => {
            p.circle_stroke(r.center(), r.width() * 0.45, stroke);
        }
        AnnotationIcon::Stamp => {
            p.rect_stroke(r.shrink(1.0), 2, stroke, egui::StrokeKind::Inside);
            p.circle_filled(at(0.32, 0.32), 1.5, color);
            p.add(egui::Shape::line(
                vec![
                    at(0.10, 0.77),
                    at(0.36, 0.52),
                    at(0.50, 0.65),
                    at(0.71, 0.42),
                    at(0.91, 0.63),
                ],
                stroke,
            ));
        }
        AnnotationIcon::Eraser => {
            p.add(egui::Shape::closed_line(
                vec![at(0.0, 0.6), at(0.6, 0.0), at(1.0, 0.4), at(0.4, 1.0)],
                stroke,
            ));
            line(at(0.3, 0.3), at(0.7, 0.7));
        }
        AnnotationIcon::Undo | AnnotationIcon::Redo => {
            let f = |x, y| {
                at(
                    if icon == AnnotationIcon::Undo {
                        x
                    } else {
                        1.0 - x
                    },
                    y,
                )
            };
            p.add(egui::Shape::line(
                vec![
                    f(0.15, 0.32),
                    f(0.65, 0.32),
                    f(0.85, 0.48),
                    f(0.85, 0.75),
                    f(0.7, 0.9),
                    f(0.5, 0.9),
                ],
                stroke,
            ));
            line(f(0.4, 0.05), f(0.1, 0.32));
            line(f(0.1, 0.32), f(0.4, 0.6));
        }
        AnnotationIcon::Exit => {
            p.add(egui::Shape::line(
                vec![
                    at(0.45, 0.05),
                    at(0.05, 0.05),
                    at(0.05, 0.95),
                    at(0.45, 0.95),
                ],
                stroke,
            ));
            line(at(0.4, 0.5), at(1., 0.5));
            line(at(0.75, 0.25), at(1., 0.5));
            line(at(0.75, 0.75), at(1., 0.5));
        }
        AnnotationIcon::Board => {
            p.rect_stroke(
                Rect::from_min_max(at(0.05, 0.05), at(0.95, 0.7)),
                2.,
                stroke,
                egui::StrokeKind::Inside,
            );
            line(at(0.5, 0.7), at(0.5, 1.));
            line(at(0.25, 1.), at(0.75, 1.));
        }
        AnnotationIcon::Clear => {
            line(at(0.1, 0.2), at(0.9, 0.2));
            line(at(0.4, 0.0), at(0.6, 0.0));
            p.add(egui::Shape::line(
                vec![
                    at(0.23, 0.35),
                    at(0.28, 0.95),
                    at(0.72, 0.95),
                    at(0.77, 0.35),
                ],
                stroke,
            ));
        }
    }
}

pub fn paint_plugin_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let center = rect.center();
    let stroke = egui::Stroke::new(theme::ICON_STROKE, color);
    painter.rect_stroke(
        egui::Rect::from_center_size(center + egui::vec2(0.0, -1.0), egui::vec2(12.0, 9.0)),
        2.5,
        stroke,
        egui::StrokeKind::Inside,
    );
    for x in [-3.0, 3.0] {
        painter.line_segment(
            [center + egui::vec2(x, -5.0), center + egui::vec2(x, -9.0)],
            stroke,
        );
    }
    painter.line(
        vec![
            center + egui::vec2(0.0, 3.5),
            center + egui::vec2(0.0, 7.0),
            center + egui::vec2(4.0, 7.0),
        ],
        stroke,
    );
}
