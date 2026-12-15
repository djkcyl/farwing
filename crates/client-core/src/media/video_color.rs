//! Presentation of received color-space metadata.

pub use farwing_net::video_color::{HdrMetadata, VideoColorSpace};

impl From<VideoColorSpace> for RenderColor {
    fn from(color: VideoColorSpace) -> Self {
        RenderColor {
            matrix: match color.matrix {
                0 => ColorMatrix::Identity,
                1 => ColorMatrix::Bt709,
                9 => ColorMatrix::Bt2020,
                // Use BT.601 for unspecified/other matrices.
                _ => ColorMatrix::Bt601,
            },
            full_range: color.range == 2,
            hdr_peak_nits: (color.transfer == 16)
                .then(|| color.hdr_metadata.map_or(1000, |meta| meta.max_luminance)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMatrix {
    #[default]
    Bt601,
    Bt709,
    Bt2020,
    /// matrix_coefficients 0: the planes are G, B and R (the lossless
    /// stream), shown as they are.
    Identity,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderColor {
    pub matrix: ColorMatrix,
    pub full_range: bool,
    /// SMPTE ST 2084 (PQ), as produced by the Windows HDR capture path.
    /// None means SDR, including ordinary 10-bit SDR fixtures.
    pub hdr_peak_nits: Option<u16>,
}

impl RenderColor {
    /// Affine YUV->RGB rows, for normalized NV12 or high-aligned P010 samples.

    pub fn transform(self, bit_depth: u8) -> [[f32; 4]; 3] {
        let (sample_scale, black, luma_span, center, chroma_span) =
            match (bit_depth, self.full_range) {
                (10, true) => (65_535.0 / 64.0, 0.0, 1023.0, 512.0, 1023.0),
                (10, false) => (65_535.0 / 64.0, 64.0, 876.0, 512.0, 896.0),
                (_, true) => (255.0, 0.0, 255.0, 128.0, 255.0),
                (_, false) => (255.0, 16.0, 219.0, 128.0, 224.0),
            };
        let (kr, kb) = match self.matrix {
            ColorMatrix::Bt601 => (0.299, 0.114),
            ColorMatrix::Bt709 => (0.2126, 0.0722),
            ColorMatrix::Bt2020 => (0.2627, 0.0593),
            ColorMatrix::Identity => {
                // R from the V plane, G from Y, B from U, each at the luma scale.
                let scale = sample_scale / luma_span;
                let offset = -black / luma_span;
                return [
                    [0.0, 0.0, scale, offset],
                    [scale, 0.0, 0.0, offset],
                    [0.0, scale, 0.0, offset],
                ];
            }
        };
        let kg = 1.0 - kr - kb;
        let red_cr = 2.0 * (1.0 - kr);
        let blue_cb = 2.0 * (1.0 - kb);
        let green_cb = -2.0 * kb * (1.0 - kb) / kg;
        let green_cr = -2.0 * kr * (1.0 - kr) / kg;
        let y = sample_scale / luma_span;
        let c = sample_scale / chroma_span;
        let y_offset = -black / luma_span;
        let c_offset = -center / chroma_span;
        [
            [y, 0.0, red_cr * c, y_offset + red_cr * c_offset],
            [
                y,
                green_cb * c,
                green_cr * c,
                y_offset + (green_cb + green_cr) * c_offset,
            ],
            [y, blue_cb * c, 0.0, y_offset + blue_cb * c_offset],
        ]
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn the_lossless_planes_are_shown_as_they_are() {
        let color = RenderColor::from(VideoColorSpace {
            primaries: 1,
            transfer: 13,
            matrix: 0,
            range: 2,
            hdr_metadata: None,
        });
        assert_eq!(color.matrix, ColorMatrix::Identity);
        let rows = color.transform(8);
        // An AYUV sample (Y, U, V) = (G, B, R) of an 8-bit pixel.
        let (r, g, b) = (200.0 / 255.0, 30.0 / 255.0, 117.0 / 255.0);
        let sample = [g, b, r, 1.0];
        let apply = |row: [f32; 4]| row.iter().zip(sample).map(|(a, b)| a * b).sum::<f32>();
        for (out, want) in rows.into_iter().map(apply).zip([r, g, b]) {
            assert!((out - want).abs() < 1e-6, "{out} {want}");
        }
    }
}
