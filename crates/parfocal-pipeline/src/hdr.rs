//! What bright parts have lost in the normal frames comes from a darker one, and the larger range fits into a raw
//! frame again. So the rest of the way stays that of every photo.
//!
//! The brightness that gets pressed is that of the surroundings with their edges, after K. He et al., "Guided Image
//! Filtering" (2010), so bright parts keep their contrast.

use std::array::from_fn;

use crate::merge::{align, pack, pyramid, share, unpack, Flow, Layout};

const WHITE: f32 = 1023.0;
/// From this part of white on, the darker frame counts, and from the second on nothing else.
const FULL: [f32; 2] = [0.8, 0.95];
/// Less light than this part of white cannot have filled a pixel, so something moved. From the second on, it can.
const MOVED: [f32; 2] = [0.6, 0.75];
/// Brightness up to this part of white stays as it is.
const KNEE: f32 = 0.25;
/// Squares of four colours in a cell of the surroundings, in each direction.
const CELL: usize = 8;
/// Cells on each side that count as surroundings.
const AROUND: usize = 4;
/// Steps of brightness beyond this, as a logarithm, are edges.
const EDGE: f32 = 0.4;
/// So much brighter than its surroundings a detail can be without being cut off.
const DETAIL: f32 = 1.15;

pub struct Darker<'a> {
    pub raw: &'a [u8],
    /// How much less light it has.
    pub times: f32,
    /// Like that of the layout.
    pub noise: (f32, f32),
}

/// Returns how many times the white of `raw` became its white.
pub fn widen(raw: &mut [u8], darker: &Darker, layout: &Layout, threads: usize) -> f32 {
    let white = WHITE - layout.black;
    let times = darker.times;
    let flow = {
        let light = |v: u16| ((f32::from(v) - layout.black) * times).min(white);
        let first = pyramid(raw, layout, threads, |v| f32::from(v) - layout.black);
        let other = pyramid(darker.raw, layout, threads, light);
        let noise = |a: f32, b: f32| (a + b) / 2.0;
        let noise =
            (noise(layout.noise.0, darker.noise.0 * times * times), noise(layout.noise.1, darker.noise.1 * times));
        align(&first, &other, noise, threads)
    };
    let source = Source { raw, darker, layout, flow, white };
    let (columns, rows) = (layout.width / 2 / CELL, layout.height / 2 / CELL);
    let mut cells = vec![0.0f32; columns * rows];
    share(threads, cells.chunks_mut(columns).enumerate(), |(row, cells)| {
        for y in 0..CELL {
            for (x, p) in source.line(row * CELL + y).into_iter().take(columns * CELL).enumerate() {
                cells[x / CELL] += most(&p).ln() / (CELL * CELL) as f32;
            }
        }
    });
    let largest = cells.iter().copied().fold(f32::MIN, f32::max).exp();
    if largest <= FULL[0] * white {
        return 1.0;
    }
    let range = (DETAIL * largest / white).clamp(1.0, times);
    let around = Around::new(&cells, columns);
    let mut out = vec![0; raw.len()];
    let lines = out[..layout.stride * layout.height].chunks_mut(2 * layout.stride).enumerate();
    share(threads, lines, |(y, lines)| {
        let mut line = source.line(y);
        for (x, p) in line.iter_mut().enumerate() {
            let light = around.at(y, x, most(p).ln()).exp() / white;
            let gain = pressed(light, range) / light;
            p.iter_mut().for_each(|v| *v = *v * gain + layout.black);
        }
        let (first, second) = lines.split_at_mut(layout.stride);
        for (two, out) in line.chunks_exact(2).zip(first.chunks_exact_mut(5).zip(second.chunks_exact_mut(5))) {
            pack([two[0][0], two[0][1], two[1][0], two[1][1]], out.0);
            pack([two[0][2], two[0][3], two[1][2], two[1][3]], out.1);
        }
    });
    raw.copy_from_slice(&out);
    range
}

/// 0 up to the first limit, 1 from the second on.
fn between(v: f32, limits: [f32; 2]) -> f32 {
    ((v - limits[0]) / (limits[1] - limits[0])).clamp(0.0, 1.0)
}

/// Nothing is darker than one code.
fn most(p: &[f32; 4]) -> f32 {
    p.iter().copied().fold(1.0, f32::max)
}

