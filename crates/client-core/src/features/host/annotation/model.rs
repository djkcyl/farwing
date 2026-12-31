//! Bounded normalized strokes, independent of HWNDs and connection transport.
use super::{Context, Outcome, Refusal};
use crate::protocol::annotation::{
    MAX_DRAW_POINTS, MAX_PICTURE_SIDE, MAX_PICTURES, MAX_STROKE_POINTS, Op, Picture, Stroke,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const MAX_POINTS: usize = 1_048_576;
const MAX_STROKES: usize = 1024;
/// Most strokes one `Restore` puts.
const MAX_RESTORE: usize = MAX_STROKES;

#[derive(Clone, Default)]
pub struct Model {
    pub enabled: bool,
    pub strokes: BTreeMap<(i32, u32), Arc<Stroke>>,
    pub pictures: BTreeMap<(i32, u32), Arc<Bitmap>>,
    pub revision: u64,
    /// Screens to draw again whole.
    pub dirty: BTreeSet<i32>,
    /// Strokes that only grew since the last drawing.
    pub appended: BTreeSet<(i32, u32)>,
    pub boards: BTreeMap<i32, u32>,
}

/// The overlay consumes premultiplied BGRA only. Decoding runs on the
/// annotation worker, after the live participant and owner checks.
pub struct Bitmap {
    pub bounds: [f32; 4],
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Bitmap {
    fn decode(picture: &Picture) -> Result<Self, Refusal> {
        use image::{ImageFormat, ImageReader, Limits};
        let mut reader = ImageReader::new(std::io::Cursor::new(&picture.data))
            .with_guessed_format()
            .map_err(|_| Refusal::Invalid)?;
        if !matches!(reader.format(), Some(ImageFormat::Jpeg | ImageFormat::Png)) {
            return Err(Refusal::Invalid);
        }
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_PICTURE_SIDE);
        limits.max_image_height = Some(MAX_PICTURE_SIDE);
        limits.max_alloc = Some(32 * 1024 * 1024);
        reader.limits(limits);
        let image = reader.decode().map_err(|_| Refusal::Invalid)?.into_rgba8();
        let (width, height) = image.dimensions();
        let mut pixels = image.into_raw();
        for p in pixels.chunks_exact_mut(4) {
            p.swap(0, 2);
            let a = (u32::from(p[3]) * picture.opacity + 50) / 100;
            p[3] = a as u8;
            for c in &mut p[..3] {
                *c = ((u32::from(*c) * a + 127) / 255) as u8;
            }
        }
        Ok(Self {
            bounds: [picture.left, picture.top, picture.right, picture.bottom],
            width,
            height,
            pixels,
        })
    }
}

/// Whether `op` is a well-formed request (screens and limits are checked
/// when it is applied).
pub(super) fn valid(op: &Op) -> bool {
    match op {
        Op::Show(_) | Op::Clear(_) => true,
        Op::Picture(picture) => picture.valid(),
        Op::Draw(stroke) => stroke.valid(MAX_DRAW_POINTS),
        Op::Put(stroke) => stroke.valid(MAX_STROKE_POINTS),
        Op::Erase(stroke) => stroke.id != 0,
        Op::Board(board) => board.color.is_none_or(|c| c >> 24 == 255),
        Op::Restore(restore) => {
            !restore.strokes.is_empty()
                && restore.strokes.len() <= MAX_RESTORE
                && restore.strokes.iter().all(|s| s.valid(MAX_STROKE_POINTS))
        }
        Op::Reset(_) => false,
    }
}

impl Model {
    pub(super) fn clear(&mut self) {
        self.dirty.extend(self.strokes.keys().map(|(id, _)| *id));
        self.enabled = false;
        self.clear_pictures();
        self.strokes.clear();
        self.dirty.extend(self.boards.keys().copied());
        self.boards.clear();
        self.changed();
    }
    fn clear_pictures(&mut self) {
        self.dirty.extend(self.pictures.keys().map(|(id, _)| *id));
        self.pictures.clear();
    }
    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
    fn points(&self) -> usize {
        self.strokes.values().map(|s| s.points.len()).sum()
    }
    pub(super) fn reconcile(&mut self, old: &Context, new: &Context) {
        if !new.images_allowed && !self.pictures.is_empty() {
            self.clear_pictures();
            self.changed();
        }
        if old.screens == new.screens {
            return;
        }
        let same = |id: i32| {
            matches!(
                (
                    old.screens.iter().find(|s| s.id == id),
                    new.screens.iter().find(|s| s.id == id),
                ),
                (Some(a), Some(b))
                    if a.device_name == b.device_name && a.identity == b.identity && a.adapter == b.adapter
            )
        };
        self.strokes.retain(|(id, _), _| same(*id));
        self.pictures.retain(|(id, _), _| same(*id));
        self.boards.retain(|id, _| same(*id));
        self.dirty
            .extend(old.screens.iter().chain(&new.screens).map(|s| s.id));
        self.changed();
    }
    pub(super) fn screen(context: &Context, explicit: Option<i32>) -> Option<i32> {
        if let Some(id) = explicit {
            return context.screens.iter().any(|s| s.id == id).then_some(id);
        }
        context
            .screens
            .iter()
            .find(|s| s.id == context.current)
            .or_else(|| context.screens.iter().find(|s| s.primary))
            .map(|s| s.id)
    }
    /// Apply `op`; `desktop`: whether the user's desktop can show the overlay.
    pub(super) fn apply(&mut self, context: &Context, op: &Op, desktop: Outcome) -> Outcome {
        if matches!(op, Op::Show(false)) {
            self.clear();
            return Ok(());
        }
        if !context.allowed {
            self.clear();
            return Err(Refusal::NotAllowed);
        }
        desktop?;
        if matches!(op, Op::Show(true)) {
            let screen = Self::screen(context, None).ok_or(Refusal::Invalid)?;
            self.enabled = true;
            self.dirty.insert(screen);
            self.changed();
            return Ok(());
        }
        if !self.enabled {
            return Err(Refusal::Off);
        }
        match op {
            Op::Picture(picture) => {
                if !context.images_allowed {
                    return Err(Refusal::NotAllowed);
                }
                let screen = Self::screen(context, Some(picture.screen)).ok_or(Refusal::Invalid)?;
                let key = (screen, picture.id);
                if self.strokes.contains_key(&key)
                    || (self.pictures.len() >= MAX_PICTURES && !self.pictures.contains_key(&key))
                {
                    return Err(Refusal::Invalid);
                }
                let bitmap = Bitmap::decode(picture)?;
                self.pictures.insert(key, Arc::new(bitmap));
                self.dirty.insert(screen);
            }
            Op::Draw(stroke) => {
                let screen = Self::screen(context, Some(stroke.screen)).ok_or(Refusal::Invalid)?;
                let key = (screen, stroke.id);
                let old = self.strokes.get(&key).map_or(0, |s| s.points.len());
                if self.pictures.contains_key(&key)
                    || old + stroke.points.len() > MAX_STROKE_POINTS
                    || self.points() + stroke.points.len() > MAX_POINTS
                    || (!self.strokes.contains_key(&key) && self.strokes.len() >= MAX_STROKES)
                {
                    return Err(Refusal::Invalid);
                }
                let entry = Arc::make_mut(self.strokes.entry(key).or_default());
                entry.id = stroke.id;
                entry.screen = screen;
                entry.width = stroke.width;
                entry.color = stroke.color;
                entry.points.extend_from_slice(&stroke.points);
                self.appended.insert(key);
            }
            Op::Put(stroke) => self.put(context, stroke)?,
            Op::Restore(restore) => {
                // Stroke buffers are shared; a failed restore never touches
                // the live scene.
                let mut next = self.clone();
                for stroke in &restore.strokes {
                    next.put(context, stroke)?;
                }
                *self = next;
            }
            Op::Erase(stroke) => {
                let key = (stroke.screen, stroke.id);
                if self.strokes.remove(&key).is_some() || self.pictures.remove(&key).is_some() {
                    self.dirty.insert(stroke.screen);
                }
            }
            Op::Clear(boards) => {
                self.dirty.extend(self.strokes.keys().map(|(id, _)| *id));
                self.strokes.clear();
                self.clear_pictures();
                if *boards {
                    self.dirty.extend(self.boards.keys().copied());
                    self.boards.clear();
                }
            }
            Op::Board(board) => {
                Self::screen(context, Some(board.screen)).ok_or(Refusal::Invalid)?;
                if let Some(color) = board.color {
                    self.boards.insert(board.screen, color);
                } else {
                    self.boards.remove(&board.screen);
                }
                self.dirty.insert(board.screen);
            }
            Op::Show(_) | Op::Reset(_) => unreachable!("handled above"),
        }
        self.changed();
        Ok(())
    }
    fn put(&mut self, context: &Context, stroke: &Stroke) -> Outcome {
        let key = (stroke.screen, stroke.id);
        Self::screen(context, Some(key.0)).ok_or(Refusal::Invalid)?;
        let old = self.strokes.get(&key).map_or(0, |s| s.points.len());
        if self.pictures.contains_key(&key)
            || self.points() - old + stroke.points.len() > MAX_POINTS
            || (!self.strokes.contains_key(&key) && self.strokes.len() >= MAX_STROKES)
        {
            return Err(Refusal::Invalid);
        }
        self.strokes.insert(key, Arc::new(stroke.clone()));
        self.dirty.insert(key.0);
        Ok(())
    }
}
