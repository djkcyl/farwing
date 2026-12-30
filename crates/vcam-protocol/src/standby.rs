//! Broadcast SMPTE HD (RP 219-1 inspired) Color Bar standby test card for OpenUUYC Virtual Camera.
//!
//! Layout:
//! - Band 1 (0%..58.3%): 40% Gray flanks + 75% SMPTE Color Bars (White, Yellow, Cyan, Green, Magenta, Red, Blue)
//! - Band 2 (58.3%..66.7%): 100% Cyan flank + reverse castellations (Blue/Black/Magenta/Black/Cyan/Black/White) + 100% Blue flank
//! - Band 3 (66.7%..75.0%): 100% Yellow flank + smooth 0%->100% Luma Ramp + 100% Red flank
//! - Band 4 (75.0%..100%): 15% Gray flanks + 100% White reference + PLUGE black-level steps + live moving broadcast sync cadence strip
//! - Center Matte Station ID Slate: OpenUUYC interlocking emblem, wordmark, real negotiated spec
//!   (`1920×1080 · 60P · NV12`), broadcast tally dot, and live ticking SMPTE timecode (`HH:MM:SS:FF`).

use core::f32::consts::{PI, TAU};

#[derive(Clone, Copy)]
struct Rect {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

/// Stateful broadcast color-bar standby renderer. Caches the static SMPTE color bars + slate
/// per `(width, height, fps, format_label)` so per-frame updates only redraw the compact
/// live timecode and motion-cadence bar (< 1 ms/frame at 1080p).
pub struct StandbyRenderer {
    width: u32,
    height: u32,
    fps: u32,
    format_label: &'static str,
    base_nv12: Vec<u8>,
    tc_rect: Rect,
    tc_base_rgb: Vec<u8>,
    tc_work_rgb: Vec<u8>,
    motion_rect: Rect,
    motion_base_rgb: Vec<u8>,
    motion_work_rgb: Vec<u8>,
}

impl Default for StandbyRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl StandbyRenderer {
    pub fn new() -> Self {
        let empty = Rect { x: 0, y: 0, w: 0, h: 0 };
        Self {
            width: 0,
            height: 0,
            fps: 0,
            format_label: "",
            base_nv12: Vec::new(),
            tc_rect: empty,
            tc_base_rgb: Vec::new(),
            tc_work_rgb: Vec::new(),
            motion_rect: empty,
            motion_base_rgb: Vec::new(),
            motion_work_rgb: Vec::new(),
        }
    }

    pub fn render_nv12(
        &mut self,
        dst: &mut [u8],
        width: u32,
        height: u32,
        dst_stride: usize,
        time_sec: f32,
    ) {
        self.render_nv12_with_info(dst, width, height, dst_stride, 60, "NV12", time_sec);
    }

    pub fn render_nv12_with_fps(
        &mut self,
        dst: &mut [u8],
        width: u32,
        height: u32,
        dst_stride: usize,
        fps: u32,
        time_sec: f32,
    ) {
        self.render_nv12_with_info(dst, width, height, dst_stride, fps, "NV12", time_sec);
    }

    pub fn render_nv12_with_info(
        &mut self,
        dst: &mut [u8],
        width: u32,
        height: u32,
        dst_stride: usize,
        fps: u32,
        format_label: &'static str,
        time_sec: f32,
    ) {
        let w = width as usize;
        let h = height as usize;
        let fps = fps.clamp(1, 240);
        if w < 16 || h < 16 || (w & 1) != 0 || (h & 1) != 0 {
            return;
        }
        if dst_stride < w || dst.len() < dst_stride * (h + h / 2) {
            return;
        }
        if self.width != width
            || self.height != height
            || self.fps != fps
            || self.format_label != format_label
        {
            self.rebuild_static(width, height, fps, format_label);
        }

        // 1. Copy cached static SMPTE color-bar NV12 frame.
        copy_packed_nv12_to_strided(&self.base_nv12, w, h, dst, dst_stride);

        let min_dim = (w.min(h)) as f32;
        let t = time_sec.max(0.0);

        // 2. Live SMPTE timecode + broadcast tally inside center slate.
        if self.tc_rect.w >= 4 && self.tc_rect.h >= 4 {
            self.tc_work_rgb.copy_from_slice(&self.tc_base_rgb);
            render_slate_timecode(&mut self.tc_work_rgb, self.tc_rect, min_dim, fps, t);
            rgb_rect_to_nv12(&self.tc_work_rgb, self.tc_rect, dst, h, dst_stride);
        }

        // 3. Classic broadcast cadence / motion-sync strip in Band 4.
        if self.motion_rect.w >= 4 && self.motion_rect.h >= 4 {
            self.motion_work_rgb.copy_from_slice(&self.motion_base_rgb);
            render_motion_cadence_bar(&mut self.motion_work_rgb, self.motion_rect, min_dim, t);
            rgb_rect_to_nv12(&self.motion_work_rgb, self.motion_rect, dst, h, dst_stride);
        }
    }

