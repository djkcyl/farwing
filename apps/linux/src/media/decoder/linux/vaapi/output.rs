//! Cropped, pitched VA surface readback.
use farwing_libva_sys::{VA_FOURCC_NV12, VAImage};

use super::DecodeError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VisibleRect {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) fn pack_planes<'a>(
    byte_count: usize,
    image: &VAImage,
    rect: VisibleRect,
    mut read_row: impl FnMut(usize, usize) -> &'a [u8],
) -> Result<Vec<u8>, DecodeError> {
    let invalid = DecodeError::HardwareFailure;
    if image.format.fourcc != VA_FOURCC_NV12
        || image.num_planes != 2
        || rect.width == 0
        || rect.height == 0
        || (rect.x | rect.y) & 1 != 0
        || rect
            .x
            .checked_add(rect.width)
            .is_none_or(|end| end > u32::from(image.width))
        || rect
            .y
            .checked_add(rect.height)
            .is_none_or(|end| end > u32::from(image.height))
    {
        return Err(invalid);
    }
    let (x, y, width, height) = (
        rect.x as usize,
        rect.y as usize,
        rect.width as usize,
        rect.height as usize,
    );
    // Validate both source planes before copying; pitches, offsets and byte
    // count are supplied by the driver and need not be tightly packed.
    let region = |plane: usize, first_row: usize, width: usize, rows: usize| {
        let stride = image.pitches[plane] as usize;
        if stride < x + width {
            return None;
        }
        let start = first_row
            .checked_mul(stride)?
            .checked_add(image.offsets[plane] as usize)?
            .checked_add(x)?;
        let end = (rows - 1)
            .checked_mul(stride)?
            .checked_add(start)?
            .checked_add(width)?;
        (end <= byte_count).then_some((start, stride))
    };
    // AV1 metadata may crop a single luma pixel; the corresponding UV sample
    // still occupies a complete pair on the last row and column.
    let pitch = width.next_multiple_of(2);
    let uv_rows = height.div_ceil(2);
    let (y_start, y_stride) = region(0, y, width, height).ok_or(invalid.clone())?;
    let (uv_start, uv_stride) = region(1, y / 2, pitch, uv_rows).ok_or(invalid)?;
    let len = pitch
        .checked_mul(height + uv_rows)
        .ok_or(DecodeError::HardwareFailure)?;
    let mut packed = Vec::new();
    packed
        .try_reserve_exact(len)
        .map_err(|_| DecodeError::Backend)?;
    for (start, stride, rows, samples) in [
        (y_start, y_stride, height, width),
        (uv_start, uv_stride, uv_rows, pitch),
    ] {
        for row in 0..rows {
            let at = start + row * stride;
            packed.extend_from_slice(read_row(at, samples));
            if samples != pitch {
                packed.push(0);
            }
        }
    }
    Ok(packed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cropped_pitched_nv12_reads_both_plane_origins() {
        let mut info = VAImage {
            width: 6,
            height: 4,
            num_planes: 2,
            pitches: [8, 8, 0],
            offsets: [5, 45, 0],
            ..VAImage::default()
        };
        info.format.fourcc = VA_FOURCC_NV12;
        let mut data = [0xee; 64];
        data[23..25].copy_from_slice(&[22, 23]);
        data[31..33].copy_from_slice(&[32, 33]);
        data[55..57].copy_from_slice(&[122, 123]);
        let rect = VisibleRect {
            x: 2,
            y: 2,
            width: 2,
            height: 2,
        };
        let pack = |bytes: &[u8], info: &VAImage, rect| {
            pack_planes(bytes.len(), info, rect, |start, width| {
                &bytes[start..start + width]
            })
        };
        assert_eq!(
            pack(&data, &info, rect).unwrap(),
            [22, 23, 32, 33, 122, 123]
        );
        assert_eq!(
            pack(&data[..56], &info, rect),
            Err(DecodeError::HardwareFailure)
        );
        info.pitches[1] = 3;
        assert_eq!(pack(&data, &info, rect), Err(DecodeError::HardwareFailure));
        info.pitches[1] = 8;
        data[25] = 24;
        data[57..59].copy_from_slice(&[124, 125]);
        let odd = VisibleRect {
            width: 3,
            height: 1,
            ..rect
        };
        assert_eq!(
            pack(&data, &info, odd).unwrap(),
            [22, 23, 24, 0, 122, 123, 124, 125]
        );
        assert_eq!(
            pack(&data[..58], &info, odd),
            Err(DecodeError::HardwareFailure)
        );
    }
}
