//! Minimal analytical anti-aliased glyph rasterizer implementing the exact
//! `vello_cpu` API surface used by `epaint 0.36` for outline glyph rasterization.
//! Replaces the 840 KB multi-ISA `vello_cpu` + `vello_common` + `fearless_simd`
//! + `kurbo` + `peniko` + `guillotiere` stack with zero `unsafe` code.
#![forbid(unsafe_code)]

pub mod color {
    use core::marker::PhantomData;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Srgb;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct OpaqueColor<CS> {
        pub components: [f32; 3],
        _cs: PhantomData<CS>,
    }

    impl OpaqueColor<Srgb> {
        pub const WHITE: Self = Self {
            components: [1.0, 1.0, 1.0],
            _cs: PhantomData,
        };
        pub const BLACK: Self = Self {
            components: [0.0, 0.0, 0.0],
            _cs: PhantomData,
        };

        pub const fn from_rgb8(r: u8, g: u8, b: u8) -> Self {
            Self {
                components: [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0],
                _cs: PhantomData,
            }
        }
    }
}

pub mod kurbo {
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Rect {
        pub x0: f64,
        pub y0: f64,
        pub x1: f64,
        pub y1: f64,
    }

    impl Rect {
        pub const ZERO: Self = Self {
            x0: 0.0,
            y0: 0.0,
            x1: 0.0,
            y1: 0.0,
        };

        #[inline]
        pub fn expand(&self) -> Self {
            Self {
                x0: self.x0.floor(),
                y0: self.y0.floor(),
                x1: self.x1.ceil(),
                y1: self.y1.ceil(),
            }
        }

        #[inline]
        pub fn width(&self) -> f64 {
            self.x1 - self.x0
        }

