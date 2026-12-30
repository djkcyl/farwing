//! Trace high-contrast line art locally. Coordinates stay in image pixels
//! until the viewer places the drawing on a particular remote screen.
use crate::features::stream_control::annotation::{MAX_POINTS, MAX_STROKES};
use egui::{Pos2, pos2};

const STEP: f32 = 3.0;

pub(super) struct Trace {
    pub paths: Vec<Vec<Pos2>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Image,
    Empty,
    Complex,
}

pub(super) fn trace(image: &image::RgbaImage) -> Result<Trace, Failure> {
    let stride = image.width() as usize + 2;
    let mut mask = ink(image, stride);
    let mut pixels: Vec<_> = (0..mask.len()).filter(|&i| mask[i] != 0).collect();
    if pixels.len() * 2 > mask.len() {
        return Err(Failure::Complex);
    }
    let fills = fill_paths(&mask, stride)?;
    thin(&mut mask, &mut pixels, stride);
    let mut paths = follow(&mask, &pixels, stride)?;
    paths.extend(fills);
    if paths.is_empty() {
        return Err(Failure::Empty);
    }
    if paths.len() > MAX_STROKES || paths.iter().map(Vec::len).sum::<usize>() > MAX_POINTS {
        return Err(Failure::Complex);
    }
    order(&mut paths);
    Ok(Trace { paths })
}

// A one-pixel clear border also lets a stroke meet any edge of the image.
fn ink(image: &image::RgbaImage, stride: usize) -> Vec<u8> {
    let light = |p: &image::Rgba<u8>| {
        let [r, g, b, _] = p.0.map(u32::from);
        (r * 77 + g * 150 + b * 29) >> 8
    };
    let mut opaque = 0;
    let mut bright = 0;
    for p in image.pixels().filter(|p| p[3] >= 128) {
        opaque += 1;
        bright += usize::from(light(p) >= 128);
    }
    // With transparent paper, the majority of opaque pixels are ink.
    let transparent_paper = opaque * 2 < (image.width() * image.height()) as usize;
    let dark_ink = (bright * 2 >= opaque) != transparent_paper;
    let mut data = vec![0; stride * (image.height() as usize + 2)];
    for (x, y, p) in image.enumerate_pixels() {
        let tone = light(p);
        let strength = if dark_ink { 255 - tone } else { tone };
        if strength * u32::from(p[3]) >= 100 * 255 {
            data[(y as usize + 1) * stride + x as usize + 1] = 1;
        }
    }
    data
}

pub(super) fn neighbors(i: usize, w: usize) -> [usize; 8] {
    [
        i - w,
        i - w + 1,
        i + 1,
        i + w + 1,
        i + w,
        i + w - 1,
        i - 1,
        i - w - 1,
    ]
}

// Zhang–Suen thinning preserves endpoints and connections, avoiding two
// parallel outlines for what was originally a single ink line.
pub(super) fn thin(mask: &mut [u8], pixels: &mut Vec<usize>, stride: usize) {
    let mut remove = Vec::new();
    loop {
        let before = pixels.len();
        for second in [false, true] {
            for &i in pixels.iter() {
                let around = neighbors(i, stride).map(|j| mask[j]);
                let [n, _, e, _, s, _, w, _] = around;
                let protected = if second {
                    n & w & (e | s)
                } else {
                    e & s & (n | w)
                };
                if protected != 0 || !(2..=6).contains(&around.iter().sum::<u8>()) {
                    continue;
                }
                let transitions = (0..8)
                    .filter(|&k| around[k] == 0 && around[(k + 1) % 8] == 1)
                    .count();
                if transitions == 1 {
                    remove.push(i);
                }
            }
            for i in remove.drain(..) {
                mask[i] = 0;
            }
            pixels.retain(|&i| mask[i] != 0);
        }
        if pixels.len() == before {
            break;
        }
    }
}

fn pixel(i: usize, stride: usize) -> Pos2 {
    pos2((i % stride) as f32 - 0.5, (i / stride) as f32 - 0.5)
}