/// From 0 to `range` into 0 to 1. Beyond the knee the slope starts with 1 and falls.
fn pressed(light: f32, range: f32) -> f32 {
    if light <= KNEE {
        return light;
    }
    let [v, most] = [light, range].map(|v| (v - KNEE) / (1.0 - KNEE));
    KNEE + (1.0 - KNEE) * v * (1.0 + v / (most * most)) / (1.0 + v)
}

struct Source<'a> {
    raw: &'a [u8],
    darker: &'a Darker<'a>,
    layout: &'a Layout,
    flow: Flow,
    white: f32,
}

impl Source<'_> {
    fn squares(&self, raw: &[u8], y: usize) -> Vec<[f32; 4]> {
        let line = |y: usize| unpack(&raw[y * self.layout.stride..][..self.layout.width / 4 * 5]);
        let light = |v: [u16; 4]| v.map(|v| f32::from(v) - self.layout.black);
        let pairs = line(2 * y)
            .zip(line(2 * y + 1))
            .map(|(a, b)| [light([a[0], a[1], b[0], b[1]]), light([a[2], a[3], b[2], b[3]])]);
        pairs.flatten().collect()
    }

    /// Squares of four colours, with the light of the darker frame where one of them is full.
    fn line(&self, y: usize) -> Vec<[f32; 4]> {
        let mut line = self.squares(self.raw, y);
        let (width, height) = (self.layout.width / 2, self.layout.height / 2);
        let mut near: [(usize, Vec<[f32; 4]>); 2] = [(usize::MAX, vec![]), (usize::MAX, vec![])];
        for (x, p) in line.iter_mut().enumerate() {
            let share = between(most(p) / self.white, FULL);
            if share == 0.0 {
                continue;
            }
            let shift = self.flow.at(y as f32 + 0.5, x as f32 + 0.5);
            let (down, right) = (y as f32 + shift[0], x as f32 + shift[1]);
            let (down, right) = (down.clamp(0.0, (height - 1) as f32), right.clamp(0.0, (width - 1) as f32));
            let (top, left) = ((down as usize).min(height - 2), (right as usize).min(width - 2));
            for (i, near) in near.iter_mut().enumerate() {
                if near.0 != top + i {
                    *near = (top + i, self.squares(self.darker.raw, top + i));
                }
            }
            let (v, h) = (down - top as f32, right - left as f32);
            let light: [f32; 4] = from_fn(|c| {
                let across = |line: &[[f32; 4]]| (1.0 - h) * line[left][c] + h * line[left + 1][c];
                ((1.0 - v) * across(&near[0].1) + v * across(&near[1].1)) * self.darker.times
            });
            let share = share * between(most(&light) / self.white, MOVED);
            p.iter_mut().zip(light).for_each(|(p, light)| *p += share * (light - *p));
        }
        line
    }
}

/// For each cell a line from the brightness of a pixel to that of its surroundings.
struct Around {
    columns: usize,
    lines: Vec<[f32; 2]>,
}

impl Around {
    fn new(cells: &[f32], columns: usize) -> Self {
        let mean = means(&cells.iter().map(|v| [*v, v * v]).collect::<Vec<_>>(), columns);
        let line = |[mean, square]: &[f32; 2]| {
            // Squared once more than usual, for a narrower rim beside a hard edge.
            let spread = (square - mean * mean).powi(2);
            let slope = spread / (spread + EDGE.powi(4));
            [slope, mean * (1.0 - slope)]
        };
        Self { columns, lines: means(&mean.iter().map(line).collect::<Vec<_>>(), columns) }
    }

    fn at(&self, y: usize, x: usize, light: f32) -> f32 {
        let place = |v: usize, count: usize| {
            let v = ((v as f32 + 0.5) / CELL as f32 - 0.5).clamp(0.0, (count - 1) as f32);
            let low = (v as usize).min(count - 2);
            (low, v - low as f32)
        };
        let ((top, v), (left, h)) = (place(y, self.lines.len() / self.columns), place(x, self.columns));
        let corner = |down: usize, right: usize| {
            let [slope, rest] = self.lines[(top + down) * self.columns + left + right];
            slope * light + rest
        };
        (1.0 - v) * ((1.0 - h) * corner(0, 0) + h * corner(0, 1)) + v * ((1.0 - h) * corner(1, 0) + h * corner(1, 1))
    }
}

