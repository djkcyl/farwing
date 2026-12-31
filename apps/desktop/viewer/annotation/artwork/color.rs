//! Group adjacent samples by their change in colour error. A region owns a
//! continuous brush path and its own colour, without a fixed global palette.
use super::{Brush, DynamicImage, Mark, Pos2, Vec2};
use egui::{pos2, vec2};
use image::RgbaImage;
use std::cmp::Reverse;

// Walking a spanning tree costs at most 2*N-1 points. Reserve the rest of
// the annotation budget for fine contours on top of the broad brushwork.
const CELLS: f32 = 12000.;
const REGIONS: usize = 624;
const ACCENTS: usize = 144;
const DETAIL_POINTS: usize = 5800;
const CLEAR: usize = usize::MAX;

#[derive(Clone, Copy)]
struct Region {
    count: u32,
    rgba: [f32; 4],
}

impl Region {
    fn cost(self, other: Self) -> u32 {
        let weight = self.count as f32 * other.count as f32 / (self.count + other.count) as f32;
        let error: f32 = (0..4).map(|c| (self.rgba[c] - other.rgba[c]).powi(2)).sum();
        (weight * error) as u32
    }
    fn merge(&mut self, other: Self) {
        self.count += other.count;
        let amount = other.count as f32 / self.count as f32;
        for (a, b) in self.rgba.iter_mut().zip(other.rgba) {
            *a += (b - *a) * amount;
        }
    }
}

fn root(labels: &mut [usize], mut i: usize) -> usize {
    while labels[i] != i {
        labels[i] = labels[labels[i]];
        i = labels[i];
    }
    i
}

fn regions(grid: &RgbaImage) -> (Vec<usize>, Vec<Region>) {
    let stride = grid.width() as usize + 2;
    let mut labels = vec![CLEAR; stride * (grid.height() as usize + 2)];
    let mut colors = vec![
        Region {
            count: 1,
            rgba: [0.; 4]
        };
        labels.len()
    ];
    let mut edges = Vec::new();
    let mut active = 0;
    for (x, y, p) in grid.enumerate_pixels() {
        if p[3] < 32 {
            continue;
        }
        let i = (y as usize + 1) * stride + x as usize + 1;
        labels[i] = i;
        colors[i].rgba = p.0.map(f32::from);
        active += 1;
        for j in [i - 1, i - stride] {
            if labels[j] != CLEAR {
                edges.push((0, j, i));
            }
        }
    }
    // Merge disjoint pairs in rounds so a long gradient cannot collapse
    // into one colour based on the first two pixels alone.
    let mut touched = vec![false; labels.len()];
    loop {
        edges.retain_mut(|(cost, a, b)| {
            *a = root(&mut labels, *a);
            *b = root(&mut labels, *b);
            if *a == *b {
                return false;
            }
            *cost = colors[*a].cost(colors[*b]);
            true
        });
        edges.sort_unstable();
        touched.fill(false);
        let before = active;
        for &(cost, a, b) in &edges {
            if active <= REGIONS && cost > 24 {
                break;
            }
            if touched[a] || touched[b] {
                continue;
            }
            let other = colors[b];
            colors[a].merge(other);
            labels[b] = a;
            touched[a] = true;
            touched[b] = true;
            active -= 1;
        }
        if before == active {
            break;
        }
    }
    for i in 0..labels.len() {
        if labels[i] != CLEAR {
            labels[i] = root(&mut labels, i);
        }
    }
    (labels, colors)
}

// Traverse only neighbouring cells of one region, including the way back
// to a branch. No pen-down jumps across a hole or a transparent gap.
fn region_path(labels: &mut [usize], stride: usize, start: usize, step: Vec2) -> Vec<Pos2> {
    let id = labels[start];
    let center = |i: usize| pos2((i % stride) as f32 - 0.5, (i / stride) as f32 - 0.5);
    let mut stack = vec![start];
    let mut path = vec![center(start)];
    let mut end = 1;
    labels[start] = CLEAR;
    while let Some(&i) = stack.last() {
        let next = [i + 1, i - 1, i + stride, i - stride]
            .into_iter()
            .find(|&j| labels[j] == id);
        if let Some(next) = next {
            labels[next] = CLEAR;
            stack.push(next);
        } else {
            stack.pop();
        }
        let Some(&last) = stack.last() else { break };
        let p = center(last);
        if path.len() >= 2 {
            let a = path[path.len() - 2];
            let b = path[path.len() - 1];
            let turn = (p - b).dot(b - a);
            if turn > 0. && a.distance_sq(p) <= 36. {
                path.pop();
            } else if turn <= 0. && a.distance_sq(b) > 1. {
                // Host midpoint smoothing would cut across a long turn. Spend
                // one of the skipped straight samples to keep its endpoint.
                path.push(b);
            }
        }
        path.push(p);
        if next.is_some() {
            end = path.len();
        }
    }
    path.truncate(end);
    for p in &mut path {
        *p = (p.to_vec2() * step).to_pos2();
    }
    path
}