        #[inline]
        pub fn height(&self) -> f64 {
            self.y1 - self.y0
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Affine {
        pub tx: f64,
        pub ty: f64,
    }

    impl Default for Affine {
        fn default() -> Self {
            Self { tx: 0.0, ty: 0.0 }
        }
    }

    impl Affine {
        #[inline]
        pub const fn translate(delta: (f64, f64)) -> Self {
            Self {
                tx: delta.0,
                ty: delta.1,
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum PathCmd {
        MoveTo(f64, f64),
        LineTo(f64, f64),
        QuadTo(f64, f64, f64, f64),
        CurveTo(f64, f64, f64, f64, f64, f64),
        Close,
    }

    #[derive(Clone, Debug, Default)]
    pub struct BezPath {
        pub(crate) cmds: Vec<PathCmd>,
    }

    impl BezPath {
        pub fn new() -> Self {
            Self { cmds: Vec::new() }
        }

        pub fn move_to(&mut self, p: (f64, f64)) {
            self.cmds.push(PathCmd::MoveTo(p.0, p.1));
        }

        pub fn line_to(&mut self, p: (f64, f64)) {
            self.cmds.push(PathCmd::LineTo(p.0, p.1));
        }

        pub fn quad_to(&mut self, c: (f64, f64), p: (f64, f64)) {
            self.cmds.push(PathCmd::QuadTo(c.0, c.1, p.0, p.1));
        }

        pub fn curve_to(&mut self, c0: (f64, f64), c1: (f64, f64), p: (f64, f64)) {
            self.cmds
                .push(PathCmd::CurveTo(c0.0, c0.1, c1.0, c1.1, p.0, p.1));
        }

        pub fn close_path(&mut self) {
            self.cmds.push(PathCmd::Close);
        }

        pub fn control_box(&self) -> Rect {
            let mut x0 = f64::INFINITY;
            let mut y0 = f64::INFINITY;
            let mut x1 = f64::NEG_INFINITY;
            let mut y1 = f64::NEG_INFINITY;
            let mut include = |x: f64, y: f64| {
                if x < x0 {
                    x0 = x;
                }
                if x > x1 {
                    x1 = x;
                }
                if y < y0 {
                    y0 = y;
                }
                if y > y1 {
                    y1 = y;
                }
            };
            for &cmd in &self.cmds {
                match cmd {
                    PathCmd::MoveTo(x, y) | PathCmd::LineTo(x, y) => include(x, y),
                    PathCmd::QuadTo(cx, cy, x, y) => {
                        include(cx, cy);
                        include(x, y);
                    }
                    PathCmd::CurveTo(c0x, c0y, c1x, c1y, x, y) => {
                        include(c0x, c0y);
                        include(c1x, c1y);
                        include(x, y);
                    }
                    PathCmd::Close => {}
                }
            }
            if !x0.is_finite() {
                Rect::ZERO
            } else {
                Rect { x0, y0, x1, y1 }
            }
        }
    }
}

use color::{OpaqueColor, Srgb};
use kurbo::{Affine, BezPath, PathCmd};

#[derive(Clone, Debug, Default)]
pub struct Resources;

impl Resources {
    #[inline]
    pub const fn new() -> Self {
        Self
    }
}

#[derive(Clone, Debug)]
pub struct Pixmap {
    width: u16,
    height: u16,
    rgba: Vec<u8>,
}

impl Pixmap {
    pub fn new(width: u16, height: u16) -> Self {
        let len = usize::from(width) * usize::from(height) * 4;
        Self {
            width,
            height,
            rgba: vec![0u8; len],
        }
    }

    #[inline]
    pub fn data_as_u8_slice(&self) -> &[u8] {
        &self.rgba
    }
}

pub struct RenderContext {
    width: usize,
    height: usize,
    transform: Affine,
    paint: [f32; 3],
    // Differential area-coverage buffer: (width + 1) * height.
    cov: Vec<f32>,
}

impl RenderContext {
    pub fn new(width: u16, height: u16) -> Self {
        let w = usize::from(width);
        let h = usize::from(height);
        Self {
            width: w,
            height: h,
            transform: Affine::default(),
            paint: [1.0, 1.0, 1.0],
            cov: vec![0.0f32; (w + 1) * h],
        }
    }

    #[inline]
    pub fn set_transform(&mut self, transform: Affine) {
        self.transform = transform;
    }

    #[inline]
    pub fn set_paint(&mut self, paint: OpaqueColor<Srgb>) {
        self.paint = paint.components;
    }

    pub fn fill_path(&mut self, path: &BezPath) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let tx = self.transform.tx;
        let ty = self.transform.ty;
        let mut start = (0.0f64, 0.0f64);
        let mut cur = (0.0f64, 0.0f64);
        let mut open = false;

        for &cmd in &path.cmds {
            match cmd {
                PathCmd::MoveTo(x, y) => {
                    if open && (cur.0 != start.0 || cur.1 != start.1) {
                        self.add_line(cur.0, cur.1, start.0, start.1);
                    }
                    let p = (x + tx, y + ty);
                    start = p;
                    cur = p;
                    open = true;
                }
                PathCmd::LineTo(x, y) => {
                    let p = (x + tx, y + ty);
                    self.add_line(cur.0, cur.1, p.0, p.1);
                    cur = p;
                    open = true;
                }
                PathCmd::QuadTo(cx, cy, x, y) => {
                    let p0 = cur;
                    let p1 = (cx + tx, cy + ty);
                    let p2 = (x + tx, y + ty);
                    self.add_quad(p0, p1, p2);
                    cur = p2;
                    open = true;
                }
                PathCmd::CurveTo(c0x, c0y, c1x, c1y, x, y) => {
                    let p0 = cur;
                    let p1 = (c0x + tx, c0y + ty);
                    let p2 = (c1x + tx, c1y + ty);
                    let p3 = (x + tx, y + ty);
                    self.add_cubic(p0, p1, p2, p3);
                    cur = p3;
                    open = true;
                }
                PathCmd::Close => {
                    if open && (cur.0 != start.0 || cur.1 != start.1) {
                        self.add_line(cur.0, cur.1, start.0, start.1);
                    }
                    cur = start;
                    open = false;
                }
            }
        }
        if open && (cur.0 != start.0 || cur.1 != start.1) {
            self.add_line(cur.0, cur.1, start.0, start.1);
        }
    }

    pub fn render(&self, dest: &mut Pixmap, _resources: &mut Resources) {
        let w = self.width.min(usize::from(dest.width));
        let h = self.height.min(usize::from(dest.height));
        let stride = self.width + 1;
        let dst_w = usize::from(dest.width);
        let [pr, pg, pb] = self.paint;
        for y in 0..h {
            let row = &self.cov[y * stride..y * stride + w];
            let mut acc = 0.0f32;
            let out_row = &mut dest.rgba[y * dst_w * 4..(y * dst_w + w) * 4];
            for (x, &delta) in row.iter().enumerate() {
                acc += delta;
                let alpha = acc.abs().min(1.0);
                let a = (alpha * 255.0 + 0.5) as u8;
                let o = x * 4;
                if pr == 1.0 && pg == 1.0 && pb == 1.0 {
                    out_row[o] = a;
                    out_row[o + 1] = a;
                    out_row[o + 2] = a;
                    out_row[o + 3] = a;
                } else {
                    out_row[o] = (alpha * pr * 255.0 + 0.5) as u8;
                    out_row[o + 1] = (alpha * pg * 255.0 + 0.5) as u8;
                    out_row[o + 2] = (alpha * pb * 255.0 + 0.5) as u8;
                    out_row[o + 3] = a;
                }
            }
        }
    }

    fn add_quad(&mut self, p0: (f64, f64), p1: (f64, f64), p2: (f64, f64)) {
        // Wang's formula: flatness tolerance 0.1 px for crisp subpixel curves.
        let ddx = p0.0 - 2.0 * p1.0 + p2.0;
        let ddy = p0.1 - 2.0 * p1.1 + p2.1;
        let err = (ddx * ddx + ddy * ddy).sqrt();
        let steps = ((err * 2.5).sqrt().ceil() as usize).clamp(1, 64);
        let inv = 1.0 / steps as f64;
        let mut prev = p0;
        for i in 1..=steps {
            let t = i as f64 * inv;
            let mt = 1.0 - t;
            let x = mt * mt * p0.0 + 2.0 * mt * t * p1.0 + t * t * p2.0;
            let y = mt * mt * p0.1 + 2.0 * mt * t * p1.1 + t * t * p2.1;
            self.add_line(prev.0, prev.1, x, y);
            prev = (x, y);
        }
    }

    fn add_cubic(&mut self, p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), p3: (f64, f64)) {
        let d0x = p0.0 - 2.0 * p1.0 + p2.0;
        let d0y = p0.1 - 2.0 * p1.1 + p2.1;
        let d1x = p1.0 - 2.0 * p2.0 + p3.0;
        let d1y = p1.1 - 2.0 * p2.1 + p3.1;
        let err = (d0x * d0x + d0y * d0y).max(d1x * d1x + d1y * d1y).sqrt();
        let steps = ((err * 7.5).sqrt().ceil() as usize).clamp(1, 64);
        let inv = 1.0 / steps as f64;
        let mut prev = p0;
        for i in 1..=steps {
            let t = i as f64 * inv;
            let mt = 1.0 - t;
            let mt2 = mt * mt;
            let t2 = t * t;
            let x = mt2 * mt * p0.0 + 3.0 * mt2 * t * p1.0 + 3.0 * mt * t2 * p2.0 + t2 * t * p3.0;
            let y = mt2 * mt * p0.1 + 3.0 * mt2 * t * p1.1 + 3.0 * mt * t2 * p2.1 + t2 * t * p3.1;
            self.add_line(prev.0, prev.1, x, y);
            prev = (x, y);
        }
    }

    /// Exact analytical trapezoidal area coverage per scanline (non-zero winding).
    fn add_line(&mut self, x0: f64, y0: f64, x1: f64, y1: f64) {
        if (y0 - y1).abs() < 1e-9 {
            return;
        }
        let (dir, mut x0, mut y0, mut x1, mut y1) = if y1 > y0 {
            (1.0f32, x0, y0, x1, y1)
        } else {
            (-1.0f32, x1, y1, x0, y0)
        };
        let h_f = self.height as f64;
        if y1 <= 0.0 || y0 >= h_f {
            return;
        }
        let dx = x1 - x0;
        let dy_total = y1 - y0;
        let slope = dx / dy_total;
        if y0 < 0.0 {
            x0 += -y0 * slope;
            y0 = 0.0;
        }
        if y1 > h_f {
            x1 = x0 + (h_f - y0) * slope;
            y1 = h_f;
        }

        let stride = self.width + 1;
        let w_i = self.width as isize;
        let y_start = (y0.floor() as usize).min(self.height - 1);
        let y_end = ((y1.ceil() as usize).saturating_sub(1)).min(self.height - 1);

        let mut cur_y = y0;
        let mut cur_x = x0;
        for row in y_start..=y_end {
            let next_y = ((row + 1) as f64).min(y1);
            let seg_dy = next_y - cur_y;
            if seg_dy <= 0.0 {
                continue;
            }
            let next_x = if next_y == y1 {
                x1
            } else {
                x0 + (next_y - y0) * slope
            };
            let row_off = row * stride;

            // Sub-segment within scanline `row` from (cur_x, cur_y) to (next_x, next_y).
            let (xa, xb) = if cur_x <= next_x {
                (cur_x, next_x)
            } else {
                (next_x, cur_x)
            };
            let seg_dx = xb - xa;
            if seg_dx < 1e-9 {
                // Vertical segment at x = cur_x.
                let px = xa.floor() as isize;
                let signed_dy = dir * seg_dy as f32;
                if px < 0 {
                    self.cov[row_off] += signed_dy;
                } else if px < w_i {
                    let frac_right = ((px + 1) as f64 - xa) as f32;
                    let idx = row_off + px as usize;
                    self.cov[idx] += signed_dy * frac_right;
                    self.cov[idx + 1] += signed_dy * (1.0 - frac_right);
                }
            } else {
                let x_first = xa.floor() as isize;
                let x_last = (xb.ceil() as isize - 1).max(x_first);
                let inv_dx = 1.0 / seg_dx;
                for px in x_first..=x_last {
                    let cx0 = xa.max(px as f64);
                    let cx1 = xb.min((px + 1) as f64);
                    if cx1 <= cx0 {
                        continue;
                    }
                    let sub_dy = (seg_dy * (cx1 - cx0) * inv_dx) as f32;
                    let signed_dy = dir * sub_dy;
                    if px < 0 {
                        self.cov[row_off] += signed_dy;
                    } else if px < w_i {
                        let mid_x = 0.5 * (cx0 + cx1);
                        let frac_right = ((px + 1) as f64 - mid_x) as f32;
                        let idx = row_off + px as usize;
                        self.cov[idx] += signed_dy * frac_right;
                        self.cov[idx + 1] += signed_dy * (1.0 - frac_right);
                    }
                }
            }

            cur_y = next_y;
            cur_x = next_x;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filled_square_and_hole_non_zero_winding() {
        let mut path = BezPath::new();
        // Outer clockwise 10x10 square at (2, 2)..(12, 12).
        path.move_to((2.0, 2.0));
        path.line_to((12.0, 2.0));
        path.line_to((12.0, 12.0));
        path.line_to((2.0, 12.0));
        path.close_path();
        // Inner counter-clockwise 4x4 hole at (5, 5)..(9, 9).
        path.move_to((5.0, 5.0));
        path.line_to((5.0, 9.0));
        path.line_to((9.0, 9.0));
        path.line_to((9.0, 5.0));
        path.close_path();

        let mut ctx = RenderContext::new(16, 16);
        ctx.set_paint(OpaqueColor::<Srgb>::WHITE);
        ctx.fill_path(&path);
        let mut pix = Pixmap::new(16, 16);
        let mut res = Resources::new();
        ctx.render(&mut pix, &mut res);

        let px = |x: usize, y: usize| pix.data_as_u8_slice()[(y * 16 + x) * 4 + 3];
        assert_eq!(px(0, 0), 0); // outside
        assert_eq!(px(3, 3), 255); // solid ring
        assert_eq!(px(6, 6), 0); // hole punched cleanly
        assert_eq!(px(10, 10), 255); // solid ring
        assert_eq!(px(14, 14), 0); // outside
    }

    #[test]
    fn subpixel_edge_produces_exact_half_coverage() {
        let mut path = BezPath::new();
        path.move_to((2.5, 2.0));
        path.line_to((6.5, 2.0));
        path.line_to((6.5, 6.0));
        path.line_to((2.5, 6.0));
        path.close_path();

        let mut ctx = RenderContext::new(10, 10);
        ctx.fill_path(&path);
        let mut pix = Pixmap::new(10, 10);
        ctx.render(&mut pix, &mut Resources::new());

        let px = |x: usize, y: usize| pix.data_as_u8_slice()[(y * 10 + x) * 4 + 3];
        assert_eq!(px(1, 3), 0);
        assert!((127..=128).contains(&px(2, 3)), "left half edge: {}", px(2, 3));
        assert_eq!(px(4, 3), 255);
        assert!((127..=128).contains(&px(6, 3)), "right half edge: {}", px(6, 3));
        assert_eq!(px(7, 3), 0);
    }

    #[test]
    fn quadratic_and_cubic_glyph_contours_rasterize_cleanly() {
        let mut path = BezPath::new();
        path.move_to((8.0, 2.0));
        path.quad_to((14.0, 2.0), (14.0, 8.0));
        path.curve_to((14.0, 12.0), (12.0, 14.0), (8.0, 14.0));
        path.quad_to((2.0, 14.0), (2.0, 8.0));
        path.curve_to((2.0, 4.0), (4.0, 2.0), (8.0, 2.0));
        path.close_path();

        let bounds = path.control_box().expand();
        let mut ctx = RenderContext::new(bounds.width() as u16, bounds.height() as u16);
        ctx.set_transform(Affine::translate((-bounds.x0, -bounds.y0)));
        ctx.fill_path(&path);
        let mut pix = Pixmap::new(bounds.width() as u16, bounds.height() as u16);
        ctx.render(&mut pix, &mut Resources::new());

        let w = bounds.width() as usize;
        let center = pix.data_as_u8_slice()[((w / 2) * w + (w / 2)) * 4 + 3];
        let corner = pix.data_as_u8_slice()[3];
        assert_eq!(center, 255);
        assert_eq!(corner, 0);
    }
}
