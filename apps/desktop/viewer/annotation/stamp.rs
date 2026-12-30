use super::artwork::{self, Artwork, Mark, Mode};
use super::{AnnotationUi, Point, Style, controls, normalize, pixel, t, theme, trace};
use crate::application::file_picker::FilePicker;
use crate::features::stream_control::annotation::{
    PictureSupport, Snapshot, StampLine, StampProgress, StampSpeed,
};
use egui::{Color32, Pos2, Rect, Sense, Stroke, Ui, vec2};
use std::sync::mpsc;

pub(super) struct Import {
    screen: i32,
    stage: Stage,
}

enum Stage {
    Picking(FilePicker),
    Tracing(mpsc::Receiver<Result<Artwork, trace::Failure>>),
    Preview(Box<Preview>),
}

struct Preview {
    art: Artwork,
    mode: Mode,
    texture: Option<egui::TextureHandle>,
    paint_texture: Option<egui::TextureHandle>,
    colors: usize,
    center: Point,
    scale: f32,
    speed: StampSpeed,
    drag: Option<Drag>,
    positioned: bool,
}

enum Drag {
    Move(egui::Vec2),
    Scale { anchor: Pos2, diagonal: egui::Vec2 },
}

impl Import {
    pub(super) fn pick(screen: i32) -> Self {
        Self {
            screen,
            stage: Stage::Picking(FilePicker::image(t().viewer.stamp_choose)),
        }
    }

    pub(super) fn place_above_tools(&mut self, video: Rect, panel_top: f32) {
        let Stage::Preview(preview) = &mut self.stage else {
            return;
        };
        if preview.positioned {
            return;
        }
        preview.positioned = true;
        let room = (panel_top - video.top()).min(video.height());
        if room >= video.height() * 0.3 {
            preview.center.y = 0.5 * room / video.height();
            let height = preview.bounds(video).height();
            preview.scale *= ((room - 16.) / height).min(1.);
            preview.scale = preview.scale.floor().max(10.);
        }
    }

    fn poll(&mut self, ctx: &egui::Context) -> Result<bool, trace::Failure> {
        match &mut self.stage {
            Stage::Picking(picker) => {
                let Some(files) = picker.poll(ctx) else {
                    return Ok(true);
                };
                let Some(path) = files.into_iter().next() else {
                    return Ok(false);
                };
                let (tx, rx) = mpsc::channel();
                let wake = ctx.clone();
                let viewport = ctx.viewport_id();
                std::thread::Builder::new()
                    .name("annotation-trace".into())
                    .spawn(move || {
                        if tx.send(artwork::load(&path)).is_ok() {
                            wake.request_repaint_of(viewport);
                        }
                    })
                    .map_err(|_| trace::Failure::Image)?;
                self.stage = Stage::Tracing(rx);
            }
            Stage::Tracing(rx) => match rx.try_recv() {
                Ok(result) => self.stage = Stage::Preview(Box::new(Preview::new(result?))),
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => return Err(trace::Failure::Image),
            },
            Stage::Preview(_) => {}
        }
        Ok(true)
    }
}

impl Preview {
    fn new(art: Artwork) -> Self {
        let colors = art
            .color
            .iter()
            .filter_map(|line| line.brush.map(|b| [b.rgba[0], b.rgba[1], b.rgba[2]]))
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        Self {
            mode: art.preferred,
            texture: None,
            paint_texture: None,
            colors,
            art,
            center: Point { x: 0.5, y: 0.5 },
            scale: 55.0,
            speed: StampSpeed::default(),
            drag: None,
            positioned: false,
        }
    }

    fn bounds(&self, video: Rect) -> Rect {
        let fit = (video.width() / self.art.size.x).min(video.height() / self.art.size.y);
        let size = (self.art.size * (fit * self.scale / 100.)).min(video.size());
        let origin = pixel(video, self.center) - size * 0.5;
        let min = origin.max(video.min).min(video.max - size);
        Rect::from_min_size(min, size)
    }

    fn style(&self, mark: &Mark, bounds: Rect, pen: Style, host_scale: f32) -> Style {
        let Some(brush) = mark.brush else { return pen };
        let [r, g, b, a] = brush.rgba;
        let alpha = (u32::from(a) * (pen.argb >> 24) + 127) / 255;
        let diameter = brush.diameter * bounds.width() / self.art.size.x;
        Style {
            argb: u32::from_be_bytes([alpha as u8, r, g, b]),
            width: (diameter / host_scale).clamp(0.1, 64.),
        }
    }

