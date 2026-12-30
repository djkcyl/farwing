//! Decode once, then switch drawing styles locally. Only Picture sends pixels.
use super::trace::{self, Failure};
use crate::protocol::annotation::{MAX_PICTURE_BYTES, MAX_PICTURE_SIDE};
use egui::{Pos2, Vec2, vec2};
use image::{DynamicImage, ImageDecoder, ImageFormat, RgbaImage};
use std::{io::Cursor, path::Path};

mod color;
mod outline;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    Ink,
    Outline,
    Color,
    Picture,
}

#[derive(Clone, Copy)]
pub(super) struct Brush {
    pub rgba: [u8; 4],
    pub diameter: f32,
}

pub(super) struct Mark {
    pub points: Vec<Pos2>,
    pub brush: Option<Brush>,
}

pub(super) struct Artwork {
    pub size: Vec2,
    pub preferred: Mode,
    pub ink: Vec<Mark>,
    pub outline: Vec<Mark>,
    pub color: Vec<Mark>,
    pub painted: RgbaImage,
    pub picture: RgbaImage,
    pub encoded: bytes::Bytes,
}

impl Artwork {
    pub fn marks(&self, mode: Mode) -> &[Mark] {
        match mode {
            Mode::Ink => &self.ink,
            Mode::Outline => &self.outline,
            Mode::Color => &self.color,
            Mode::Picture => &[],
        }
    }
}

pub(super) fn load(path: &Path) -> Result<Artwork, Failure> {
    let file = std::fs::File::open(path).map_err(|_| Failure::Image)?;
    let meta = file.metadata().map_err(|_| Failure::Image)?;
    if !meta.is_file() || meta.len() > 32 * 1024 * 1024 {
        return Err(Failure::Image);
    }
    let mut reader = image::ImageReader::new(std::io::BufReader::new(file))
        .with_guessed_format()
        .map_err(|_| Failure::Image)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(|_| Failure::Image)?;
    limits
        .reserve(decoder.total_bytes())
        .map_err(|_| Failure::Image)?;
    let orientation = decoder.orientation().map_err(|_| Failure::Image)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|_| Failure::Image)?;
    image.apply_orientation(orientation);
    prepare(image)
}