pub(super) fn paint(image: &DynamicImage, size: Vec2, outline: &[Mark]) -> Vec<Mark> {
    let factor = (CELLS / (size.x * size.y))
        .sqrt()
        .min(200. / size.max_elem())
        .min(1.);
    let (w, h) = (
        (size.x * factor).floor().max(1.) as u32,
        (size.y * factor).floor().max(1.) as u32,
    );
    let grid = image.thumbnail_exact(w, h).into_rgba8();
    let step = size / vec2(w as f32, h as f32);
    let stride = w as usize + 2;
    let (mut labels, colors) = regions(&grid);
    let mut paths = Vec::new();
    for i in 0..labels.len() {
        if labels[i] == CLEAR {
            continue;
        }
        let region = colors[labels[i]];
        let points = region_path(&mut labels, stride, i, step);
        paths.push((
            region.count,
            Mark {
                points,
                brush: Some(Brush {
                    diameter: 1.85 * step.max_elem(),
                    rgba: region.rgba.map(|v| v.round() as u8),
                }),
            },
        ));
    }
    paths.sort_by_key(|(area, _)| Reverse(*area));
    let mut marks: Vec<_> = paths
        .into_iter()
        .take(REGIONS)
        .map(|(_, line)| line)
        .collect();
    let rgb = image.to_rgba8();
    let mut used = 0;
    for path in outline.iter().take(ACCENTS) {
        if used + path.points.len() > DETAIL_POINTS {
            continue;
        }
        let Some(rgba) = accent_color(&rgb, &path.points) else {
            continue;
        };
        used += path.points.len();
        marks.push(Mark {
            points: path.points.clone(),
            brush: Some(Brush {
                rgba,
                diameter: (size.max_elem() / 390.).max(0.5),
            }),
        });
    }
    marks
}

fn accent_color(image: &RgbaImage, path: &[Pos2]) -> Option<[u8; 4]> {
    let radius = (image.width().max(image.height()) / 300).max(1) as i32;
    let mut sum = [0u32; 4];
    let mut count = 0;
    for p in path {
        let (x, y) = (p.x as i32, p.y as i32);
        let pixel = [(0, 0), (radius, 0), (-radius, 0), (0, radius), (0, -radius)]
            .into_iter()
            .filter_map(|(dx, dy)| image.get_pixel_checked((x + dx) as u32, (y + dy) as u32))
            .filter(|c| c[3] > 96)
            .min_by_key(|c| u16::from(c[0]) + 2 * u16::from(c[1]) + u16::from(c[2]));
        if let Some(c) = pixel {
            for (dst, v) in sum.iter_mut().zip(c.0) {
                *dst += u32::from(v);
            }
            count += 1;
        }
    }
    (count > 0).then(|| sum.map(|s| (s / count) as u8))
}

// Wide, tightly reversing polylines develop sharp miters in the UI painter.
// Cache the round brush coverage once on the import thread. Resizing the
// preview then only moves a texture; transmission still uses the paths.
pub(super) fn preview(size: Vec2, marks: &[Mark]) -> RgbaImage {
    let scale = (768.0 / size.max_elem()).min(2.);
    let mut canvas = RgbaImage::new(
        (size.x * scale).ceil() as u32,
        (size.y * scale).ceil() as u32,
    );
    for mark in marks {
        let Some(brush) = mark.brush else { continue };
        let radius = (brush.diameter * scale * 0.5).max(0.65);
        let mut from = mark.points[0] * scale;
        for point in &mark.points {
            let to = *point * scale;
            let steps = (from.distance(to) / radius).ceil().max(1.) as usize;
            for step in 1..=steps {
                let p = from.lerp(to, step as f32 / steps as f32);
                let min_y = (p.y - radius) as u32;
                let max_y = ((p.y + radius) as u32).min(canvas.height() - 1);
                for y in min_y..=max_y {
                    let squared = radius * radius - (y as f32 + 0.5 - p.y).powi(2);
                    if squared <= 0. {
                        continue;
                    }
                    let span = squared.sqrt();
                    let left = (p.x - span - 0.5).ceil() as u32;
                    let right = ((p.x + span - 0.5) as u32).min(canvas.width() - 1);
                    for x in left..=right {
                        canvas.put_pixel(x, y, image::Rgba(brush.rgba));
                    }
                }
            }
            from = to;
        }
    }
    canvas
}
