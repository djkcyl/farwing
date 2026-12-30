//! Image placement is opt-in and independent of pen strokes.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PictureSupport {
    Unsupported,
    Disabled,
    Enabled,
}

pub(super) fn support(s: &StreamControlState) -> PictureSupport {
    if !annotation_supported(s)
        || !s.peer_supports(crate::protocol::peer::feature::ANNOTATION_IMAGE)
    {
        PictureSupport::Unsupported
    } else if s.viewer.handshake.annotation_images {
        PictureSupport::Enabled
    } else {
        PictureSupport::Disabled
    }
}

impl Edit {
    fn keep_ink(&mut self) -> bool {
        match self {
            Edit::AddPicture(_) | Edit::RemovePicture(_) => false,
            Edit::Clear(lines, pictures) => {
                pictures.clear();
                !lines.is_empty()
            }
            _ => true,
        }
    }
}

impl Annotation {
    pub(in super::super) fn forget_pictures(&mut self) {
        self.pictures.clear();
        self.undo.retain_mut(Edit::keep_ink);
        self.redo.retain_mut(Edit::keep_ink);
        if let Some(editing) = &mut self.editing
            && !editing.edit.keep_ink()
        {
            self.editing = None;
            self.pending
                .retain(|_, p| !matches!(p.effect, Pending::Edit | Pending::Picture));
        } else {
            // During a mixed clear/undo, revoke only the queued picture
            // requests. The pen portion still needs its own host answer.
            let before = self.pending.len();
            self.pending
                .retain(|_, p| !matches!(p.effect, Pending::Picture));
            if before != self.pending.len() {
                self.finish_edit(before - self.pending.len());
            }
        }
    }
}

impl StreamControlHandle {
    pub fn annotation_picture(
        &self,
        owner: u64,
        screen: i32,
        bounds: [Point; 2],
        data: bytes::Bytes,
        opacity: u8,
    ) -> Result<()> {
        let mut s = lock(&self.shared);
        ensure_ready(&s)?;
        if support(&s) != PictureSupport::Enabled {
            bail!("{}", t().features.annotation_image_disabled);
        }
        if !s.annotation.enabled || s.annotation.busy() || s.annotation.uncertain {
            bail!("{}", t().features.annotation_not_ready);
        }
        if !s.annotation.owners.contains(&owner) || !s.viewer.screens.iter().any(|v| v.id == screen)
        {
            bail!("{}", t().features.annotation_screen_changed);
        }
        if s.annotation.pictures.len() >= ann::MAX_PICTURES {
            bail!("{}", t().features.annotation_image_limit);
        }
        let [min, max] = bounds;
        let picture = ann::Picture {
            id: s.annotation.next_id,
            screen,
            left: min.x,
            top: min.y,
            right: max.x,
            bottom: max.y,
            data,
            opacity: u32::from(opacity),
        };
        if !picture.valid() {
            bail!("{}", t().features.annotation_invalid_parameters);
        }
        s.annotation.next_id = picture
            .id
            .checked_add(1)
            .ok_or_else(|| anyhow!("{}", t().features.annotation_ids_exhausted))?;
        self.edit_annotation(&mut s, Edit::AddPicture(picture), Direction::Forward)
    }

    pub fn annotation_erase_picture(&self, screen: i32, point: Point) -> Result<()> {
        let mut s = lock(&self.shared);
        if s.annotation.uncertain {
            bail!("{}", t().features.annotation_strokes_unconfirmed);
        }
        if let Some(picture) = s
            .annotation
            .pictures
            .iter()
            .rev()
            .find(|p| {
                p.screen == screen
                    && (p.left..=p.right).contains(&point.x)
                    && (p.top..=p.bottom).contains(&point.y)
            })
            .cloned()
        {
            self.edit_annotation(&mut s, Edit::RemovePicture(picture), Direction::Forward)?;
        }
        Ok(())
    }
}