fn prepare(image: DynamicImage) -> Result<Artwork, Failure> {
    let picture = if image.width().max(image.height()) > MAX_PICTURE_SIDE {
        image.thumbnail(MAX_PICTURE_SIDE, MAX_PICTURE_SIDE)
    } else {
        image
    };
    let image = if picture.width().max(picture.height()) > 1280 {
        picture.thumbnail(1280, 1280)
    } else {
        picture.clone()
    };
    let rgba = image.to_rgba8();
    let size = vec2(rgba.width() as f32, rgba.height() as f32);
    let mut blank = true;
    let mut neutral = 0;
    for p in rgba.pixels() {
        if p[3] > 0 {
            blank = false;
        }
        if p[3] < 32 || p.0[..3].iter().all(|&x| x < 48) || p.0[..3].iter().all(|&x| x > 207) {
            neutral += 1;
        }
    }
    if blank {
        return Err(Failure::Empty);
    }
    let paper = neutral as f32 > size.x * size.y * 0.91;
    let ink = trace::trace(&rgba)
        .map(|t| {
            t.paths
                .into_iter()
                .map(|points| Mark {
                    points,
                    brush: None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let outline = outline::lines(&image, size)?;
    let color = color::paint(&image, size, &outline);
    let preferred = if paper && !ink.is_empty() {
        Mode::Ink
    } else if !color.is_empty() {
        Mode::Color
    } else if !outline.is_empty() {
        Mode::Outline
    } else {
        return Err(Failure::Empty);
    };
    let (picture, encoded) = encode(picture, paper)?;
    let painted = color::preview(size, &color);
    Ok(Artwork {
        size,
        preferred,
        ink,
        outline,
        color,
        painted,
        picture,
        encoded,
    })
}

// Re-encode only display pixels, never the source file, paths or metadata.
// Lossless PNG preserves transparency. Large photographs use bounded JPEG.
fn encode(mut image: DynamicImage, paper: bool) -> Result<(RgbaImage, bytes::Bytes), Failure> {
    let alpha = image.color().has_alpha() && image.to_rgba8().pixels().any(|p| p[3] != 255);
    loop {
        let mut data = Vec::new();
        if alpha || paper || image.width() * image.height() <= MAX_PICTURE_BYTES as u32 / 4 {
            image
                .write_to(&mut Cursor::new(&mut data), ImageFormat::Png)
                .map_err(|_| Failure::Image)?;
        } else {
            let rgb = image.to_rgb8();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, 90)
                .encode_image(&rgb)
                .map_err(|_| Failure::Image)?;
        }
        if data.len() <= MAX_PICTURE_BYTES {
            return Ok((image.into_rgba8(), data.into()));
        }
        let next = image.width().max(image.height()) * 3 / 4;
        image = image.thumbnail(next, next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::stream_control::annotation::{MAX_POINTS, MAX_STROKES};
    use image::Rgba;

    #[test]
    fn equal_brightness_but_different_colors_still_have_an_outline() {
        let photo = RgbaImage::from_fn(200, 120, |x, _| {
            Rgba(if x < 100 {
                [160, 0, 0, 255]
            } else {
                [0, 82, 0, 255]
            })
        });
        let art = prepare(photo.into()).unwrap();
        assert_eq!(art.preferred, Mode::Color);
        assert!(
            art.outline
                .iter()
                .any(|m| m.points.len() > 30 && m.points.iter().all(|p| (p.x - 100.).abs() < 3.))
        );
        let colors: Vec<_> = art.color.iter().map(|m| m.brush.unwrap().rgba).collect();
        assert!(colors.contains(&[160, 0, 0, 255]));
        assert!(colors.contains(&[0, 82, 0, 255]));
    }

    #[test]
    fn a_photo_is_simplified_into_bounded_brushwork_with_local_colors() {
        let mut seed = 456u32;
        let photo = RgbaImage::from_fn(510, 340, |_, _| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let [_, r, g, b] = seed.to_le_bytes();
            Rgba([r, g, b, 255])
        });
        let art = prepare(photo.into()).unwrap();
        assert_eq!(art.preferred, Mode::Color);
        assert!(art.color.len() > 100);
        for lines in [&art.color, &art.outline] {
            assert!(!lines.is_empty() && lines.len() <= MAX_STROKES);
            assert!(lines.iter().map(|l| l.points.len()).sum::<usize>() <= MAX_POINTS);
            assert!(lines.iter().all(|l| {
                !l.points.is_empty()
                    && l.points
                        .iter()
                        .all(|p| p.x >= 0. && p.y >= 0. && p.x <= art.size.x && p.y <= art.size.y)
            }));
        }
        assert!(art.encoded.len() <= MAX_PICTURE_BYTES);
        assert_eq!(
            image::guess_format(&art.encoded).unwrap(),
            ImageFormat::Jpeg
        );
    }

    #[test]
    fn transparent_paper_does_not_join_separate_marks_and_png_keeps_alpha() {
        let picture = RgbaImage::from_fn(100, 60, |x, y| {
            Rgba(if (25..28).contains(&y) && (x < 25 || x > 75) {
                [10, 10, 10, 208]
            } else {
                [0, 0, 0, 0]
            })
        });
        let art = prepare(picture.clone().into()).unwrap();
        assert_eq!(art.preferred, Mode::Ink);
        assert_eq!(art.ink.len(), 2);
        for m in &art.color {
            assert!(m.points.iter().all(|p| p.x < 40.) || m.points.iter().all(|p| p.x > 60.));
        }
        assert_eq!(image::guess_format(&art.encoded).unwrap(), ImageFormat::Png);
        assert_eq!(
            image::load_from_memory(&art.encoded).unwrap().to_rgba8(),
            picture
        );
    }

    #[test]
    fn small_color_originals_survive_without_jpeg_artifacts() {
        let source = RgbaImage::from_fn(90, 60, |x, y| Rgba([x as u8 * 2, y as u8 * 3, 160, 255]));
        let (_, bytes) = encode(source.clone().into(), false).unwrap();
        assert_eq!(image::load_from_memory(&bytes).unwrap().to_rgba8(), source);
    }
    #[test]
    fn high_entropy_alpha_images_shrink_to_one_packet() {
        let mut seed = 123u32;
        let source = RgbaImage::from_fn(670, 532, |_, _| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            Rgba(seed.to_le_bytes())
        });
        let (resized, bytes) = encode(source.into(), false).unwrap();
        assert!(bytes.len() <= MAX_PICTURE_BYTES && resized.width() < 670);
        assert_eq!(image::load_from_memory(&bytes).unwrap().to_rgba8(), resized);
    }
}