// Consume each undirected edge once. At crossings follow the straightest
// continuation, leaving the other arms available for a later stroke.
fn follow(mask: &[u8], pixels: &[usize], stride: usize) -> Result<Vec<Vec<Pos2>>, Failure> {
    let mut paths = Vec::new();
    let mut points = 0;
    walk(mask, pixels, stride, |path| {
        points += path.len();
        if points > MAX_POINTS || paths.len() == MAX_STROKES {
            return Err(Failure::Complex);
        }
        paths.push(path);
        Ok(())
    })?;
    Ok(paths)
}

pub(super) fn walk(
    mask: &[u8],
    pixels: &[usize],
    stride: usize,
    mut accept: impl FnMut(Vec<Pos2>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut edges = vec![0u8; mask.len()];
    for &i in pixels {
        let adjacent = neighbors(i, stride).map(|j| mask[j]);
        for d in 0..8 {
            if d % 2 == 1 && (adjacent[d - 1] | adjacent[(d + 1) % 8]) != 0 {
                continue;
            }
            edges[i] |= adjacent[d] << d;
        }
    }
    // Open curves first, then closed contours.
    for endpoints in [true, false] {
        for &start in pixels {
            if endpoints && edges[start].count_ones() != 1 {
                continue;
            }
            while edges[start] != 0 {
                let mut i = start;
                let mut dir = edges[i].trailing_zeros() as usize;
                let mut path = vec![pixel(i, stride)];
                let mut length = 0;
                loop {
                    edges[i] &= !(1 << dir);
                    i = neighbors(i, stride)[dir];
                    edges[i] &= !(1 << ((dir + 4) % 8));
                    length += 1;
                    let p = pixel(i, stride);
                    let end = edges[i] == 0 || i == start;
                    if end || path.last().unwrap().distance_sq(p) >= STEP * STEP {
                        path.push(p);
                    }
                    if end {
                        break;
                    }
                    dir = [0, 1, 7, 2, 6, 3, 5]
                        .into_iter()
                        .map(|turn| (dir + turn) % 8)
                        .find(|d| edges[i] & (1 << d) != 0)
                        .unwrap();
                }
                if length >= 3 {
                    accept(path)?;
                }
            }
        }
    }
    Ok(())
}

// A skeleton alone would turn filled pupils and solid shapes into dots.
// Hatch only wide interior spans, joining successive rows on the same side.
fn fill_paths(mask: &[u8], stride: usize) -> Result<Vec<Vec<Pos2>>, Failure> {
    let height = mask.len() / stride;
    let mut paths: Vec<Vec<Pos2>> = Vec::new();
    let mut previous: Vec<(usize, usize, usize)> = Vec::new();
    let mut points = 0;
    for y in (4..height.saturating_sub(4)).step_by(2) {
        let mut current = Vec::new();
        let inside = |x: usize| {
            (y - 3..=y + 3).all(|r| {
                mask[r * stride + x - 3..=r * stride + x + 3]
                    .iter()
                    .all(|&v| v != 0)
            })
        };
        let mut x = 4;
        while x + 4 < stride {
            if mask[y * stride + x] == 0 || !inside(x) {
                x += 1;
                continue;
            }
            let start = x;
            x += 1;
            while x + 4 < stride && inside(x) {
                x += 1;
            }
            let (left, right) = (start - 2, x + 1);
            let id = if let Some(i) = previous
                .iter()
                .position(|&(a, b, _)| left <= b && right >= a)
            {
                previous.swap_remove(i).2
            } else {
                if paths.len() == MAX_STROKES {
                    return Err(Failure::Complex);
                }
                paths.push(Vec::new());
                paths.len() - 1
            };
            let path = &mut paths[id];
            let a = pixel(y * stride + left, stride);
            let b = pixel(y * stride + right, stride);
            let (a, b) = if path
                .last()
                .is_some_and(|p| p.distance_sq(a) > p.distance_sq(b))
            {
                (b, a)
            } else {
                (a, b)
            };
            let steps = (a.distance(b) / STEP).ceil() as usize;
            path.extend((0..=steps).map(|i| a.lerp(b, i as f32 / steps as f32)));
            points += steps + 1;
            if points > MAX_POINTS {
                return Err(Failure::Complex);
            }
            current.push((left, right, id));
        }
        previous = current;
    }
    Ok(paths)
}

// Start near the top left and lift the pen for the shortest possible jump.
pub(super) fn order(paths: &mut [Vec<Pos2>]) {
    let mut pen = Pos2::ZERO;
    for at in 0..paths.len() {
        let distance = |path: &Vec<Pos2>| {
            pen.distance_sq(path[0])
                .min(pen.distance_sq(*path.last().unwrap()))
        };
        let nearest = (at..paths.len())
            .min_by(|&a, &b| distance(&paths[a]).total_cmp(&distance(&paths[b])))
            .unwrap();
        paths.swap(at, nearest);
        let path = &mut paths[at];
        if pen.distance_sq(path[0]) > pen.distance_sq(*path.last().unwrap()) {
            path.reverse();
        }
        pen = *path.last().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn ink_is_a_center_line_even_on_transparent_or_dark_paper() {
        let black = [0, 0, 0, 255];
        let white = [255; 4];
        for (background, color) in [
            (white, black),
            (black, white),
            ([0; 4], black),
            ([0; 4], white),
        ] {
            let image = RgbaImage::from_fn(80, 40, |x, y| {
                Rgba(if (7..73).contains(&x) && (19..22).contains(&y) {
                    color
                } else {
                    background
                })
            });
            let trace = trace(&image).unwrap();
            assert_eq!(trace.paths.len(), 1);
            let line = &trace.paths[0];
            assert!(line[0].distance(*line.last().unwrap()) > 60.);
            assert!(line.iter().all(|p| (p.y - 20.5).abs() < 1.0));
        }
    }

    #[test]
    fn separate_shapes_are_not_connected_and_solids_keep_their_interior() {
        let image = RgbaImage::from_fn(160, 80, |x, y| {
            let first = (x as f32 - 40.).hypot(y as f32 - 40.);
            let second = (x as f32 - 120.).hypot(y as f32 - 40.);
            Rgba(if (20.0..23.0).contains(&first) || second < 20. {
                [0, 0, 0, 255]
            } else {
                [255; 4]
            })
        });
        let art = trace(&image).unwrap();
        for path in &art.paths {
            assert!(path.iter().all(|p| p.x < 80.) || path.iter().all(|p| p.x > 80.));
        }
        assert!(
            art.paths
                .iter()
                .flatten()
                .all(|p| p.distance(pos2(40., 40.)) > 16.)
        );
        assert!(
            art.paths
                .iter()
                .flatten()
                .filter(|p| p.distance(pos2(120., 40.)) < 12.)
                .count()
                > 40
        );
    }

    #[test]
    fn empty_and_over_budget_images_do_not_produce_partial_stamps() {
        for pixel in [[0; 4], [255; 4], [0, 0, 0, 255]] {
            let blank = RgbaImage::from_pixel(5, 5, Rgba(pixel));
            assert_eq!(trace(&blank).err(), Some(Failure::Empty));
        }
        let dense = RgbaImage::from_fn(900, 900, |_, y| {
            Rgba(if y % 4 == 0 { [0, 0, 0, 255] } else { [255; 4] })
        });
        assert_eq!(trace(&dense).err(), Some(Failure::Complex));
    }

    #[test]
    fn a_cross_is_two_continuous_strokes_instead_of_four_branches() {
        let image = RgbaImage::from_fn(61, 61, |x, y| {
            Rgba(if x == 30 || y == 30 {
                [0, 0, 0, 255]
            } else {
                [255; 4]
            })
        });
        let art = trace(&image).unwrap();
        assert_eq!(art.paths.len(), 2);
        assert!(
            art.paths
                .iter()
                .all(|s| s[0].distance(*s.last().unwrap()) >= 59.)
        );
    }
}