    fn placed(&self, video: Rect, pen: Style, host_scale: f32) -> Vec<StampLine> {
        let bounds = self.bounds(video);
        self.art
            .marks(self.mode)
            .iter()
            .map(|mark| StampLine {
                points: mark
                    .points
                    .iter()
                    .map(|p| normalize(video, self.project(bounds, *p)))
                    .collect(),
                style: self.style(mark, bounds, pen, host_scale),
            })
            .collect()
    }

    fn project(&self, bounds: Rect, p: Pos2) -> Pos2 {
        bounds.min + (p.to_vec2() / self.art.size) * bounds.size()
    }

    fn handle(&self, video: Rect, pos: Pos2) -> Option<Pos2> {
        let b = self.bounds(video);
        [
            b.left_top(),
            b.right_bottom(),
            b.right_top(),
            b.left_bottom(),
        ]
        .into_iter()
        .find(|p| p.distance_sq(pos) <= 100.)
    }

    fn position(&mut self, ui: &Ui, video: Rect) {
        let area = ui.interact(
            video,
            ui.id().with("stamp-position"),
            Sense::click_and_drag(),
        );
        if area.hovered() || self.drag.is_some() {
            let diagonal = match self.drag {
                Some(Drag::Scale { diagonal, .. }) => Some(diagonal),
                Some(Drag::Move(_)) => None,
                None => area
                    .hover_pos()
                    .and_then(|p| self.handle(video, p))
                    .map(|corner| corner - self.bounds(video).center()),
            };
            ui.ctx().set_cursor_icon(match diagonal {
                Some(d) if d.x * d.y > 0. => egui::CursorIcon::ResizeNwSe,
                Some(_) => egui::CursorIcon::ResizeNeSw,
                None => egui::CursorIcon::Move,
            });
        }
        for event in ui.input(|i| i.events.clone()) {
            match event {
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    ..
                } if video.contains(pos) && ui.ctx().layer_id_at(pos) == Some(ui.layer_id()) => {
                    let bounds = self.bounds(video);
                    self.drag = Some(if let Some(corner) = self.handle(video, pos) {
                        let anchor = bounds.center() + (bounds.center() - corner);
                        Drag::Scale {
                            anchor,
                            diagonal: (corner - anchor) * (100. / self.scale),
                        }
                    } else {
                        if !bounds.contains(pos) {
                            self.center = normalize(video, pos);
                        }
                        Drag::Move(self.bounds(video).center() - pos)
                    });
                }
                egui::Event::PointerMoved(pos) => match self.drag {
                    Some(Drag::Move(offset)) => self.center = normalize(video, pos + offset),
                    Some(Drag::Scale { anchor, diagonal }) => {
                        let factor =
                            ((pos - anchor).dot(diagonal) / diagonal.length_sq()).clamp(0.1, 1.);
                        self.scale = (factor * 100.).round();
                        self.center = normalize(video, anchor + diagonal * (self.scale / 200.));
                    }
                    None => {}
                },
                egui::Event::PointerButton { pressed: false, .. } | egui::Event::PointerGone => {
                    self.drag = None;
                }
                _ => {}
            }
        }
    }

    fn paint(&mut self, ui: &Ui, video: Rect, style: Style, scale: f32) {
        let painter = ui.painter_at(video);
        let bounds = self.bounds(video);
        if matches!(self.mode, Mode::Picture | Mode::Color) {
            let (texture, image) = if self.mode == Mode::Picture {
                (&mut self.texture, &self.art.picture)
            } else {
                (&mut self.paint_texture, &self.art.painted)
            };
            let texture = texture.get_or_insert_with(|| {
                let pixels = egui::ColorImage::from_rgba_unmultiplied(
                    [image.width() as usize, image.height() as usize],
                    image.as_raw(),
                );
                ui.ctx()
                    .load_texture("annotation-picture", pixels, egui::TextureOptions::LINEAR)
            });
            painter.image(
                texture.id(),
                bounds,
                Rect::from_min_max(Pos2::ZERO, egui::pos2(1., 1.)),
                Color32::from_white_alpha((style.argb >> 24) as u8),
            );
        } else {
            let [a, r, g, b] = style.argb.to_be_bytes();
            let color = Color32::from_rgba_unmultiplied(r, g, b, a);
            let pen = Stroke::new((style.width * scale).max(0.5), color);
            for mark in self.art.marks(self.mode) {
                let line = mark
                    .points
                    .iter()
                    .map(|p| self.project(bounds, *p))
                    .collect();
                painter.add(egui::Shape::line(line, pen));
            }
        }
        painter.rect_stroke(
            bounds,
            2.0,
            Stroke::new(1.0, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
        for corner in [
            bounds.left_top(),
            bounds.left_bottom(),
            bounds.right_top(),
            bounds.right_bottom(),
        ] {
            painter.rect_filled(
                Rect::from_center_size(corner, vec2(5., 5.)),
                1.,
                theme::ACCENT,
            );
        }
    }
}

impl AnnotationUi {
    pub(super) fn cancel_stamp(&mut self) {
        self.stamp = None;
        self.control.annotation_stop_stamp(self.owner);
    }

    pub(super) fn update_stamp(&mut self, ctx: &egui::Context, screen: i32, snapshot: &Snapshot) {
        if let Some(progress) = snapshot.stamp {
            self.stamp = None;
            if progress.owner == self.owner && progress.screen != screen {
                self.control.annotation_stop_stamp(self.owner);
            }
            return;
        }
        let Some(import) = &mut self.stamp else {
            return;
        };
        if import.screen != screen || !snapshot.enabled || snapshot.uncertain {
            self.stamp = None;
            return;
        }
        match import.poll(ctx) {
            Ok(true) => {}
            Ok(false) => self.stamp = None,
            Err(error) => {
                self.stamp = None;
                let v = &t().viewer;
                self.error = Some(
                    match error {
                        trace::Failure::Empty => v.stamp_empty,
                        trace::Failure::Complex => v.stamp_complex,
                        trace::Failure::Image => v.stamp_invalid,
                    }
                    .into(),
                );
                ctx.request_repaint();
            }
        }
    }

    pub(super) fn stamp_progress(&self, ui: &mut Ui, progress: StampProgress) {
        let mine = progress.owner == self.owner;
        let finished = progress.stopping || progress.sent == progress.total;
        let text = &t().viewer;
        ui.horizontal(|ui| {
            ui.label(if finished {
                text.stamp_finishing
            } else {
                text.stamp_drawing
            });
            if mine && !finished {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(text.stamp_stop).clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        self.control.annotation_stop_stamp(self.owner);
                    }
                });
            }
        });
        ui.add(
            egui::ProgressBar::new(progress.sent as f32 / progress.total as f32).show_percentage(),
        );
    }

    pub(super) fn stamp_controls(
        &mut self,
        ui: &mut Ui,
        video: Option<Rect>,
        ready: bool,
        pictures: PictureSupport,
    ) {
        let v = &t().viewer;
        let Some(import) = &mut self.stamp else {
            return;
        };
        let Stage::Preview(preview) = &mut import.stage else {
            let picking = matches!(import.stage, Stage::Picking(_));
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(if picking {
                    v.stamp_choose
                } else {
                    v.stamp_load
                });
            });
            return;
        };
        let reason = match pictures {
            PictureSupport::Unsupported => Some(v.stamp_unsupported),
            PictureSupport::Disabled => Some(v.stamp_disabled),
            PictureSupport::Enabled => None,
        };
        controls::annotation_tool_frame().show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 4.;
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 12.) / 4.;
                for (mode, label, tip) in [
                    (Mode::Ink, v.stamp_ink, v.stamp_ink_tip),
                    (Mode::Outline, v.stamp_outline, v.stamp_outline_tip),
                    (Mode::Color, v.stamp_color, v.stamp_color_tip),
                    (Mode::Picture, v.stamp_original, v.stamp_original_tip),
                ] {
                    let disabled = if mode == Mode::Picture {
                        reason
                    } else {
                        preview
                            .art
                            .marks(mode)
                            .is_empty()
                            .then_some(v.stamp_no_lines)
                    };
                    let button = ui
                        .add_enabled_ui(disabled.is_none(), |ui| {
                            ui.add_sized(
                                vec2(w, 26.),
                                egui::Button::selectable(preview.mode == mode, label),
                            )
                        })
                        .inner;
                    if button
                        .on_hover_text(tip)
                        .on_disabled_hover_text(disabled.unwrap_or_default())
                        .clicked()
                    {
                        preview.mode = mode;
                    }
                }
            });
        });
        let direct = preview.mode == Mode::Picture;
        if direct {
            ui.label(reason.unwrap_or(v.stamp_photo_info));
        } else {
            ui.horizontal(|ui| {
                let count = preview.art.marks(preview.mode).len();
                ui.strong(if preview.mode == Mode::Color {
                    (v.stamp_colors)(count, preview.colors)
                } else {
                    (v.stamp_count)(count)
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    for (speed, label) in [
                        (StampSpeed::Fast, "3×"),
                        (StampSpeed::Normal, "1×"),
                        (StampSpeed::Slow, "½×"),
                    ] {
                        ui.selectable_value(&mut preview.speed, speed, label)
                            .on_hover_text(v.stamp_speed);
                    }
                });
            });
        }
        ui.horizontal(|ui| {
            ui.label(v.stamp_scale);
            ui.spacing_mut().slider_width = 175.;
            ui.add(
                egui::Slider::new(&mut preview.scale, 10.0..=100.)
                    .suffix("%")
                    .integer(),
            );
        });
        ui.horizontal(|ui| {
            if direct || preview.mode == Mode::Color {
                ui.label(t().controls.opacity);
                ui.spacing_mut().slider_width = 158.;
                ui.add(egui::Slider::new(&mut self.opacity, 1..=100).suffix("%"));
            } else {
                controls::annotation_color(ui, &mut self.rgb, &mut self.opacity);
                controls::annotation_width(ui, &mut self.width);
            }
        });
        ui.label(
            egui::RichText::new(v.stamp_guide)
                .size(theme::SMALL)
                .color(theme::MUTED),
        );
        let mut cancel = false;
        let mut draw = false;
        ui.horizontal(|ui| {
            let can_draw =
                ready && video.is_some() && self.opacity > 0 && (!direct || reason.is_none());
            cancel = ui.button(t().common.cancel).clicked();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                draw = ui
                    .add_enabled(
                        can_draw,
                        egui::Button::new(if direct { v.stamp_place } else { v.stamp_start })
                            .fill(theme::ACCENT),
                    )
                    .clicked();
            });
        });
        if cancel {
            self.stamp = None;
        } else if draw && let Some(video) = video {
            self.start_stamp(video);
        }
    }

    pub(super) fn stamp_canvas(
        &mut self,
        ui: &Ui,
        video: Option<Rect>,
        interactive: bool,
        pictures: PictureSupport,
    ) {
        let style = self.style();
        let Some(Import {
            screen,
            stage: Stage::Preview(preview),
        }) = &mut self.stamp
        else {
            return;
        };
        let Some(video) = video else { return };
        if interactive {
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.stamp = None;
                return;
            }
            if ui.input(|i| i.key_pressed(egui::Key::Enter))
                && self.opacity > 0
                && (preview.mode != Mode::Picture || pictures == PictureSupport::Enabled)
            {
                self.start_stamp(video);
                return;
            }
            preview.position(ui, video);
        } else {
            preview.drag = None;
        }
        preview.paint(
            ui,
            video,
            style,
            self.control.annotation_line_scale(*screen, video.width()),
        );
    }

    fn start_stamp(&mut self, video: Rect) {
        let Some(Import {
            screen,
            stage: Stage::Preview(preview),
        }) = &self.stamp
        else {
            return;
        };
        let result = if preview.mode == Mode::Picture {
            let bounds = preview.bounds(video);
            self.control.annotation_picture(
                self.owner,
                *screen,
                [normalize(video, bounds.min), normalize(video, bounds.max)],
                preview.art.encoded.clone(),
                self.opacity,
            )
        } else {
            let scale = self.control.annotation_line_scale(*screen, video.width());
            self.control.annotation_stamp(
                self.owner,
                *screen,
                preview.placed(video, self.style(), scale),
                preview.speed,
            )
        };
        match result {
            Ok(()) => self.stamp = None,
            Err(error) => self.error = Some(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, PointerButton};
    use farwing_client_core::{
        diagnostics::performance::PerformanceMonitor,
        features::stream_control::{
            controller::handle::{ControlEndpoints, StreamControlHandle},
            wire,
        },
        media::{ConnectionMediaOptions, LocalDisplayInfo},
        protocol::{annotation as ann, peer},
    };

    fn drawing() -> Preview {
        Preview::new(Artwork {
            size: vec2(200., 100.),
            preferred: Mode::Ink,
            ink: vec![Mark {
                points: vec![Pos2::ZERO, egui::pos2(200., 100.)],
                brush: None,
            }],
            outline: vec![],
            color: vec![],
            painted: image::RgbaImage::new(1, 1),
            encoded: bytes::Bytes::new(),
            picture: image::RgbaImage::new(200, 100),
        })
    }

    #[test]
    fn placement_keeps_the_aspect_ratio_and_respects_video_borders() {
        let mut preview = drawing();
        let video = Rect::from_min_size(egui::pos2(100., 50.), vec2(800., 600.));
        for scale in [10., 55., 100.] {
            for x in [0., 0.5, 1.] {
                preview.scale = scale;
                preview.center = Point { x, y: 1. - x };
                let bounds = preview.bounds(video);
                let points = &preview.placed(video, Style::default(), 1.)[0].points;
                assert!(video.contains_rect(bounds));
                assert!((bounds.aspect_ratio() - 2.).abs() < 0.001);
                assert!(pixel(video, points[0]).distance(bounds.min) < 0.001);
                assert!(pixel(video, points[1]).distance(bounds.max) < 0.001);
            }
        }
    }

    #[test]
    fn initial_preview_fits_above_tools_then_respects_manual_position() {
        let mut import = Import {
            screen: 2,
            stage: Stage::Preview(Box::new(drawing())),
        };
        let video = Rect::from_min_size(egui::pos2(70., 44.), vec2(760., 600.));
        import.place_above_tools(video, 350.);
        let Stage::Preview(art) = &mut import.stage else {
            panic!()
        };
        assert!(art.bounds(video).bottom() < 350.);
        art.center = Point { x: 0.25, y: 0.8 };
        import.place_above_tools(video, 270.);
        let Stage::Preview(art) = &import.stage else {
            panic!()
        };
        assert_eq!(art.center.y, 0.8);
    }

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }
    }

    fn press(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }

    #[tokio::test]
    async fn dragging_is_local_until_enter_and_escape_discards_the_preview() -> anyhow::Result<()> {
        let hello = peer::hello(&[peer::feature::ANNOTATION]);
        let (control, mut out, _) = StreamControlHandle::new(
            ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?,
            PerformanceMonitor::new(""),
            ControlEndpoints::watching(),
            hello.clone(),
        );
        control.set_viewing_enabled(false);
        control.set_data_channel_open(peer::channel::CONTROL, true);
        control.set_data_channel_open(peer::channel::SESSION, true);
        control.set_transport_connected(true);
        let req = peer::decode_hello(&control.hello_request(None).unwrap())?.unwrap();
        control.handle_protocol_message(&peer::hello_response(&hello, req.request_id))?;
        control.handle_protocol_message(&wire::push(wire::SessionBody::Displays(
            wire::Displays {
                revision: 1,
                active: 2,
                displays: vec![wire::Display {
                    id: 2,
                    width: 1280,
                    height: 720,
                    ..Default::default()
                }],
            },
        )))?;
        let mut editor = AnnotationUi::new(&control, 1);
        editor.toggle();
        let show = ann::decode(&out.try_recv()?.payload)?.unwrap();
        control.handle_annotation(&ann::response(show.request_id, Ok(())))?;
        let ctx = egui::Context::default();
        theme::configure(&ctx);
        let video = Rect::from_min_size(egui::pos2(100., 50.), vec2(800., 450.));
        let frame = |editor: &mut AnnotationUi, events| {
            let input = egui::RawInput {
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000., 800.))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| editor.draw(ui, 2, Some(video), false, true));
            output.textures_delta.clear();
        };
        frame(&mut editor, vec![]);
        let preview = || {
            Some(Import {
                screen: 2,
                stage: Stage::Preview(Box::new(drawing())),
            })
        };
        editor.stamp = preview();
        frame(&mut editor, vec![key(Key::Escape)]);
        assert!(editor.stamp.is_none());
        assert!(out.is_empty());
        editor.stamp = preview();
        frame(&mut editor, vec![]);
        let bounds = drawing().bounds(video);
        let corner = bounds.right_bottom();
        let resized = bounds.min + bounds.size() * 0.8;
        frame(
            &mut editor,
            vec![Event::PointerMoved(corner), press(corner, true)],
        );
        frame(
            &mut editor,
            vec![Event::PointerMoved(resized), press(resized, false)],
        );
        let Some(Import {
            stage: Stage::Preview(ref art),
            ..
        }) = editor.stamp
        else {
            panic!()
        };
        assert!((art.scale - 44.).abs() < 0.1);
        assert!(art.bounds(video).min.distance(bounds.min) < 0.01);
        let from = egui::pos2(500., 275.);
        let to = from + vec2(125., 75.);
        frame(
            &mut editor,
            vec![Event::PointerMoved(from), press(from, true)],
        );
        frame(&mut editor, vec![Event::PointerMoved(to), press(to, false)]);
        assert!(out.is_empty());
        frame(&mut editor, vec![key(Key::Enter)]);
        assert!(editor.stamp.is_none());
        control.annotation_tick();
        let request = ann::decode(&out.try_recv()?.payload)?.unwrap();
        let Some(ann::Op::Draw(line)) = request.body.unwrap().op else {
            panic!()
        };
        assert_eq!(line.screen, 2);
        let first = line.points[0];
        let origin = pixel(
            video,
            Point {
                x: first.x,
                y: first.y,
            },
        );
        assert!(
            origin.distance(drawing().bounds(video).min + (to - from)) < 0.01,
            "{origin:?}"
        );
        Ok(())
    }
}