    fn rebuild_static(&mut self, width: u32, height: u32, fps: u32, format_label: &'static str) {
        self.width = width;
        self.height = height;
        self.fps = fps;
        self.format_label = format_label;

        let w = width as usize;
        let h = height as usize;
        let wf = w as f32;
        let hf = h as f32;
        let min_dim = wf.min(hf);

        let mut rgb = vec![0u8; w * h * 3];

        // 1. Render authentic SMPTE RP 219-1 HD Broadcast Color Bars.
        render_smpte_bars(&mut rgb, w, h);

        // 2. Render clean center Matte Broadcast Station ID Slate across Band 1.
        let slate_w = (wf * 0.44).clamp(min_dim * 0.62, wf * 0.84).round();
        let slate_h = (hf * 0.215).clamp(min_dim * 0.20, hf * 0.30).round();
        let slate_x = ((wf - slate_w) * 0.5).round();
        let slate_y = (hf * 0.292 - slate_h * 0.5).round().max(hf * 0.06);

        render_station_slate(
            &mut rgb,
            w,
            h,
            slate_x,
            slate_y,
            slate_w,
            slate_h,
            min_dim,
            width,
            height,
            fps,
            format_label,
        );

        // Compute even-aligned animated timecode rect inside the bottom-right of the slate.
        let divider_x = slate_x + slate_h * 1.02;
        let right_pad = slate_h * 0.14;
        let tc_x = ((divider_x + slate_h * 0.11).round() as usize) & !1;
        let tc_right = ((slate_x + slate_w - right_pad).round() as usize) & !1;
        let tc_w = tc_right.saturating_sub(tc_x).max(4) & !1;
        let tc_h = ((slate_h * 0.24).round() as usize).clamp(14, h / 8) & !1;
        let tc_y = ((slate_y + slate_h * 0.68).round() as usize) & !1;
        self.tc_rect = Rect {
            x: tc_x.min(w.saturating_sub(4)),
            y: tc_y.min(h.saturating_sub(4)),
            w: tc_w.min(w - tc_x.min(w.saturating_sub(4))) & !1,
            h: tc_h.min(h - tc_y.min(h.saturating_sub(4))) & !1,
        };

        // Compute even-aligned broadcast motion-cadence bar rect inside Band 4's black strip.
        // Band 4 occupies y in [75%..100%]; place the cadence strip cleanly near the bottom center
        // spanning the center 75% width (between the 15% gray flanks).
        let flank = if wf / hf > 1.5 { wf * 0.125 } else { wf * 0.06 };
        let mot_x = ((flank + (wf - 2.0 * flank) * 0.04).round() as usize) & !1;
        let mot_right = ((wf - flank - (wf - 2.0 * flank) * 0.04).round() as usize) & !1;
        let mot_w = mot_right.saturating_sub(mot_x).max(16) & !1;
        let mot_h = ((hf * 0.046).round() as usize).clamp(14, h / 12) & !1;
        let mot_y = ((hf * 0.915 - mot_h as f32 * 0.5).round() as usize) & !1;
        self.motion_rect = Rect {
            x: mot_x.min(w.saturating_sub(4)),
            y: mot_y.min(h.saturating_sub(4)),
            w: mot_w.min(w - mot_x.min(w.saturating_sub(4))) & !1,
            h: mot_h.min(h - mot_y.min(h.saturating_sub(4))) & !1,
        };

        // Snapshot sub-region RGB caches.
        self.tc_base_rgb = extract_rgb_rect(&rgb, w, self.tc_rect);
        self.tc_work_rgb = self.tc_base_rgb.clone();
        self.motion_base_rgb = extract_rgb_rect(&rgb, w, self.motion_rect);
        self.motion_work_rgb = self.motion_base_rgb.clone();

        // Convert entire static test card to packed NV12 once.
        self.base_nv12.resize(w * h * 3 / 2, 0);
        rgb_rect_to_nv12(&rgb, Rect { x: 0, y: 0, w, h }, &mut self.base_nv12, h, w);
    }
}

/// Draw authentic HD SMPTE RP 219-1 broadcast color bars, reverse castellations,
/// continuous 0%->100% luma ramp, 100% white reference, and PLUGE black calibration steps.
fn render_smpte_bars(rgb: &mut [u8], w: usize, h: usize) {
    let wf = w as f32;
    let hf = h as f32;
    let wide_aspect = wf / hf > 1.5;

    // On 16:9 / 16:10, SMPTE RP 219-1 uses 12.5% side flanks + 75% center 7-bar region.
    // On 4:3, keep narrow 6% flanks so the 7 main bars stay generous.
    let flank_w = if wide_aspect { wf * 0.125 } else { wf * 0.06 };
    let center_x0 = flank_w;
    let center_x1 = wf - flank_w;
    let center_w = center_x1 - center_x0;

    let y_b1 = (hf * (7.0 / 12.0)).round() as usize; // 58.33%
    let y_b2 = (hf * (8.0 / 12.0)).round() as usize; // 66.67%
    let y_b3 = (hf * (9.0 / 12.0)).round() as usize; // 75.00%

    // 75% SMPTE bars: White, Yellow, Cyan, Green, Magenta, Red, Blue.
    const MAIN_BARS: [[u8; 3]; 7] = [
        [191, 191, 191],
        [191, 191, 0],
        [0, 191, 191],
        [0, 191, 0],
        [191, 0, 191],
        [191, 0, 0],
        [0, 0, 191],
    ];
    // Reverse chroma castellation strip matching classic SMPTE test cards.
    const CAST_BARS: [[u8; 3]; 7] = [
        [0, 0, 191],
        [14, 14, 14],
        [191, 0, 191],
        [14, 14, 14],
        [0, 191, 191],
        [14, 14, 14],
        [191, 191, 191],
    ];

    let x_flank_l = center_x0.round() as usize;
    let x_flank_r = center_x1.round() as usize;

    // Band 1: 40% Gray | 7x 75% Color Bars | 40% Gray
    for y in 0..y_b1.min(h) {
        let row = y * w * 3;
        for x in 0..w {
            let c = if x < x_flank_l || x >= x_flank_r {
                [102u8, 102, 102]
            } else {
                let idx = (((x as f32 - center_x0) / center_w) * 7.0).clamp(0.0, 6.999) as usize;
                MAIN_BARS[idx]
            };
            let o = row + x * 3;
            rgb[o] = c[0];
            rgb[o + 1] = c[1];
            rgb[o + 2] = c[2];
        }
    }

    // Band 2: 100% Cyan | Reverse Castellations | 100% Blue
    for y in y_b1.min(h)..y_b2.min(h) {
        let row = y * w * 3;
        for x in 0..w {
            let c = if x < x_flank_l {
                [0u8, 228, 228]
            } else if x >= x_flank_r {
                [0u8, 0, 228]
            } else {
                let idx = (((x as f32 - center_x0) / center_w) * 7.0).clamp(0.0, 6.999) as usize;
                CAST_BARS[idx]
            };
            let o = row + x * 3;
            rgb[o] = c[0];
            rgb[o + 1] = c[1];
            rgb[o + 2] = c[2];
        }
    }

    // Band 3: 100% Yellow | Continuous 0%->100% Luma Ramp (dithered) | 100% Red
    const BAYER4: [[f32; 4]; 4] = [
        [-0.4375, 0.0625, -0.3125, 0.1875],
        [0.3125, -0.1875, 0.4375, -0.0625],
        [-0.2500, 0.2500, -0.3750, 0.1250],
        [0.5000, 0.0000, 0.3750, -0.1250],
    ];
    for y in y_b2.min(h)..y_b3.min(h) {
        let row = y * w * 3;
        for x in 0..w {
            let c = if x < x_flank_l {
                [228u8, 228, 0]
            } else if x >= x_flank_r {
                [228u8, 0, 0]
            } else {
                let u = ((x as f32 - center_x0) / center_w).clamp(0.0, 1.0);
                let v = (u * 255.0 + BAYER4[y & 3][x & 3]).clamp(0.0, 255.0) as u8;
                [v, v, v]
            };
            let o = row + x * 3;
            rgb[o] = c[0];
            rgb[o + 1] = c[1];
            rgb[o + 2] = c[2];
        }
    }

    // Band 4: 15% Gray | Reference Black | 100% White | Black | PLUGE (-2%/0%/+2%/+4%) | Black | 15% Gray
    // Upper portion of Band 4 holds the classic RP-219 reference & PLUGE blocks;
    // bottom strip holds clean dark ground for the live broadcast cadence bar.
    let y_pluge_end = (hf * 0.865).round() as usize;
    for y in y_b3.min(h)..h {
        let row = y * w * 3;
        for x in 0..w {
            let c = if x < x_flank_l || x >= x_flank_r {
                [38u8, 38, 38]
            } else if y >= y_pluge_end {
                [14u8, 15, 18]
            } else {
                let u = ((x as f32 - center_x0) / center_w).clamp(0.0, 1.0);
                if u < 0.143 {
                    // -I deep blue-navy reference block
                    [0, 33, 76]
                } else if u < 0.357 {
                    // 100% White reference block
                    [255, 255, 255]
                } else if u < 0.500 {
                    // +Q deep violet reference block
                    [50, 0, 106]
                } else if u < 0.643 {
                    // 0% Black reference
                    [10, 10, 10]
                } else if u < 0.690 {
                    // Super-black PLUGE (-4%)
                    [0, 0, 0]
                } else if u < 0.738 {
                    // Reference black (0%)
                    [10, 10, 10]
                } else if u < 0.786 {
                    // PLUGE +4%
                    [24, 24, 24]
                } else if u < 0.834 {
                    // Reference black (0%)
                    [10, 10, 10]
                } else if u < 0.882 {
                    // PLUGE +8%
                    [42, 42, 42]
                } else {
                    // Reference black
                    [10, 10, 10]
                }
            };
            let o = row + x * 3;
            rgb[o] = c[0];
            rgb[o + 1] = c[1];
            rgb[o + 2] = c[2];
        }
    }

    // Crisp 1px matte separator rules between bands for sharp broadcast-monitor finish.
    let sep = (14.0, 15.0, 18.0);
    draw_hline(rgb, w, h, 0.0, wf, y_b1 as f32, 1.5, sep, 0.85);
    draw_hline(rgb, w, h, 0.0, wf, y_b2 as f32, 1.5, sep, 0.85);
    draw_hline(rgb, w, h, 0.0, wf, y_b3 as f32, 1.5, sep, 0.85);
    draw_hline(rgb, w, h, center_x0, center_x1, y_pluge_end as f32, 1.2, (36.0, 39.0, 46.0), 1.0);
}

#[allow(clippy::too_many_arguments)]
fn render_station_slate(
    rgb: &mut [u8],
    w: usize,
    h: usize,
    sx: f32,
    sy: f32,
    sw: f32,
    sh: f32,
    min_dim: f32,
    frame_w: u32,
    frame_h: u32,
    fps: u32,
    format_label: &str,
) {
    let x0 = (sx.floor().max(0.0) as usize).min(w);
    let x1 = ((sx + sw).ceil().max(0.0) as usize).min(w);
    let y0 = (sy.floor().max(0.0) as usize).min(h);
    let y1 = ((sy + sh).ceil().max(0.0) as usize).min(h);

    // Matte dark broadcast slate (#121418) with crisp 2px dark outer margin so it separates
    // cleanly against bright yellow/cyan/white SMPTE color bars.
    let pad = (min_dim * 0.005).clamp(2.0, 6.0);
    let ox0 = ((sx - pad).floor().max(0.0) as usize).min(w);
    let ox1 = (((sx + sw + pad).ceil().max(0.0)) as usize).min(w);
    let oy0 = ((sy - pad).floor().max(0.0) as usize).min(h);
    let oy1 = (((sy + sh + pad).ceil().max(0.0)) as usize).min(h);
    for y in oy0..oy1 {
        let row = y * w * 3;
        for x in ox0..ox1 {
            blend_px(rgb, row + x * 3, 10.0, 11.0, 13.0, 0.72);
        }
    }
    for y in y0..y1 {
        let row = y * w * 3;
        for x in x0..x1 {
            let o = row + x * 3;
            rgb[o] = 18;
            rgb[o + 1] = 20;
            rgb[o + 2] = 24;
        }
    }

    // Crisp 1px perimeter border + cobalt accent top bar on left emblem cell.
    let border_t = (min_dim * 0.0014).clamp(1.0, 2.0);
    let border_c = (68.0, 74.0, 86.0);
    draw_hline(rgb, w, h, sx, sx + sw, sy, border_t, border_c, 1.0);
    draw_hline(rgb, w, h, sx, sx + sw, sy + sh, border_t, border_c, 1.0);
    draw_vline(rgb, w, h, sx, sy, sy + sh, border_t, border_c, 1.0);
    draw_vline(rgb, w, h, sx + sw, sy, sy + sh, border_t, border_c, 1.0);

    // Internal vertical divider separating OpenUUYC mark (left square bay) from text & timecode.
    let div_x = sx + sh * 1.02;
    draw_vline(rgb, w, h, div_x, sy, sy + sh, border_t, (46.0, 51.0, 60.0), 1.0);
    // Crisp cobalt header accent line across top of emblem bay.
    draw_hline(
        rgb,
        w,
        h,
        sx,
        div_x,
        sy + border_t * 0.8,
        (border_t * 2.2).clamp(2.0, 4.0),
        (59.0, 123.0, 242.0),
        1.0,
    );

    // Pure flat OpenUUYC interlocking emblem centered inside left bay.
    let mark_cx = sx + (div_x - sx) * 0.5;
    let mark_cy = sy + sh * 0.52;
    let mark_scale = sh * 0.34;
    draw_flat_openuuyc_mark(rgb, w, h, mark_cx, mark_cy, mark_scale);

    // Right bay typography:
    // Row 1: "OPENUUYC" (bold crisp bone white)
    // Row 2: "1920×1080 · 60P · NV12" (actual negotiated stream specs!)
    // Row 3 (bottom, updated live per frame): tally dot + "STANDBY" + live SMPTE timecode!
    let tx = div_x + sh * 0.14;
    let avail_w = (sx + sw - tx - sh * 0.12).max(40.0);

    let title_h = (sh * 0.215).min(avail_w * 0.13).clamp(11.0, 56.0);
    let _ = draw_vector_text_left(
        rgb,
        w,
        h,
        "OPENUUYC",
        tx,
        sy + sh * 0.26,
        title_h,
        (title_h * 0.155).max(1.6),
        0.16,
        (242.0, 244.0, 248.0),
        1.0,
    );

    let spec = format!("{frame_w}×{frame_h} · {fps}P · {format_label}");
    let spec_h = (sh * 0.105).min(avail_w * 0.055).clamp(7.5, 24.0);
    let _ = draw_vector_text_left(
        rgb,
        w,
        h,
        &spec,
        tx,
        sy + sh * 0.51,
        spec_h,
        (spec_h * 0.135).max(1.0),
        0.19,
        (146.0, 154.0, 168.0),
        1.0,
    );

    // Hairline rule separating static station info from live timecode footer inside slate.
    draw_hline(
        rgb,
        w,
        h,
        div_x + border_t,
        sx + sw - border_t,
        sy + sh * 0.65,
        border_t,
        (42.0, 46.0, 54.0),
        1.0,
    );
}

fn draw_flat_openuuyc_mark(rgb: &mut [u8], w: usize, h: usize, cx: f32, cy: f32, scale: f32) {
    let inv_scale = 1.0 / scale;
    let stroke_r = 0.132f32;
    let gap_r = stroke_r + 0.068;

    let blue_cx = -0.185f32;
    let blue_cy = -0.135f32;
    let blue_bx = 0.455f32;
    let blue_by = 0.335f32;
    let blue_cr = 0.165f32;

    let white_cx = 0.190f32;
    let white_cy = 0.155f32;
    let white_bx = 0.435f32;
    let white_by = 0.325f32;
    let white_cr = 0.165f32;

    let aa = (1.15 * inv_scale).max(0.004);
    let pad = (scale * 1.15).ceil();
    let x0 = (cx - pad).max(0.0) as usize;
    let x1 = ((cx + pad) as usize).min(w);
    let y0 = (cy - pad).max(0.0) as usize;
    let y1 = ((cy + pad) as usize).min(h);

    for y in y0..y1 {
        let v = (y as f32 + 0.5 - cy) * inv_scale;
        let row = y * w * 3;
        for x in x0..x1 {
            let u = (x as f32 + 0.5 - cx) * inv_scale;
            let d_blue_c =
                sd_rounded_box(u - blue_cx, v - blue_cy, blue_bx, blue_by, blue_cr).abs();
            let d_white_c =
                sd_rounded_box(u - white_cx, v - white_cy, white_bx, white_by, white_cr).abs();

            let blue_cut = if u < 0.05 && v > -0.02 {
                gap_r - d_white_c
            } else {
                -1.0
            };
            let white_cut = if u > -0.02 && v < 0.08 {
                gap_r - d_blue_c
            } else {
                -1.0
            };

            let d_blue = (d_blue_c - stroke_r).max(blue_cut);
            let d_white = (d_white_c - stroke_r).max(white_cut);

            let idx = row + x * 3;
            let ba = 1.0 - smoothstep(-aa, aa, d_blue);
            if ba > 0.002 {
                blend_px(rgb, idx, 59.0, 123.0, 242.0, ba);
            }
            let wa = 1.0 - smoothstep(-aa, aa, d_white);
            if wa > 0.002 {
                blend_px(rgb, idx, 240.0, 242.0, 246.0, wa);
            }
        }
    }
}

/// Live SMPTE timecode + broadcast tally dot inside the bottom strip of the station slate.
fn render_slate_timecode(rgb: &mut [u8], rect: Rect, _min_dim: f32, fps: u32, t: f32) {
    let bw = rect.w;
    let bh = rect.h;
    let cy = bh as f32 * 0.52;
    let text_h = (bh as f32 * 0.44).min(bw as f32 * 0.056).clamp(6.5, 28.0);
    let sw = (text_h * 0.14).max(1.0);

    // Left: solid 1Hz broadcast standby tally dot + "STANDBY"
    let dot_r = (text_h * 0.25).clamp(2.0, 5.5);
    let dot_cx = dot_r + 2.0;
    let blink = 0.28 + 0.72 * smoothstep(-0.25, 0.25, (t * PI).cos());
    let dx0 = (dot_cx - dot_r - 1.5).max(0.0) as usize;
    let dx1 = ((dot_cx + dot_r + 1.5) as usize).min(bw);
    let dy0 = (cy - dot_r - 1.5).max(0.0) as usize;
    let dy1 = ((cy + dot_r + 1.5) as usize).min(bh);
    for y in dy0..dy1 {
        let dy = y as f32 + 0.5 - cy;
        for x in dx0..dx1 {
            let dx = x as f32 + 0.5 - dot_cx;
            let d = (dx * dx + dy * dy).sqrt();
            let a = (1.0 - smoothstep(dot_r - 0.6, dot_r + 0.6, d)) * blink;
            if a > 0.002 {
                blend_px(rgb, (y * bw + x) * 3, 232.0, 174.0, 56.0, a);
            }
        }
    }

    let _ = draw_vector_text_left(
        rgb,
        bw,
        bh,
        "STANDBY",
        dot_cx + dot_r + text_h * 0.52,
        cy,
        text_h * 0.92,
        sw,
        0.18,
        (158.0, 166.0, 178.0),
        1.0,
    );

    // Right: live monospaced SMPTE timecode HH:MM:SS:FF
    let total_frames = (t * fps as f32).floor() as u64;
    let ff = (total_frames % fps as u64) as u32;
    let total_secs = total_frames / fps as u64;
    let ss = (total_secs % 60) as u32;
    let mm = ((total_secs / 60) % 60) as u32;
    let hh = ((total_secs / 3600) % 100) as u32;
    let tc = if fps >= 100 {
        format!("{hh:02}:{mm:02}:{ss:02}:{ff:03}")
    } else {
        format!("{hh:02}:{mm:02}:{ss:02}:{ff:02}")
    };
    let tracking = 0.16;
    let tc_w = measure_vector_text(&tc, text_h, tracking);
    let tc_x = (bw as f32 - tc_w - 2.0).max(0.0);
    let _ = draw_vector_text_left(
        rgb,
        bw,
        bh,
        &tc,
        tc_x,
        cy,
        text_h,
        sw,
        tracking,
        (224.0, 228.0, 235.0),
        1.0,
    );
}

/// Classic broadcast motion-cadence / frame-sync strip in Band 4:
/// graduated tick track with a crisp white & cobalt sync block gliding at steady constant velocity
/// (ping-pong every 2.0s) so dropped frames or stutter are immediately obvious.
fn render_motion_cadence_bar(rgb: &mut [u8], rect: Rect, min_dim: f32, t: f32) {
    let bw = rect.w;
    let bh = rect.h;
    let bwf = bw as f32;
    let bhf = bh as f32;
    let pad = (min_dim * 0.005).max(3.0);
    let x0 = pad;
    let x1 = (bwf - pad).max(x0 + 10.0);
    let span = x1 - x0;
    let cy = bhf * 0.5;
    let line_t = (min_dim * 0.0012).clamp(1.0, 1.8);

    // Constant-velocity triangular ping-pong (period = 4.0s -> 2.0s each way, true linear broadcast cadence!).
    let cyc = (t / 4.0).fract();
    let u = if cyc < 0.5 {
        cyc * 2.0
    } else {
        (1.0 - cyc) * 2.0
    };

    // Baseline + 24 graduated frame-sync ticks (major every 4).
    draw_hline(rgb, bw, bh, x0, x1, cy, line_t, (54.0, 58.0, 68.0), 1.0);
    let ticks = 24usize;
    let minor_h = (bhf * 0.22).max(3.0);
    let major_h = (bhf * 0.40).max(5.0);
    for i in 0..=ticks {
        let tx = x0 + (i as f32 / ticks as f32) * span;
        let is_major = i % 4 == 0;
        let half_h = if is_major { major_h } else { minor_h };
        let col = if is_major {
            (116.0, 122.0, 134.0)
        } else {
            (62.0, 66.0, 76.0)
        };
        draw_vline(rgb, bw, bh, tx, cy - half_h, cy + half_h, line_t, col, 1.0);
    }

    // Crisp sliding broadcast sync shuttle (solid bone white core + cobalt edge bars).
    let block_w = (span * 0.042).clamp(10.0, 48.0);
    let block_h = (bhf * 0.56).clamp(6.0, 26.0);
    let cx = x0 + block_w * 0.5 + u * (span - block_w).max(0.0);
    let bx = block_w * 0.5;
    let by = block_h * 0.5;

    let rx0 = (cx - bx - 1.5).max(0.0) as usize;
    let rx1 = ((cx + bx + 1.5) as usize).min(bw);
    let ry0 = (cy - by - 1.5).max(0.0) as usize;
    let ry1 = ((cy + by + 1.5) as usize).min(bh);
    for y in ry0..ry1 {
        let dy = y as f32 + 0.5 - cy;
        for x in rx0..rx1 {
            let dx = x as f32 + 0.5 - cx;
            let d = sd_rounded_box(dx, dy, bx, by, 1.2);
            let a = 1.0 - smoothstep(-0.6, 0.6, d);
            if a > 0.002 {
                let (cr, cg, cb) = if dx.abs() < bx * 0.24 {
                    (59.0, 123.0, 242.0) // crisp center cobalt hairline mark
                } else {
                    (236.0, 238.0, 242.0) // high-contrast broadcast white shuttle
                };
                blend_px(rgb, (y * bw + x) * 3, cr, cg, cb, a);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Low-level drawing, math, and NV12 conversion helpers
// ---------------------------------------------------------------------------

#[inline]
fn clamp01(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = clamp01((x - edge0) / (edge1 - edge0));
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn blend_px(rgb: &mut [u8], idx: usize, sr: f32, sg: f32, sb: f32, a: f32) {
    if a <= 0.001 {
        return;
    }
    let a = a.min(1.0);
    let inv = 1.0 - a;
    rgb[idx] = (rgb[idx] as f32 * inv + sr * a + 0.5).clamp(0.0, 255.0) as u8;
    rgb[idx + 1] = (rgb[idx + 1] as f32 * inv + sg * a + 0.5).clamp(0.0, 255.0) as u8;
    rgb[idx + 2] = (rgb[idx + 2] as f32 * inv + sb * a + 0.5).clamp(0.0, 255.0) as u8;
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, radius: f32) -> f32 {
    let qx = px.abs() - bx + radius;
    let qy = py.abs() - by + radius;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - radius
}

#[inline]
fn dist_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 {
        clamp01((pax * bax + pay * bay) / denom)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

#[inline]
fn dist_arc(px: f32, py: f32, cx: f32, cy: f32, r: f32, a0: f32, a1: f32) -> f32 {
    let dx = px - cx;
    let dy = py - cy;
    let mut ang = dy.atan2(dx);
    while ang < a0 {
        ang += TAU;
    }
    if ang <= a1 {
        ((dx * dx + dy * dy).sqrt() - r).abs()
    } else {
        let e0x = cx + r * a0.cos();
        let e0y = cy + r * a0.sin();
        let e1x = cx + r * a1.cos();
        let e1y = cy + r * a1.sin();
        let d0 = ((px - e0x).powi(2) + (py - e0y).powi(2)).sqrt();
        let d1 = ((px - e1x).powi(2) + (py - e1y).powi(2)).sqrt();
        d0.min(d1)
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_hline(
    rgb: &mut [u8],
    w: usize,
    h: usize,
    x0: f32,
    x1: f32,
    y_pos: f32,
    thick: f32,
    color: (f32, f32, f32),
    alpha: f32,
) {
    let ix0 = (x0.floor().max(0.0) as usize).min(w);
    let ix1 = (x1.ceil().max(0.0) as usize).min(w);
    let half = thick * 0.5;
    let iy0 = ((y_pos - half - 1.0).floor().max(0.0) as usize).min(h);
    let iy1 = ((y_pos + half + 1.0).ceil().max(0.0) as usize).min(h);
    for y in iy0..iy1 {
        let d = (y as f32 + 0.5 - y_pos).abs();
        let a = (1.0 - smoothstep(half - 0.55, half + 0.55, d)) * alpha;
        if a <= 0.002 {
            continue;
        }
        let row = y * w * 3;
        for x in ix0..ix1 {
            blend_px(rgb, row + x * 3, color.0, color.1, color.2, a);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_vline(
    rgb: &mut [u8],
    w: usize,
    h: usize,
    x_pos: f32,
    y0: f32,
    y1: f32,
    thick: f32,
    color: (f32, f32, f32),
    alpha: f32,
) {
    let half = thick * 0.5;
    let ix0 = ((x_pos - half - 1.0).floor().max(0.0) as usize).min(w);
    let ix1 = ((x_pos + half + 1.0).ceil().max(0.0) as usize).min(w);
    let iy0 = (y0.floor().max(0.0) as usize).min(h);
    let iy1 = (y1.ceil().max(0.0) as usize).min(h);
    for x in ix0..ix1 {
        let d = (x as f32 + 0.5 - x_pos).abs();
        let a = (1.0 - smoothstep(half - 0.55, half + 0.55, d)) * alpha;
        if a <= 0.002 {
            continue;
        }
        for y in iy0..iy1 {
            blend_px(rgb, (y * w + x) * 3, color.0, color.1, color.2, a);
        }
    }
}

fn extract_rgb_rect(src: &[u8], full_w: usize, r: Rect) -> Vec<u8> {
    let mut out = vec![0u8; r.w * r.h * 3];
    for row in 0..r.h {
        let s_off = ((r.y + row) * full_w + r.x) * 3;
        let d_off = row * r.w * 3;
        out[d_off..d_off + r.w * 3].copy_from_slice(&src[s_off..s_off + r.w * 3]);
    }
    out
}

fn copy_packed_nv12_to_strided(
    src: &[u8],
    w: usize,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    if dst_stride == w {
        let len = w * h * 3 / 2;
        dst[..len].copy_from_slice(&src[..len]);
        return;
    }
    for y in 0..h {
        dst[y * dst_stride..y * dst_stride + w].copy_from_slice(&src[y * w..y * w + w]);
    }
    let src_uv = w * h;
    let dst_uv = dst_stride * h;
    for y in 0..(h / 2) {
        dst[dst_uv + y * dst_stride..dst_uv + y * dst_stride + w]
            .copy_from_slice(&src[src_uv + y * w..src_uv + y * w + w]);
    }
}

fn rgb_rect_to_nv12(rgb: &[u8], r: Rect, dst: &mut [u8], full_h: usize, dst_stride: usize) {
    let uv_base = dst_stride * full_h;
    for by in (0..r.h).step_by(2) {
        let y0_row = (r.y + by) * dst_stride + r.x;
        let y1_row = (r.y + by + 1) * dst_stride + r.x;
        let uv_row = uv_base + ((r.y + by) / 2) * dst_stride + r.x;
        let s0 = by * r.w * 3;
        let s1 = (by + 1) * r.w * 3;
        for bx in (0..r.w).step_by(2) {
            let i00 = s0 + bx * 3;
            let i01 = i00 + 3;
            let i10 = s1 + bx * 3;
            let i11 = i10 + 3;

            let r00 = rgb[i00] as i32;
            let g00 = rgb[i00 + 1] as i32;
            let b00 = rgb[i00 + 2] as i32;
            let r01 = rgb[i01] as i32;
            let g01 = rgb[i01 + 1] as i32;
            let b01 = rgb[i01 + 2] as i32;
            let r10 = rgb[i10] as i32;
            let g10 = rgb[i10 + 1] as i32;
            let b10 = rgb[i10 + 2] as i32;
            let r11 = rgb[i11] as i32;
            let g11 = rgb[i11 + 1] as i32;
            let b11 = rgb[i11 + 2] as i32;

            dst[y0_row + bx] =
                (16 + ((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8)).clamp(16, 235) as u8;
            dst[y0_row + bx + 1] =
                (16 + ((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8)).clamp(16, 235) as u8;
            dst[y1_row + bx] =
                (16 + ((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8)).clamp(16, 235) as u8;
            dst[y1_row + bx + 1] =
                (16 + ((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8)).clamp(16, 235) as u8;

            let ra = (r00 + r01 + r10 + r11 + 2) >> 2;
            let ga = (g00 + g01 + g10 + g11 + 2) >> 2;
            let ba = (b00 + b01 + b10 + b11 + 2) >> 2;
            dst[uv_row + bx] =
                (128 + ((-26 * ra - 87 * ga + 112 * ba + 128) >> 8)).clamp(16, 240) as u8;
            dst[uv_row + bx + 1] =
                (128 + ((112 * ra - 102 * ga - 10 * ba + 128) >> 8)).clamp(16, 240) as u8;
        }
    }
}

// ---------------------------------------------------------------------------
// Crisp geometric SDF vector typography
// ---------------------------------------------------------------------------

enum StrokePrim {
    Line(f32, f32, f32, f32),
    Arc(f32, f32, f32, f32, f32),
}

fn glyph_advance(ch: char) -> f32 {
    match ch {
        '0'..='9' => 0.74,
        'I' => 0.34,
        'M' | 'W' => 1.02,
        ' ' => 0.44,
        ':' | '.' | '·' => 0.32,
        '/' => 0.56,
        '×' => 0.68,
        'S' => 0.70,
        _ => 0.80,
    }
}

fn glyph_strokes(ch: char) -> &'static [StrokePrim] {
    use StrokePrim::{Arc, Line};
    match ch {
        '0' => &[
            Arc(0.37, 0.28, 0.27, -PI, 0.0),
            Arc(0.37, 0.72, 0.27, 0.0, PI),
            Line(0.10, 0.28, 0.10, 0.72),
            Line(0.64, 0.28, 0.64, 0.72),
        ],
        '1' => &[Line(0.40, 0.0, 0.40, 1.0), Line(0.19, 0.18, 0.40, 0.0)],
        '2' => &[
            Arc(0.37, 0.26, 0.26, -PI, PI * 0.22),
            Line(0.57, 0.425, 0.11, 1.0),
            Line(0.11, 1.0, 0.64, 1.0),
        ],
        '3' => &[
            Arc(0.36, 0.24, 0.24, -PI * 0.85, PI * 0.5),
            Arc(0.36, 0.74, 0.26, -PI * 0.5, PI * 0.88),
        ],
        '4' => &[
            Line(0.52, 1.0, 0.52, 0.0),
            Line(0.52, 0.0, 0.09, 0.68),
            Line(0.09, 0.68, 0.65, 0.68),
        ],
        '5' => &[
            Line(0.60, 0.0, 0.15, 0.0),
            Line(0.15, 0.0, 0.13, 0.44),
            Line(0.13, 0.44, 0.37, 0.44),
            Arc(0.37, 0.72, 0.28, -PI * 0.5, PI * 0.88),
        ],
        '6' => &[
            Arc(0.37, 0.72, 0.28, 0.0, TAU),
            Line(0.09, 0.72, 0.09, 0.34),
            Arc(0.37, 0.34, 0.28, -PI, -PI * 0.22),
        ],
        '7' => &[Line(0.10, 0.0, 0.64, 0.0), Line(0.64, 0.0, 0.28, 1.0)],
        '8' => &[
            Arc(0.37, 0.24, 0.24, 0.0, TAU),
            Arc(0.37, 0.74, 0.26, 0.0, TAU),
        ],
        '9' => &[
            Arc(0.37, 0.28, 0.28, 0.0, TAU),
            Line(0.65, 0.28, 0.65, 0.66),
            Arc(0.37, 0.66, 0.28, 0.0, PI * 0.78),
        ],
        ':' => &[
            Line(0.16, 0.30, 0.16, 0.30),
            Line(0.16, 0.74, 0.16, 0.74),
        ],
        '.' => &[Line(0.16, 0.94, 0.16, 0.94)],
        '·' => &[Line(0.16, 0.50, 0.16, 0.50)],
        '/' => &[Line(0.46, 0.0, 0.10, 1.0)],
        '×' => &[Line(0.14, 0.28, 0.54, 0.72), Line(0.54, 0.28, 0.14, 0.72)],
        'A' => &[
            Line(0.06, 1.0, 0.40, 0.0),
            Line(0.40, 0.0, 0.74, 1.0),
            Line(0.18, 0.66, 0.62, 0.66),
        ],
        'B' => &[
            Line(0.12, 0.0, 0.12, 1.0),
            Line(0.12, 0.0, 0.44, 0.0),
            Line(0.12, 0.48, 0.46, 0.48),
            Line(0.12, 1.0, 0.46, 1.0),
            Arc(0.44, 0.24, 0.24, -PI * 0.5, PI * 0.5),
            Arc(0.46, 0.74, 0.26, -PI * 0.5, PI * 0.5),
        ],
        'C' => &[
            Arc(0.42, 0.36, 0.34, -PI * 0.96, -PI * 0.16),
            Arc(0.42, 0.64, 0.34, PI * 0.16, PI * 0.96),
            Line(0.08, 0.36, 0.08, 0.64),
        ],
        'D' => &[
            Line(0.12, 0.0, 0.12, 1.0),
            Line(0.12, 0.0, 0.34, 0.0),
            Line(0.12, 1.0, 0.34, 1.0),
            Arc(0.34, 0.50, 0.50, -PI * 0.5, PI * 0.5),
        ],
        'E' => &[
            Line(0.12, 0.0, 0.12, 1.0),
            Line(0.12, 0.0, 0.72, 0.0),
            Line(0.12, 0.49, 0.62, 0.49),
            Line(0.12, 1.0, 0.72, 1.0),
        ],
        'F' => &[
            Line(0.12, 0.0, 0.12, 1.0),
            Line(0.12, 0.0, 0.72, 0.0),
            Line(0.12, 0.50, 0.62, 0.50),
        ],
        'G' => &[
            Arc(0.42, 0.36, 0.34, -PI * 0.98, -PI * 0.18),
            Arc(0.42, 0.64, 0.34, 0.0, PI * 0.98),
            Line(0.08, 0.36, 0.08, 0.64),
            Line(0.44, 0.54, 0.76, 0.54),
            Line(0.76, 0.54, 0.76, 0.66),
        ],
        'H' => &[
            Line(0.12, 0.0, 0.12, 1.0),
            Line(0.68, 0.0, 0.68, 1.0),
            Line(0.12, 0.49, 0.68, 0.49),
        ],
        'I' => &[Line(0.17, 0.0, 0.17, 1.0)],
        'L' => &[Line(0.14, 0.0, 0.14, 1.0), Line(0.14, 1.0, 0.72, 1.0)],
        'M' => &[
            Line(0.08, 1.0, 0.08, 0.0),
            Line(0.08, 0.0, 0.51, 0.62),
            Line(0.51, 0.62, 0.94, 0.0),
            Line(0.94, 0.0, 0.94, 1.0),
        ],
        'N' => &[
            Line(0.10, 1.0, 0.10, 0.0),
            Line(0.10, 0.0, 0.70, 1.0),
            Line(0.70, 1.0, 0.70, 0.0),
        ],
        'O' => &[
            Arc(0.40, 0.34, 0.33, -PI, 0.0),
            Arc(0.40, 0.66, 0.33, 0.0, PI),
            Line(0.07, 0.34, 0.07, 0.66),
            Line(0.73, 0.34, 0.73, 0.66),
        ],
        'P' => &[
            Line(0.12, 0.0, 0.12, 1.0),
            Line(0.12, 0.0, 0.45, 0.0),
            Line(0.12, 0.54, 0.45, 0.54),
            Arc(0.45, 0.27, 0.27, -PI * 0.5, PI * 0.5),
        ],
        'R' => &[
            Line(0.12, 0.0, 0.12, 1.0),
            Line(0.12, 0.0, 0.45, 0.0),
            Line(0.12, 0.54, 0.45, 0.54),
            Arc(0.45, 0.27, 0.27, -PI * 0.5, PI * 0.5),
            Line(0.46, 0.54, 0.73, 1.0),
        ],
        'S' => &[
            Arc(0.35, 0.25, 0.25, PI * 0.5, PI * 1.88),
            Arc(0.35, 0.75, 0.25, -PI * 0.5, PI * 0.88),
        ],
        'T' => &[Line(0.06, 0.0, 0.74, 0.0), Line(0.40, 0.0, 0.40, 1.0)],
        'U' => &[
            Line(0.08, 0.0, 0.08, 0.66),
            Line(0.72, 0.0, 0.72, 0.66),
            Arc(0.40, 0.66, 0.32, 0.0, PI),
        ],
        'V' => &[Line(0.06, 0.0, 0.40, 1.0), Line(0.40, 1.0, 0.74, 0.0)],
        'W' => &[
            Line(0.04, 0.0, 0.26, 1.0),
            Line(0.26, 1.0, 0.51, 0.34),
            Line(0.51, 0.34, 0.76, 1.0),
            Line(0.76, 1.0, 0.98, 0.0),
        ],
        'X' => &[Line(0.10, 0.0, 0.70, 1.0), Line(0.70, 0.0, 0.10, 1.0)],
        'Y' => &[
            Line(0.06, 0.0, 0.40, 0.50),
            Line(0.74, 0.0, 0.40, 0.50),
            Line(0.40, 0.50, 0.40, 1.0),
        ],
        _ => &[],
    }
}

fn measure_vector_text(text: &str, glyph_h: f32, tracking: f32) -> f32 {
    let mut count = 0usize;
    let mut units = 0.0f32;
    for ch in text.chars() {
        units += glyph_advance(ch);
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    (units + tracking * (count.saturating_sub(1) as f32)) * glyph_h
}

#[allow(clippy::too_many_arguments)]
fn draw_vector_text_left(
    rgb: &mut [u8],
    w: usize,
    h: usize,
    text: &str,
    start_x: f32,
    center_y: f32,
    glyph_h: f32,
    stroke_w: f32,
    tracking: f32,
    color: (f32, f32, f32),
    alpha: f32,
) -> f32 {
    let mut cursor_x = start_x;
    let top_y = center_y - glyph_h * 0.5;
    let half_stroke = stroke_w * 0.5;
    let pad = half_stroke + 2.5;
    let inv_h = 1.0 / glyph_h;

    for ch in text.chars() {
        let adv = glyph_advance(ch);
        let strokes = glyph_strokes(ch);
        if !strokes.is_empty() {
            let gx0 = (cursor_x - pad).max(0.0) as usize;
            let gx1 = ((cursor_x + adv * glyph_h + pad) as usize).min(w);
            let gy0 = (top_y - pad).max(0.0) as usize;
            let gy1 = ((top_y + glyph_h + pad) as usize).min(h);
            for y in gy0..gy1 {
                let ny = (y as f32 + 0.5 - top_y) * inv_h;
                let row = y * w * 3;
                for x in gx0..gx1 {
                    let nx = (x as f32 + 0.5 - cursor_x) * inv_h;
                    let d = glyph_dist(strokes, nx, ny) * glyph_h;
                    let a = (1.0 - smoothstep(half_stroke - 0.62, half_stroke + 0.62, d)) * alpha;
                    if a > 0.002 {
                        blend_px(rgb, row + x * 3, color.0, color.1, color.2, a);
                    }
                }
            }
        }
        cursor_x += (adv + tracking) * glyph_h;
    }
    cursor_x - tracking * glyph_h
}

#[inline]
fn glyph_dist(strokes: &[StrokePrim], nx: f32, ny: f32) -> f32 {
    let mut best = 1e9f32;
    for prim in strokes {
        let d = match *prim {
            StrokePrim::Line(ax, ay, bx, by) => dist_segment(nx, ny, ax, ay, bx, by),
            StrokePrim::Arc(cx, cy, r, a0, a1) => dist_arc(nx, ny, cx, cy, r, a0, a1),
        };
        if d < best {
            best = d;
        }
    }
    best
}
