//! A line drawing travels as ordinary pen strokes. No image, file name or new
//! protocol operation is sent to the host.
use super::*;

// Keep a few frames moving across a round trip without queueing the full
// drawing behind a slow renderer. The sender already ticks every 16 ms.
const WINDOW: usize = 12;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum StampSpeed {
    Slow,
    #[default]
    Normal,
    Fast,
}

pub struct StampLine {
    pub points: Vec<Point>,
    pub style: Style,
}

#[derive(Clone, Copy)]
pub struct StampProgress {
    pub owner: u64,
    pub screen: i32,
    pub sent: usize,
    pub total: usize,
    pub stopping: bool,
}

pub(super) struct Playback {
    progress: StampProgress,
    strokes: Vec<Stroke>,
    index: usize,
    offset: usize,
    step: usize,
}

impl Playback {
    pub(super) fn progress(&self) -> StampProgress {
        self.progress
    }

    fn next(&self) -> Option<ann::Stroke> {
        let line = self.strokes.get(self.index)?;
        let end = (self.offset + self.step).min(line.points.len());
        Some(encoded_stroke(line, &line.points[self.offset..end]))
    }

    fn advance(&mut self, count: usize) {
        self.offset += count;
        self.progress.sent += count;
        if self.offset == self.strokes[self.index].points.len() {
            self.index += 1;
            self.offset = 0;
        }
    }

    // Stop at exactly the last submitted point, including a partial stroke.
    fn stop(&mut self) {
        self.progress.stopping = true;
        if self.offset != 0 {
            self.strokes[self.index].points.truncate(self.offset);
            self.index += 1;
            self.offset = 0;
        }
        self.strokes.truncate(self.index);
    }
}

impl Annotation {
    pub(super) fn commit_stamp(&mut self) {
        if self.pending.is_empty()
            && self
                .stamp
                .as_ref()
                .is_some_and(|p| p.index == p.strokes.len())
        {
            let lines = self.stamp.take().unwrap().strokes;
            if !lines.is_empty() {
                self.strokes.extend_from_slice(&lines);
                self.push_history(Edit::Stamp(lines));
            }
        }
    }
}

impl StreamControlHandle {
    /// Reserve the whole drawing before sending its first point. Stopped
    /// playback and completed playback each take one undo slot.
    pub fn annotation_stamp(
        &self,
        owner: u64,
        screen: i32,
        lines: Vec<StampLine>,
        speed: StampSpeed,
    ) -> Result<()> {
        let mut s = lock(&self.shared);
        ensure_ready(&s)?;
        let a = &s.annotation;
        if !a.enabled || a.uncertain || !annotation_supported(&s) {
            bail!("{}", t().features.annotation_not_ready);
        }
        if a.busy() {
            bail!("{}", t().features.annotation_busy);
        }
        if !a.owners.contains(&owner)
            || !s
                .viewer
                .screens
                .iter()
                .any(|v| v.id == screen && screen >= 0)
        {
            bail!("{}", t().features.annotation_screen_changed);
        }
        let total = lines.iter().map(|s| s.points.len()).sum::<usize>();
        let used = a.strokes.iter().map(|s| s.points.len()).sum::<usize>();
        if a.strokes.len() + lines.len() > MAX_STROKES || used + total > MAX_POINTS {
            bail!("{}", t().features.annotation_limit_reached);
        }
        if lines.is_empty()
            || !lines
                .iter()
                .all(|line| valid_line(&line.points, line.style))
        {
            bail!("{}", t().features.annotation_invalid_parameters);
        }
        let a = &mut s.annotation;
        let first = a.next_id;
        a.next_id = first
            .checked_add(lines.len() as u32)
            .ok_or_else(|| anyhow!("{}", t().features.annotation_ids_exhausted))?;
        let strokes = lines
            .into_iter()
            .zip(first..a.next_id)
            .map(|(StampLine { points, style }, id)| Stroke {
                id,
                screen,
                points,
                style,
            })
            .collect();
        a.error = None;
        a.stamp = Some(Playback {
            progress: StampProgress {
                owner,
                screen,
                sent: 0,
                total,
                stopping: false,
            },
            strokes,
            index: 0,
            offset: 0,
            step: match speed {
                StampSpeed::Slow => 5,
                StampSpeed::Normal => 10,
                StampSpeed::Fast => 30,
            },
        });
        Ok(())
    }

    pub fn annotation_stop_stamp(&self, owner: u64) {
        let mut s = lock(&self.shared);
        if let Some(playback) = &mut s.annotation.stamp
            && playback.progress.owner == owner
        {
            playback.stop();
            s.annotation.commit_stamp();
        }
    }

    pub(super) fn drive_stamp(&self, s: &mut StreamControlState) {
        let Some(playback) = &s.annotation.stamp else {
            if s.annotation.editing.is_some() {
                let _ = self.erase_stamp(s);
            }
            return;
        };
        if !s
            .viewer
            .screens
            .iter()
            .any(|v| v.id == playback.progress.screen)
        {
            s.annotation
                .uncertain(t().features.annotation_screen_removed.into());
            return;
        }
        if s.annotation.pending.len() >= WINDOW {
            return;
        }
        if let Some(stroke) = playback.next() {
            let count = stroke.points.len();
            match self.send_op(s, Op::Draw(stroke), Pending::Stamp) {
                Ok(()) => s.annotation.stamp.as_mut().unwrap().advance(count),
                Err(error) => s.annotation.uncertain(error.to_string()),
            }
        }
    }

    // Restore is additive. Erase just this stamp, preserving other drawings
    // and whiteboards, even on hosts without grouped undo.
    pub(super) fn erase_stamp(&self, s: &mut StreamControlState) -> Result<()> {
        while let Some(Editing {
            edit: Edit::Stamp(lines),
            direction: Direction::Undo,
            remaining,
            ..
        }) = &s.annotation.editing
        {
            let pending = s.annotation.pending.len();
            if pending >= WINDOW || pending >= *remaining {
                break;
            }
            let index = lines.len() - remaining + pending;
            let op = Op::Erase(stroke_id(&lines[index]));
            if let Err(e) = self.send_op(s, op, Pending::Edit) {
                s.annotation.uncertain(e.to_string());
                return Err(e);
            }
        }
        Ok(())
    }
}
