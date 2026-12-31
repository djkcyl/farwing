// SPDX-License-Identifier: LGPL-2.1-or-later
//! AV1 Main, 8-bit 4:2:0. A temporal unit may refresh hidden references but
//! has only one presentation timestamp.
mod parameters;

use super::{
    DecodeError, Frame,
    abi::*,
    check_cancel,
    display::{AV1, Parameters, Pool},
    output::VisibleRect,
};
use bytes::Bytes;
use farwing_codec::syntax::av1::{obu::Units, syntax::*, visible};
use farwing_libva_sys::{VA_INVALID_ID, VA_SLICE_DATA_FLAG_ALL};
use std::sync::atomic::AtomicBool;

// Eight prediction slots plus one reconstruction surface. Readback is synchronous.
const SURFACES: usize = 9;

pub(crate) struct Session {
    pool: Option<Pool>,
    parser: Parser,
    refs: [VASurfaceID; 8],
    visible: Option<(u32, u32)>,
}

impl Session {
    pub(super) fn open(width: u32, height: u32, parameters: Bytes) -> Result<Self, DecodeError> {
        let mut parser = Parser::default();
        if AccessUnit::new(&parameters)?
            .next_picture(&mut parser, &AtomicBool::new(false))?
            .is_some()
        {
            return Err(DecodeError::InvalidInput);
        }
        let size = parser
            .sequence_header
            .as_ref()
            .map_or((width, height), |s| {
                (
                    u32::from(s.max_frame_width_minus_1) + 1,
                    u32::from(s.max_frame_height_minus_1) + 1,
                )
            });
        Ok(Self {
            pool: Some(Pool::open(&AV1, size, SURFACES)?),
            parser,
            refs: [VA_INVALID_ID; 8],
            visible: visible::declared(&parameters).flatten(),
        })
    }

    pub(super) fn reset(&mut self) {
        // A cutover can supply the sequence out of band and only the key picture in-band.
        let sequence = self.parser.sequence_header.take();
        self.parser = Parser::default();
        self.parser.sequence_header = sequence;
        self.refs.fill(VA_INVALID_ID);
    }