/// Over the surroundings of each cell, as far as they are inside.
fn means(cells: &[[f32; 2]], columns: usize) -> Vec<[f32; 2]> {
    let rows = cells.len() / columns;
    let along = |from: &[[f32; 2]], count: usize, place: &dyn Fn(usize) -> usize, out: &mut [[f32; 2]]| {
        for i in 0..count {
            let some = i.saturating_sub(AROUND)..(i + AROUND + 1).min(count);
            let size = some.len() as f32;
            let sum = some.fold([0.0; 2], |sum, j| [sum[0] + from[place(j)][0], sum[1] + from[place(j)][1]]);
            out[place(i)] = sum.map(|v| v / size);
        }
    };
    let (mut across, mut all) = (vec![[0.0; 2]; cells.len()], vec![[0.0; 2]; cells.len()]);
    (0..rows).for_each(|y| along(cells, columns, &|x| y * columns + x, &mut across));
    (0..columns).for_each(|x| along(&across, rows, &|y| y * columns + x, &mut all));
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: Layout = Layout { width: 512, height: 384, stride: 656, black: 64.0, noise: (1.0, 0.1) };

    fn raw(light: impl Fn(usize, usize) -> f32) -> Vec<u8> {
        let mut raw = vec![0; LAYOUT.stride * LAYOUT.height];
        for (y, line) in raw.chunks_mut(LAYOUT.stride).enumerate() {
            for (x, out) in line.chunks_exact_mut(5).take(LAYOUT.width / 4).enumerate() {
                pack(from_fn(|i| light(y, 4 * x + i) + LAYOUT.black), out);
            }
        }
        raw
    }

    fn pixel(raw: &[u8], y: usize, x: usize) -> f32 {
        let four = unpack(&raw[y * LAYOUT.stride + x / 4 * 5..][..5]).next().unwrap();
        f32::from(four[x % 4]) - LAYOUT.black
    }

    /// A window with stripes, four times brighter than white, beside a wall with the same stripes.
    fn room(y: usize, x: usize) -> f32 {
        let stripes = 1.0 + 0.1 * (x as f32 / 8.0).sin() + 0.05 * (y as f32 / 11.0).sin();
        stripes * if (30..384).contains(&y) && (100..512).contains(&x) { 3000.0 } else { 100.0 }
    }

    #[test]
    fn a_window_shows_what_is_behind_it() {
        let moved = raw(|y, x| room(y + 4, x + 6) / 8.0);
        let mut wide = raw(room);
        let darker = Darker { raw: &moved, times: 8.0, noise: LAYOUT.noise };
        let range = widen(&mut wide, &darker, &LAYOUT, 2);
        assert!((3.0..4.2).contains(&range), "{range}");
        let contrast = |raw: &[u8], y: usize, from: usize| {
            let line: Vec<_> = (from..from + 100).map(|x| pixel(raw, y, x)).collect();
            let (least, most) = line.iter().fold((f32::MAX, f32::MIN), |(a, b), v| (a.min(*v), b.max(*v)));
            (most - least) / (most + least)
        };
        let window = contrast(&wide, 210, 260);
        assert!((0.07..0.13).contains(&window) && pixel(&wide, 210, 300) > 600.0, "{window}");
        let rim = (100..200).filter(|x| pixel(&wide, 210, *x) > 950.0).count();
        assert!(rim < 16, "{rim} white pixels beside the edge");
        for (y, x) in [(20, 20), (200, 60), (20, 300), (370, 30)] {
            let (now, light) = (pixel(&wide, y, x), room(y, x));
            assert!((now - light).abs() < 2.0, "{now} instead of {light} at {y} {x}");
        }
    }

    #[test]
    fn a_passer_by_leaves_no_piece_in_the_window() {
        let post = |y: usize, x: usize| if (280..300).contains(&x) { 40.0 } else { room(y, x) };
        let mut wide = raw(room);
        let passing = raw(|y, x| post(y, x) / 8.0);
        widen(&mut wide, &Darker { raw: &passing, times: 8.0, noise: LAYOUT.noise }, &LAYOUT, 2);
        let least = (260..320).map(|x| pixel(&wide, 210, x) as u32).min();
        assert!(least > Some(300), "{least:?}");
    }

    #[test]
    fn nothing_changes_without_bright_parts() {
        let dim = |y: usize, x: usize| room(y, x).min(400.0);
        let mut wide = raw(dim);
        let before = wide.clone();
        let darker = raw(|y, x| dim(y, x) / 4.0);
        assert_eq!(widen(&mut wide, &Darker { raw: &darker, times: 4.0, noise: LAYOUT.noise }, &LAYOUT, 2), 1.0);
        assert!(wide == before);
    }
}
