//! Thin local colour and opacity changes into isolated pen paths.
use super::{DynamicImage, Failure, Mark, Vec2, trace};

const SIDE: u32 = 832;
const MAX_LINES: usize = 560;
const MAX_SAMPLES: usize = 9500;

pub(super) fn lines(source: &DynamicImage, size: Vec2) -> Result<Vec<Mark>, Failure> {
    let sample = if source.width().max(source.height()) > SIDE {
        source.thumbnail(SIDE, SIDE)
    } else {
        source.clone()
    };
    let image = sample.blur(1.2).into_rgba8();
    let (w, h) = (image.width() as usize, image.height() as usize);
    let stride = w + 2;
    let n = stride * (h + 2);
    let mut src = vec![[0i16; 4]; n];
    for (x, y, p) in image.enumerate_pixels() {
        let [r, g, b, a] = p.0.map(u16::from);
        src[(y as usize + 1) * stride + x as usize + 1] = [
            (r * a / 255) as i16,
            (g * a / 255) as i16,
            (b * a / 255) as i16,
            a as i16,
        ];
    }
    let mut magnitude = vec![0u16; n];
    let mut direction = vec![0usize; n];
    for y in 2..h {
        for x in 2..w {
            let i = y * stride + x;
            let mut best = 0;
            let mut normal = 0;
            let ring = trace::neighbors(i, stride).map(|index| src[index]);
            for channel in 0..4 {
                let [north, ne, east, se, south, sw, west, nw] = ring.map(|pixel| pixel[channel]);
                let dx = (east - west) * 2 + ne - nw + se - sw;
                let dy = (south - north) * 2 + sw - nw + se - ne;
                let strength = i32::from(dx).pow(2) + i32::from(dy).pow(2);
                if strength > best {
                    best = strength;
                    normal = if dx.abs() * 2 > dy.abs() * 5 {
                        1
                    } else if dy.abs() * 2 > dx.abs() * 5 {
                        stride
                    } else if (dx < 0) == (dy < 0) {
                        stride + 1
                    } else {
                        stride - 1
                    };
                }
            }
            magnitude[i] = (best as f32).sqrt() as u16;
            direction[i] = normal;
        }
    }
    let mut mask = vec![0u8; n];
    let mut peaks = Vec::new();
    for i in stride..n - stride {
        let d = direction[i];
        let m = magnitude[i];
        if m >= 18 && m > magnitude[i - d] && m >= magnitude[i + d] {
            mask[i] = 1;
            peaks.push(i);
        }
    }
    // In busy scenes start from the strongest edges. Connected weaker
    // changes still continue a contour across shadows and soft lighting.
    let rank = (w * h / 80).min(peaks.len());
    let high = if rank < peaks.len() {
        let (_, i, _) =
            peaks.select_nth_unstable_by_key(rank, |&i| std::cmp::Reverse(magnitude[i]));
        magnitude[*i].max(42)
    } else {
        42
    };
    let mut pixels: Vec<_> = peaks
        .into_iter()
        .filter(|&i| magnitude[i] >= high)
        .collect();
    for &i in &pixels {
        mask[i] = 2;
    }
    let mut head = 0;
    while head < pixels.len() {
        let i = pixels[head];
        head += 1;
        for row in [i - stride, i, i + stride] {
            for j in row - 1..=row + 1 {
                if mask[j] == 1 && magnitude[j] * 5 >= high * 2 {
                    mask[j] = 2;
                    pixels.push(j);
                }
            }
        }
    }
    for m in &mut mask {
        *m = u8::from(*m == 2);
    }
    trace::thin(&mut mask, &mut pixels, stride);
    let mut ranked = Vec::new();
    trace::walk(&mask, &pixels, stride, |line| {
        if line.len() >= 4 {
            let score: usize = line
                .iter()
                .map(|p| magnitude[(p.y as usize + 1) * stride + p.x as usize + 1] as usize)
                .sum();
            ranked.push((score, line));
        }
        Ok(())
    })?;
    ranked.sort_by_key(|v| std::cmp::Reverse(v.0));
    let factor = size / egui::vec2(w as f32, h as f32);
    let mut used = 0;
    let mut paths = Vec::new();
    for (_, mut line) in ranked.into_iter().take(MAX_LINES) {
        if used + line.len() > MAX_SAMPLES {
            continue;
        }
        used += line.len();
        for p in &mut line {
            *p = (p.to_vec2() * factor).to_pos2();
        }
        paths.push(Mark {
            points: line,
            brush: None,
        });
    }
    Ok(paths)
}