    pub(super) fn decode(
        &mut self,
        data: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Option<Frame>, DecodeError> {
        check_cancel(cancel)?;
        let sequence = self.parser.sequence_header.clone();
        let result = self.decode_unit(data, cancel);
        if let Err(error) = &result {
            self.reset();
            self.parser.sequence_header = sequence;
            if *error == DecodeError::HardwareFailure {
                self.pool = None;
            }
        }
        result
    }

    fn decode_unit(
        &mut self,
        data: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Option<Frame>, DecodeError> {
        let mut unit = AccessUnit::new(data)?;
        let visible = visible::declared(data).unwrap_or(self.visible);
        let mut output = None;
        while let Some(picture) = unit.next_picture(&mut self.parser, cancel)? {
            let h = &picture.header;
            let show = h.show_existing_frame || h.show_frame;
            if show && output.is_some() {
                return Err(DecodeError::Unsupported);
            }
            // Frame IDs and resilient order hints can invalidate individual slots.
            for (i, surface) in self.refs.iter_mut().enumerate() {
                if !self.parser.reference_is_valid(i) {
                    *surface = VA_INVALID_ID;
                }
            }
            let surface = if h.show_existing_frame {
                let surface = self.refs[usize::from(h.frame_to_show_map_idx)];
                if surface == VA_INVALID_ID {
                    return Err(DecodeError::NeedKeyframe);
                }
                surface
            } else {
                self.submit(&picture, data, cancel)?
            };
            if show {
                let pool = self.pool.as_ref().ok_or(DecodeError::HardwareFailure)?;
                output = Some(pool.read(surface, picture.visible_rect(visible), cancel)?);
            }
            check_cancel(cancel)?;
            self.parser
                .ref_frame_update(h)
                .map_err(|_| DecodeError::NeedKeyframe)?;
            for (i, slot) in self.refs.iter_mut().enumerate() {
                if h.refresh_frame_flags & (1 << i) != 0 {
                    *slot = surface;
                }
            }
        }
        self.visible = visible;
        Ok(output)
    }

    fn submit(
        &mut self,
        picture: &Picture,
        data: &[u8],
        cancel: &AtomicBool,
    ) -> Result<VASurfaceID, DecodeError> {
        let h = &picture.header;
        let size = (h.upscaled_width, h.frame_height);
        let rebuild = self
            .pool
            .as_ref()
            .is_none_or(|pool| !pool.supports(&AV1, size, SURFACES));
        if h.frame_type != FrameType::KeyFrame && (rebuild || self.refs == [VA_INVALID_ID; 8]) {
            return Err(DecodeError::NeedKeyframe);
        }
        if !h.frame_is_intra
            && h.ref_frame_idx
                .iter()
                .any(|&i| self.refs[usize::from(i)] == VA_INVALID_ID)
        {
            return Err(DecodeError::NeedKeyframe);
        }
        if rebuild {
            check_cancel(cancel)?;
            self.refs.fill(VA_INVALID_ID);
            self.pool = None;
            self.pool = Some(Pool::open(&AV1, size, SURFACES)?);
        }
        let pool = self.pool.as_mut().ok_or(DecodeError::HardwareFailure)?;
        let surface = pool
            .surfaces
            .iter()
            .copied()
            .find(|id| !self.refs.contains(id))
            .ok_or(DecodeError::HardwareFailure)?;
        let sequence = self
            .parser
            .sequence_header
            .as_ref()
            .ok_or(DecodeError::NeedKeyframe)?;
        let params = parameters::picture(sequence, h, surface, self.refs);
        pool.submit(
            surface,
            Parameters::Av1(&params, &picture.tiles, data),
            cancel,
        )?;
        Ok(surface)
    }
}

struct Picture {
    header: FrameHeaderObu,
    tiles: Vec<VASliceParameterBufferAV1>,
}

impl Picture {
    fn visible_rect(&self, declared: Option<(u32, u32)>) -> VisibleRect {
        let (width, height) = visible::clamp(
            declared,
            (self.header.upscaled_width, self.header.frame_height),
        );
        VisibleRect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }
}

struct AccessUnit<'a> {
    units: Units<'a>,
    end: usize,
}

impl<'a> AccessUnit<'a> {
    fn new(data: &'a [u8]) -> Result<Self, DecodeError> {
        Ok(Self {
            units: Units::new(data).map_err(|_| DecodeError::InvalidInput)?,
            end: 0,
        })
    }

    fn next_picture(
        &mut self,
        parser: &mut Parser,
        cancel: &AtomicBool,
    ) -> Result<Option<Picture>, DecodeError> {
        let mut picture = None;
        for unit in self.units.by_ref() {
            check_cancel(cancel)?;
            let unit = unit.map_err(|_| DecodeError::NeedKeyframe)?;
            self.end += unit.bytes.len();
            if unit.spatial_id != 0 || unit.temporal_id != 0 {
                return Err(DecodeError::Unsupported);
            }
            let obu = parser
                .read_obu(unit.bytes)
                .map_err(|_| DecodeError::NeedKeyframe)?;
            let parsed =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parser.parse_obu(obu)))
                    .map_err(|_| DecodeError::NeedKeyframe)?
                    .map_err(|_| DecodeError::NeedKeyframe)?;
            let (new_header, group) = match parsed {
                ParsedObu::SequenceHeader(s) => {
                    if picture.is_some() {
                        return Err(DecodeError::NeedKeyframe);
                    }
                    let color = &s.color_config;
                    if s.seq_profile != Profile::Profile0
                        || s.bit_depth != BitDepth::Depth8
                        || color.mono_chrome
                        || !color.subsampling_x
                        || !color.subsampling_y
                    {
                        return Err(DecodeError::Unsupported);
                    }
                    *parser = Parser::default();
                    parser.sequence_header = Some(s);
                    continue;
                }
                ParsedObu::Frame(f) => (Some(f.header), Some(f.tile_group)),
                ParsedObu::FrameHeader(h) => (Some(h), None),
                ParsedObu::TileGroup(g) => (None, Some(g)),
                ParsedObu::TileList => return Err(DecodeError::Unsupported),
                _ => continue,
            };
            if let Some(h) = new_header {
                // Film grain requires a second, distinct display surface per reference.
                if h.film_grain_params.apply_grain {
                    return Err(DecodeError::Unsupported);
                }
                if picture.is_some() {
                    return Err(DecodeError::NeedKeyframe);
                }
                picture = Some(Picture {
                    header: h,
                    tiles: Vec::new(),
                });
            }
            let current = picture.as_mut().ok_or(DecodeError::NeedKeyframe)?;
            if current.header.show_existing_frame {
                return Ok(picture);
            }
            if let Some(group) = group {
                // The parser validates tile order, lengths and the 256-tile limit. Its offsets
                // start after the frame header in a combined OBU, or at the standalone group.
                let base = self.end - group.obu.as_ref().len();
                for tile in group.tiles {
                    current.tiles.push(VASliceParameterBufferAV1 {
                        slice_data_offset: base as u32 + tile.tile_offset,
                        slice_data_size: tile.tile_size,
                        slice_data_flag: VA_SLICE_DATA_FLAG_ALL,
                        tile_row: tile.tile_row as u16,
                        tile_column: tile.tile_col as u16,
                        tg_start: group.tg_start as u16,
                        tg_end: group.tg_end as u16,
                        ..Default::default()
                    });
                }
                let layout = &current.header.tile_info;
                if current.tiles.len() == (layout.tile_cols * layout.tile_rows) as usize {
                    return Ok(picture);
                }
            }
        }
        if picture.is_some() {
            return Err(DecodeError::NeedKeyframe);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submission(data: &[u8]) -> (Picture, VADecPictureParameterBufferAV1) {
        let mut parser = Parser::default();
        let mut unit = AccessUnit::new(data).unwrap();
        let picture = unit
            .next_picture(&mut parser, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let params = parameters::picture(
            parser.sequence_header.as_ref().unwrap(),
            &picture.header,
            17,
            [VA_INVALID_ID; 8],
        );
        (picture, params)
    }

    #[test]
    fn combined_frame_separates_coded_size_from_odd_visible_size() {
        let data = visible::declare(fixture!("matrix/av1_8_1280x720.obu").to_vec(), (1269, 715));
        let (picture, params) = submission(&data);
        assert_eq!(
            (params.frame_width_minus1, params.frame_height_minus1),
            (1279, 719)
        );
        assert_eq!(
            picture.visible_rect(visible::declared(&data).flatten()),
            VisibleRect {
                x: 0,
                y: 0,
                width: 1269,
                height: 715
            }
        );
        assert_eq!(
            (
                params.base_qindex,
                params.filter_level,
                params.cdef_y_strengths[1]
            ),
            (147, [19, 19], 16)
        );
        assert_eq!(picture.tiles.len(), 1);
        let tile = picture.tiles[0];
        assert_eq!((tile.slice_data_offset, tile.slice_data_size), (46, 189));
    }

    #[test]
    fn separate_tile_group_excludes_obu_header_alignment_and_tile_length() {
        let data = fixture!("matrix/av1_8_3840x2160.obu");
        let (picture, params) = submission(data);
        assert_eq!(
            (
                params.tile_cols,
                params.tile_rows,
                params.height_in_sbs_minus_1[0]
            ),
            (1, 2, 16)
        );
        // The 4K fixture has a 27-byte frame header, then a standalone tile group
        // with a four-byte LEB128 size, one alignment byte and a LE32 size minus one.
        let tiles: Vec<_> = picture
            .tiles
            .iter()
            .map(|t| {
                (
                    t.tile_row,
                    t.tile_column,
                    t.tg_start,
                    t.tg_end,
                    t.slice_data_offset,
                    t.slice_data_size,
                )
            })
            .collect();
        assert_eq!(tiles, [(0, 0, 0, 1, 58, 165), (1, 0, 0, 1, 223, 141)]);
        let mut missing = AccessUnit::new(&data[..48]).unwrap();
        assert!(matches!(
            missing.next_picture(&mut Parser::default(), &AtomicBool::new(false)),
            Err(DecodeError::NeedKeyframe)
        ));
    }

    #[test]
    fn incompatible_sequences_are_rejected_before_submission() {
        for data in [
            fixture!("matrix/av1_10_1280x720.obu").as_slice(),
            fixture!("matrix/av1_444_8_1280x720.obu").as_slice(),
        ] {
            let mut unit = AccessUnit::new(data).unwrap();
            assert!(matches!(
                unit.next_picture(&mut Parser::default(), &AtomicBool::new(false)),
                Err(DecodeError::Unsupported)
            ));
        }
    }
}
