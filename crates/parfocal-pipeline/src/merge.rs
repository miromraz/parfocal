//! Several raw frames of one scene as one raw frame with less noise.
//!
//! Tiles are found again in the other frames from coarse to fine, and then each frequency of a tile is the mean of
//! the frames that differ from the first by no more than noise. After S. W. Hasinoff et al., "Burst photography for
//! high dynamic range and low-light imaging on mobile cameras" (2016), and A. Monod et al., "An Analysis and
//! Implementation of the HDR+ Burst Denoising Method" (2021).

use four::Four;
use std::{array::from_fn, sync::Mutex, thread};

/// Packed raw frames with 10 bits and four colours in squares of two.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub black: f32,
    /// The variance of the noise of a pixel without light, and how much each code of light adds to it.
    pub noise: (f32, f32),
}

pub(crate) const WHITE: f32 = 1023.0;

pub struct Frame<'a> {
    pub raw: &'a [u8],
    /// How much less light it has than the first one.
    pub times: f32,
    /// Like that of the layout.
    pub noise: (f32, f32),
}

impl Frame<'_> {
    /// Its noise with the light of the first one.
    fn noise(&self) -> (f32, f32) {
        (self.noise.0 * self.times * self.times, self.noise.1 * self.times)
    }

    pub(crate) fn align(&self, first: &[Grey], layout: &Layout, threads: usize) -> Flow {
        let light = |v: u16| ((f32::from(v) - layout.black) * self.times).min(WHITE - layout.black);
        let (a, b) = (layout.noise, self.noise());
        let noise = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
        align(first, &pyramid(self.raw, layout, threads, light), noise, threads)
    }
}

/// `frames` show the scene like the first of them. Returns how many frames like it have as little noise as the result.
pub fn merge(frames: &[Frame], layout: &Layout, threads: usize, merged: &mut [u8]) -> f32 {
    let Some((first, others)) = frames.split_first() else { return 0.0 };
    let base = pyramid(first.raw, layout, threads, |v| f32::from(v) - layout.black);
    let mut flows: Vec<_> = others.iter().map(|_| None).collect();
    // Two at a time, because parts of it are for one thread.
    share(2.min(threads), others.iter().zip(&mut flows), |(frame, flow)| {
        *flow = Some(frame.align(&base, layout, threads));
    });
    let flows: Vec<_> = flows.into_iter().flatten().collect();
    drop(base);
    let used = Mutex::new((0.0, 0));
    let chunks = merged[..layout.stride * layout.height].chunks_mut(2 * CHUNK * layout.stride).enumerate();
    share(threads, chunks, |(i, lines)| {
        let (sum, tiles) = mix(frames, &flows, layout, i * CHUNK, lines);
        let mut used = used.lock().unwrap();
        *used = (used.0 + sum, used.1 + tiles);
    });
    let (sum, tiles) = used.into_inner().unwrap();
    sum / tiles as f32
}

pub(crate) fn share<T: Send>(threads: usize, work: impl Iterator<Item = T> + Send, run: impl Fn(T) + Sync) {
    let work = Mutex::new(work);
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let Some(next) = work.lock().unwrap().next() else { break };
                run(next);
            });
        }
    });
}

/// Four pixels from five bytes, the last of which has the two lowest bits of each.
pub(crate) fn unpack(line: &[u8]) -> impl Iterator<Item = [u16; 4]> + '_ {
    line.chunks_exact(5).map(|b| from_fn(|i| (u16::from(b[i]) << 2) | (u16::from(b[4] >> (2 * i)) & 3)))
}

/// The opposite of `unpack`.
pub(crate) fn pack(pixels: [f32; 4], out: &mut [u8]) {
    out[4] = 0;
    for (i, v) in pixels.into_iter().enumerate() {
        let v = (v + 0.5).clamp(0.0, 1023.0) as u16;
        out[i] = (v >> 2) as u8;
        out[4] |= ((v & 3) as u8) << (2 * i);
    }
}

pub(crate) struct Grey {
    width: usize,
    height: usize,
    data: Vec<f32>,
}

/// How much smaller each level is than the one before. The first has one pixel for the four colours.
const FACTORS: [usize; 4] = [1, 2, 4, 4];

/// `light`: of a pixel, without black.
pub(crate) fn pyramid(raw: &[u8], layout: &Layout, threads: usize, light: impl Fn(u16) -> f32 + Sync) -> Vec<Grey> {
    let (width, height) = (layout.width / 2, layout.height / 2);
    let mut data = vec![0.0; width * height];
    share(threads, data.chunks_mut(width).enumerate(), |(y, out)| {
        let line = |y: usize| unpack(&raw[y * layout.stride..][..layout.width / 4 * 5]);
        for ((out, a), b) in out.chunks_exact_mut(2).zip(line(2 * y)).zip(line(2 * y + 1)) {
            out[0] = [a[0], a[1], b[0], b[1]].map(&light).iter().sum::<f32>() / 4.0;
            out[1] = [a[2], a[3], b[2], b[3]].map(&light).iter().sum::<f32>() / 4.0;
        }
    });
    let mut levels = vec![Grey { width, height, data }];
    for factor in &FACTORS[1..] {
        let fine = &levels[levels.len() - 1];
        let (width, height) = (fine.width / factor, fine.height / factor);
        let mut data = vec![0.0; width * height];
        for (y, out) in data.chunks_mut(width).enumerate() {
            for line in fine.data[y * factor * fine.width..].chunks(fine.width).take(*factor) {
                for (out, cell) in out.iter_mut().zip(line.chunks_exact(*factor)) {
                    *out += cell.iter().sum::<f32>() / (factor * factor) as f32;
                }
            }
        }
        levels.push(Grey { width, height, data });
    }
    levels
}

type Shift = [f32; 2];

/// Where the tiles of the first frame are in another one, down and right.
pub(crate) struct Flow {
    columns: usize,
    step: usize,
    tile: usize,
    shifts: Vec<Shift>,
}

impl Flow {
    /// Between the centres of the tiles.
    pub(crate) fn at(&self, y: f32, x: f32) -> Shift {
        let place = |v: f32, count: usize| {
            let v = ((v - self.tile as f32 / 2.0) / self.step as f32).clamp(0.0, (count - 1) as f32);
            let low = (v as usize).min(count.saturating_sub(2));
            (low, (low + 1).min(count - 1), v - low as f32)
        };
        let ((top, bottom, v), (left, right, h)) = (place(y, self.shifts.len() / self.columns), place(x, self.columns));
        let [a, b, c, d] = [(top, left), (top, right), (bottom, left), (bottom, right)]
            .map(|(y, x)| self.shifts[y * self.columns + x]);
        from_fn(|i| (1.0 - v) * ((1.0 - h) * a[i] + h * b[i]) + v * ((1.0 - h) * c[i] + h * d[i]))
    }
}

const TILE: usize = 16;
/// How far the search goes at most.
const FAR: usize = 2;

/// A square of pixels, and those at the edge go on beyond it.
fn patch<const M: usize>(grey: &Grey, y: isize, x: isize) -> [[f32; M]; M] {
    let (w, h) = (grey.width as isize, grey.height as isize);
    let inside = x >= 0 && x + M as isize <= w;
    let mut out = [[0.0; M]; M];
    for (i, out) in out.iter_mut().enumerate() {
        let line = &grey.data[(y + i as isize).clamp(0, h - 1) as usize * grey.width..][..grey.width];
        if inside {
            out.copy_from_slice(&line[x as usize..][..M]);
        } else {
            *out = from_fn(|j| line[(x + j as isize).clamp(0, w - 1) as usize]);
        }
    }
    out
}

/// Shifts of the tiles of `first` in `other`. A tile only leaves the shift of its surroundings for one that fits
/// better by more than noise.
fn align(first: &[Grey], other: &[Grey], noise: (f32, f32), threads: usize) -> Flow {
    let mut pixels = 4.0 * 32.0 * 32.0;
    let start = whole_shift(&first[3], &other[3]);
    let mut flow = Flow { columns: 1, step: 1, tile: 0, shifts: vec![start] };
    for level in (0..4).rev() {
        let (a, b) = (&first[level], &other[level]);
        let factor = if level == 3 { 1 } else { FACTORS[level + 1] } as f32;
        let guess = |y: f32, x: f32| flow.at(y / factor, x / factor).map(|v| v * factor);
        let noise = (noise.0 / pixels, noise.1 / pixels);
        flow = match level {
            3 => refine::<8, 2>(a, b, 4, noise, guess, threads),
            0 => refine::<TILE, 1>(a, b, 12, noise, guess, threads),
            _ => refine::<TILE, 2>(a, b, 8, noise, guess, threads),
        };
        pixels /= (FACTORS[level] * FACTORS[level]) as f32;
    }
    flow
}

fn whole_shift(a: &Grey, b: &Grey) -> Shift {
    let (w, h) = (a.width as isize, a.height as isize);
    let reach = (w.min(h) / 8).min(6);
    let error = |down: isize, right: isize| {
        let (mut sum, mut count) = (0.0, 0);
        for y in 0.max(-down)..h.min(h - down) {
            for x in 0.max(-right)..w.min(w - right) {
                sum += (a.data[(y * w + x) as usize] - b.data[((y + down) * w + x + right) as usize]).abs();
                count += 1;
            }
        }
        sum / count.max(1) as f32 + 1e-6 * (down * down + right * right) as f32
    };
    let shifts = (-reach..=reach).flat_map(|y| (-reach..=reach).map(move |x| (y, x)));
    let (_, y, x) = shifts.map(|(y, x)| (error(y, x), y, x)).min_by(|a, b| a.0.total_cmp(&b.0)).unwrap();
    [y as f32, x as f32]
}

/// How many standard deviations of noise another place has to be better.
const MARGIN: f32 = 3.0;
/// How far a tile without texture strays from its surroundings, in pixels.
const STRAY: f32 = 0.5;

fn refine<const N: usize, const REACH: isize>(
    a: &Grey,
    b: &Grey,
    step: usize,
    noise: (f32, f32),
    guess: impl Fn(f32, f32) -> Shift + Sync,
    threads: usize,
) -> Flow {
    let [rows, columns] = [a.height, a.width].map(|size| size.saturating_sub(N) / step + 1);
    let mut tiles = vec![([0.0; 2], [0.0; 3]); rows * columns];
    share(threads, tiles.chunks_mut(columns).enumerate(), |(row, line)| {
        for (column, tile) in line.iter_mut().enumerate() {
            let (y, x) = (row * step, column * step);
            let guess = guess((y + N / 2) as f32, (x + N / 2) as f32);
            *tile = track::<N, REACH>(a, b, (y as isize, x as isize), noise, guess);
        }
    });
    let scale = |v: usize, size: usize| (2 * v * step + N) as f32 / size as f32 - 1.0;
    steady(&mut tiles, |i| (scale(i / columns, a.height), scale(i % columns, a.width)));
    Flow { columns, step, tile: N, shifts: tiles.into_iter().map(|t| t.0).collect() }
}

/// The shift of one tile, and how well its texture shows it: the inverse of its covariance.
fn track<const N: usize, const REACH: isize>(
    a: &Grey,
    b: &Grey,
    (y, x): (isize, isize),
    noise: (f32, f32),
    guess: Shift,
) -> (Shift, [f32; 3]) {
    // One more than a tile for what lies between pixels.
    let tile: [[f32; TILE + 1]; TILE + 1] = patch(a, y, x);
    let mut sums = [0.0; N];
    for line in &tile[..N] {
        for j in 0..N {
            sums[j] += line[j];
        }
    }
    let mean = sums.iter().sum::<f32>() / (N * N) as f32;
    let variance = 2.0 * (noise.0 + noise.1 * mean.max(0.0));

    let whole = guess.map(|v| v.round_ties_even() as isize);
    let area: [[f32; TILE + 2 * FAR]; TILE + 2 * FAR] =
        patch(b, y + whole[0] - FAR as isize, x + whole[1] - FAR as isize);
    let error = |down: isize, right: isize| {
        let [down, right] = [down, right].map(|v| (v + FAR as isize) as usize);
        let lines = tile[..N].iter().zip(&area[down..]);
        let fours = lines.flat_map(|(a, b)| a[..N].chunks_exact(4).zip(b[right..][..N].chunks_exact(4)));
        fours.fold(Four::all(0.0), |sum, (a, b)| sum + (Four::of(a) - Four::of(b)).abs()).sum()
    };
    let fee = MARGIN * 0.6 * N as f32 * (2.0 * variance).sqrt();
    let mut best = (error(0, 0), guess);
    for down in -REACH..=REACH {
        for right in -REACH..=REACH {
            let sum = error(down, right) + fee;
            if (down, right) != (0, 0) && sum < best.0 {
                best = (sum, [(whole[0] + down) as f32, (whole[1] + right) as f32]);
            }
        }
    }
    let centre = best.1;

    let around: [[f32; TILE + 1]; TILE + 1] = patch(a, y - 1, x - 1);
    let (mut down, mut right) = ([[0.0; N]; N], [[0.0; N]; N]);
    let slope = |next: &[f32], last: &[f32]| (Four::of(next) - Four::of(last)) * Four::all(0.5);
    for i in 0..N {
        for j in (0..N).step_by(4) {
            slope(&tile[i + 1][j..], &around[i][j + 1..]).put(&mut down[i][j..]);
            slope(&tile[i][j + 1..], &around[i + 1][j..]).put(&mut right[i][j..]);
        }
    }
    let product = |a: &[[f32; N]; N], b: &[[f32; N]; N]| {
        let fours = a.iter().zip(b).flat_map(|(a, b)| a.chunks_exact(4).zip(b.chunks_exact(4)));
        fours.fold(Four::all(0.0), |sum, (a, b)| sum + Four::of(a) * Four::of(b)).sum()
    };
    let keep = variance / (STRAY * STRAY);
    let texture = [product(&down, &down), product(&down, &right), product(&right, &right)];
    let (p, q, r) = (texture[0] + keep, texture[1], texture[2] + keep);
    let scale = 1.0 / (p * r - q * q);
    let mut shift = centre;
    for _ in 0..3 {
        let low = shift.map(f32::floor);
        let other: [[f32; TILE + 1]; TILE + 1] = patch(b, y + low[0] as isize, x + low[1] as isize);
        let [v, h] = [shift[0] - low[0], shift[1] - low[1]];
        let mut off = [[0.0; N]; N];
        let parts = [(1.0 - v) * (1.0 - h), (1.0 - v) * h, v * (1.0 - h), v * h].map(Four::all);
        for i in 0..N {
            let (above, below) = (&other[i], &other[i + 1]);
            for j in (0..N).step_by(4) {
                let corners = [&above[j..], &above[j + 1..], &below[j..], &below[j + 1..]].map(Four::of);
                let between = corners.iter().zip(&parts).fold(Four::all(0.0), |sum, (c, p)| sum + *c * *p);
                (Four::of(&tile[i][j..]) - between).put(&mut off[i][j..]);
            }
        }
        let s = product(&down, &off) + (centre[0] - shift[0]) * keep;
        let t = product(&right, &off) + (centre[1] - shift[1]) * keep;
        shift[0] += ((r * s - q * t) * scale).clamp(-0.5, 0.5);
        shift[1] += ((p * t - q * s) * scale).clamp(-0.5, 0.5);
    }
    let shift = from_fn(|i| shift[i].clamp(centre[i] - 1.0, centre[i] + 1.0));
    // Noise looks like texture too.
    let quiet = variance * (N * N) as f32 / 4.0;
    let [y, x] = [texture[0], texture[2]].map(|v| (1.0 - quiet / v.max(quiet)).sqrt());
    let known = [y * y * texture[0], y * x * texture[1], x * x * texture[2]];
    (shift, known.map(|v| v / variance))
}

/// The terms of a smooth motion of the whole picture, for each direction.
const TERMS: usize = 6;
/// How far tiles are from it without moving by themselves, in pixels.
const LOOSE: f64 = 0.15;

/// A hand moves everything smoothly, so a tile with little texture follows the others, and only one that certainly
/// differs keeps its own shift.
fn steady(tiles: &mut [(Shift, [f32; 3])], place: impl Fn(usize) -> (f32, f32)) {
    let terms = |i: usize| {
        let (y, x) = place(i);
        [1.0, x, y, x * x, x * y, y * y].map(f64::from)
    };
    let every = tiles.len().div_ceil(2000);
    let limited: Vec<_> = tiles
        .iter()
        .step_by(every)
        .map(|(_, k)| k.map(|v| f64::from(v) / (f64::from(k[0] + k[2]) / 200.0).max(1.0)))
        .collect();
    let misfit = |k: &[f64; 3], e: [f64; 2]| k[0] * e[0] * e[0] + 2.0 * k[1] * e[0] * e[1] + k[2] * e[1] * e[1];
    let mut motion = [0.0; 2 * TERMS];
    let rest = |motion: &[f64; 2 * TERMS], i: usize, shift: Shift| -> [f64; 2] {
        let terms = terms(i);
        from_fn(|d| f64::from(shift[d]) - (0..TERMS).map(|t| terms[t] * motion[d * TERMS + t]).sum::<f64>())
    };
    let mut weights = vec![1.0; limited.len()];
    for _ in 0..12 {
        let mut sums = [[0.0; 2 * TERMS + 1]; 2 * TERMS];
        for (i, ((shift, _), k)) in tiles.iter().step_by(every).zip(&limited).enumerate() {
            let (terms, k, [y, x]) = (terms(i * every), k.map(|v| v * weights[i]), shift.map(f64::from));
            for s in 0..TERMS {
                for t in 0..TERMS {
                    let both = terms[s] * terms[t];
                    sums[s][t] += both * k[0];
                    sums[s][TERMS + t] += both * k[1];
                    sums[TERMS + s][t] += both * k[1];
                    sums[TERMS + s][TERMS + t] += both * k[2];
                }
                sums[s][2 * TERMS] += terms[s] * (k[0] * y + k[1] * x);
                sums[TERMS + s][2 * TERMS] += terms[s] * (k[1] * y + k[2] * x);
            }
        }
        for (i, line) in sums.iter_mut().enumerate() {
            line[i] += if i % TERMS == 0 { 0.01 } else { 1.0 };
        }
        motion = solve(sums);
        let some = tiles.iter().step_by(every).zip(&limited).enumerate();
        let off: Vec<_> = some.map(|(i, (t, k))| misfit(k, rest(&motion, i * every, t.0))).collect();
        let mut clear: Vec<_> = off.iter().zip(&limited).filter(|(_, k)| k[0] + k[2] > 4.0).map(|(v, _)| *v).collect();
        let middle = clear.len() / 2;
        let usual = if clear.is_empty() { 0.0 } else { *clear.select_nth_unstable_by(middle, f64::total_cmp).1 };
        for (weight, off) in weights.iter_mut().zip(off) {
            *weight = (1.0 + off / (3.0 * usual).max(4.0)).powi(-2);
        }
    }
    for (i, (shift, k)) in tiles.iter_mut().enumerate() {
        let (k, own) = (k.map(f64::from), rest(&motion, i, *shift));
        if misfit(&k, own) > 16.0 && own[0].hypot(own[1]) > 3.0 * LOOSE {
            continue;
        }
        let firm = 1.0 / (LOOSE * LOOSE);
        let (p, q, r) = (k[0] + firm, k[1], k[2] + firm);
        let (s, t) = (k[0] * own[0] + k[1] * own[1], k[1] * own[0] + k[2] * own[1]);
        let part = [(r * s - q * t) / (p * r - q * q), (p * t - q * s) / (p * r - q * q)];
        *shift = from_fn(|d| (f64::from(shift[d]) - own[d] + part[d]) as f32);
    }
}

/// Equations whose matrix is symmetric and positive, with the right side as last column.
fn solve<const N: usize, const M: usize>(mut lines: [[f64; M]; N]) -> [f64; N] {
    for i in 0..N {
        let pivot = lines[i];
        for (j, line) in lines.iter_mut().enumerate() {
            let factor = line[i] / pivot[i];
            if j != i {
                line.iter_mut().zip(&pivot).for_each(|(v, p)| *v -= factor * p);
            }
        }
    }
    from_fn(|i| lines[i][N] / lines[i][i])
}

/// The size of the tiles of each colour that are merged. They overlap by half.
const SIDE: usize = 8;
/// Lines of a colour in the work for one thread.
const CHUNK: usize = 32;
/// How many lines a tile can be from the others of its chunk, because each line between them costs time. Beyond that,
/// its weight leaves it out.
const FURTHER: f32 = 32.0;
/// Differences up to this many variances of noise count as noise, and with the second more, the other frame has half
/// its weight.
const NOISE: f32 = 1.5;
const HALF: f32 = 2.0;

type Lane = [Four; 2];
type Square = [Lane; SIDE];

fn lane(v: &[f32; SIDE]) -> Lane {
    [Four::of(v), Four::of(&v[4..])]
}

/// The four colours of some lines of a raw frame. Pixels beyond the edges repeat those inside.
struct Band {
    top: isize,
    stride: usize,
    data: Vec<u16>,
}

impl Band {
    fn new(raw: &[u8], layout: &Layout, top: isize, bottom: isize) -> Self {
        let width = layout.width / 2;
        let stride = width + 2 * SIDE;
        let mut data = vec![0; 4 * stride * (bottom - top) as usize];
        for (y, lines) in (top..bottom).zip(data.chunks_exact_mut(4 * stride)) {
            let y = mirror(y, layout.height / 2);
            for (half, lines) in lines.chunks_exact_mut(2 * stride).enumerate() {
                let (left, right) = lines.split_at_mut(stride);
                let line = unpack(&raw[(2 * y + half) * layout.stride..][..layout.width / 4 * 5]);
                let out = left[SIDE..].chunks_exact_mut(2).zip(right[SIDE..].chunks_exact_mut(2));
                for ((left, right), p) in out.zip(line) {
                    left.copy_from_slice(&[p[0], p[2]]);
                    right.copy_from_slice(&[p[1], p[3]]);
                }
                for line in [left, right] {
                    for i in 0..SIDE {
                        line[i] = line[2 * SIDE - 1 - i];
                        line[width + SIDE + i] = line[width + SIDE - 1 - i];
                    }
                }
            }
        }
        Self { top, stride, data }
    }

    fn tile(&self, colour: usize, y: isize, x: isize) -> [[u16; SIDE]; SIDE] {
        let x = (x + SIDE as isize).clamp(0, (self.stride - SIDE) as isize) as usize;
        from_fn(|i| {
            let line = ((y - self.top) as usize + i) * 4 + colour;
            self.data[line * self.stride + x..][..SIDE].try_into().unwrap()
        })
    }
}

fn mirror(y: isize, size: usize) -> usize {
    let y = if y < 0 { -1 - y } else { y };
    (if y >= size as isize { 2 * size as isize - 1 - y } else { y }).clamp(0, size as isize - 1) as usize
}

/// Two colours in one: the spectrum of real numbers leaves room for another in the imaginary part.
#[derive(Clone, Copy)]
struct Spectrum {
    re: Square,
    im: Square,
}

/// Returns the sum of what `merge` returns and the number of tiles.
fn mix(frames: &[Frame], flows: &[Flow], layout: &Layout, top: usize, lines: &mut [u8]) -> (f32, usize) {
    const STEP: usize = SIDE / 2;
    let (width, height) = (layout.width / 2, lines.len() / layout.stride / 2);
    let window: [f32; SIDE] = from_fn(|i| (std::f32::consts::PI * (i as f32 + 0.5) / SIDE as f32).sin());
    let window: Square = from_fn(|i| lane(&window.map(|v| v * window[i])));
    let (rows, columns) = (height.div_ceil(STEP) + 1, width.div_ceil(STEP) + 1);
    let place = |i: usize| (i * STEP) as isize - STEP as isize;

    let shifts: Vec<Vec<Shift>> = flows
        .iter()
        .map(|flow| {
            let centre = |i: usize| (i * STEP) as f32;
            let tiles = (0..rows).flat_map(|row| (0..columns).map(move |column| (row, column)));
            let shifts: Vec<_> = tiles.map(|(row, column)| flow.at(top as f32 + centre(row), centre(column))).collect();
            let mut down: Vec<f32> = shifts.iter().map(|shift| shift[0]).collect();
            let middle = down.len() / 2;
            let middle = *down.select_nth_unstable_by(middle, f32::total_cmp).1;
            shifts.into_iter().map(|[y, x]| [y.clamp(middle - FURTHER, middle + FURTHER), x]).collect()
        })
        .collect();
    let first = top as isize;
    let base = Band::new(frames[0].raw, layout, first + place(0), first + place(rows - 1) + SIDE as isize);
    let others: Vec<_> = frames[1..]
        .iter()
        .zip(&shifts)
        .map(|(frame, shifts)| {
            let rows = shifts.chunks(columns).enumerate();
            let places = rows.flat_map(|(row, line)| line.iter().map(move |s| place(row) + s[0].round() as isize));
            let (low, high) = places.fold((isize::MAX, isize::MIN), |(a, b), v| (a.min(v), b.max(v)));
            let mut band = Band::new(frame.raw, layout, first + low, first + high + SIDE as isize);
            if frame.times > 1.0 {
                // Not more than the white of the first one, or only these have noise there.
                let white = (layout.black + (WHITE - layout.black) / frame.times).round() as u16;
                band.data.iter_mut().for_each(|v| *v = white.min(*v));
            }
            band
        })
        .collect();

    let noises: Vec<_> = frames[1..].iter().map(Frame::noise).collect();
    let stride = width + 2 * SIDE;
    let mut sums = vec![0.0f32; 4 * stride * (rows + 1) * STEP];
    let mut used = 0.0;
    for row in 0..rows {
        for column in 0..columns {
            let (y, x) = (first + place(row), place(column));
            let tiles: [_; 4] = from_fn(|c| base.tile(c, y, x));
            let means = tiles.map(|t| t.iter().flatten().sum::<u16>() as f32 / (SIDE * SIDE) as f32);
            let variance = |noise: (f32, f32)| means.map(|m| noise.0 + noise.1 * (m - layout.black).max(0.0));
            let variances = variance(layout.noise);
            let spread = variances.map(f32::sqrt);
            let load = |tiles: &[[[u16; SIDE]; SIDE]; 4], times: f32| -> [Spectrum; 2] {
                let part = |c: usize| -> Square {
                    let mean = means[c] + (means[c] - layout.black) * (1.0 / times - 1.0);
                    let (mean, scale) = (Four::all(mean), Four::all(times / spread[c]));
                    from_fn(|i| {
                        let line = Four::pair(&tiles[c][i]);
                        from_fn(|j| (line[j] - mean) * scale * window[i][j])
                    })
                };
                from_fn(|k| transform(Spectrum { re: part(2 * k), im: part(2 * k + 1) }))
            };
            let base = load(&tiles, 1.0);
            let mut sum = base;
            let (mut count, mut noise) = (1.0, 1.0);
            for (((other, shifts), frame), own) in others.iter().zip(&shifts).zip(&frames[1..]).zip(&noises) {
                let shift = shifts[row * columns + column];
                let whole = shift.map(f32::round);
                let (y, x) = (y + whole[0] as isize, x + whole[1] as isize);
                let tiles = from_fn(|c| other.tile(c, y, x));
                // With more light, white is less than the white of the first one.
                if frame.times < 1.0 && tiles.as_flattened().as_flattened().iter().any(|v| f32::from(*v) >= WHITE) {
                    add(&mut sum, &base, &base, 1.0);
                    continue;
                }
                let mut tile = load(&tiles, frame.times);
                moved(&mut tile, [shift[0] - whole[0], shift[1] - whole[1]]);
                let more = variance(*own).iter().zip(&variances).map(|(own, first)| own / first).sum::<f32>() / 4.0;
                let share = add(&mut sum, &base, &tile, more);
                count += share;
                noise += share * more;
            }
            used += count * (count / noise);
            let scale = 1.0 / ((1 + others.len()) * SIDE * SIDE) as f32;
            for (k, sum) in sum.into_iter().enumerate() {
                // Exchanged parts turn the direction of the transformation around.
                let back = transform(Spectrum { re: sum.im, im: sum.re });
                for (c, part) in [(2 * k, &back.im), (2 * k + 1, &back.re)] {
                    let (mean, scale) = (Four::all(means[c]), Four::all(scale * spread[c]));
                    for i in 0..SIDE {
                        let line = ((row * STEP + i) * 4 + c) * stride + column * STEP;
                        for (j, out) in sums[line..][..SIDE].chunks_exact_mut(4).enumerate() {
                            let window = window[i][j];
                            (Four::of(out) + (part[i][j] * scale + mean * window) * window).put(out);
                        }
                    }
                }
            }
        }
    }
    for (y, line) in lines.chunks_mut(layout.stride).enumerate() {
        let colour = |c: usize| &sums[(((y / 2) + STEP) * 4 + 2 * (y % 2) + c) * stride + STEP..][..width];
        let pixels = colour(0).chunks_exact(2).zip(colour(1).chunks_exact(2));
        for (out, (a, b)) in line.chunks_exact_mut(5).zip(pixels) {
            pack([a[0], b[0], a[1], b[1]], out);
        }
    }
    (used, rows * columns)
}

/// Move a tile by parts of a pixel.
fn moved(tile: &mut [Spectrum; 2], shift: Shift) {
    let turn = |shift: f32| -> ([f32; SIDE], [f32; SIDE]) {
        let (s, c) = (std::f32::consts::TAU / SIDE as f32 * shift).sin_cos();
        let (c2, s2) = (c * c - s * s, 2.0 * c * s);
        let (c3, s3) = (c2 * c - s2 * s, s2 * c + c2 * s);
        // The highest frequency has no direction.
        ([1.0, c, c2, c3, c2 * c2 - s2 * s2, c3, c2, c], [0.0, s, s2, s3, 0.0, -s3, -s2, -s])
    };
    let (down, right) = (turn(shift[0]), turn(shift[1]));
    let (cos, sin) = (lane(&right.0), lane(&right.1));
    for i in 0..SIDE {
        let (c, s) = (Four::all(down.0[i]), Four::all(down.1[i]));
        for j in 0..2 {
            let (c, s) = (c * cos[j] - s * sin[j], c * sin[j] + s * cos[j]);
            for Spectrum { re, im } in tile.iter_mut() {
                (re[i][j], im[i][j]) = (re[i][j] * c - im[i][j] * s, re[i][j] * s + im[i][j] * c);
            }
        }
    }
}

/// Returns the share of `other` in the sum. What is missing comes from `base`. `more`: times the variance of `base`.
fn add(sum: &mut [Spectrum; 2], base: &[Spectrum; 2], other: &[Spectrum; 2], more: f32) -> f32 {
    // Of one frame, for the sum over four colours and two directions.
    const VARIANCE: f32 = 2.0 * 4.0 * (SIDE * SIDE / 4) as f32;
    let power: Square = from_fn(|i| {
        from_fn(|j| {
            base.iter().zip(other).fold(Four::all(0.0), |sum, (a, b)| {
                let (re, im) = (a.re[i][j] - b.re[i][j], a.im[i][j] - b.im[i][j]);
                sum + re * re + im * im
            })
        })
    });
    let (half, scale, noise) = (Four::all(HALF), Four::all(1.0 / (VARIANCE * (1.0 + more))), Four::all(NOISE));
    let mut share = Four::all(0.0);
    for i in 0..SIDE {
        // The same wave in the other direction.
        let [low, high] = power[(SIDE - i) % SIDE].map(Four::reversed);
        for (j, opposite) in [low.last_and(high), high.last_and(low)].into_iter().enumerate() {
            let excess = ((power[i][j] + opposite) * scale - noise).max(Four::all(0.0));
            let weight = half / (excess + half);
            share = share + weight;
            for ((sum, a), b) in sum.iter_mut().zip(base).zip(other) {
                sum.re[i][j] = sum.re[i][j] + a.re[i][j] + weight * (b.re[i][j] - a.re[i][j]);
                sum.im[i][j] = sum.im[i][j] + a.im[i][j] + weight * (b.im[i][j] - a.im[i][j]);
            }
        }
    }
    share.sum() / (SIDE * SIDE) as f32
}

/// The discrete Fourier transformation in both directions.
fn transform(mut tile: Spectrum) -> Spectrum {
    for _ in 0..2 {
        columns(&mut tile);
        tile = Spectrum { re: turned(&tile.re), im: turned(&tile.im) };
    }
    tile
}

/// Lines become columns.
#[inline(always)]
fn turned(s: &Square) -> Square {
    let part = |i: usize, j: usize| Four::turned([s[i][j], s[i + 1][j], s[i + 2][j], s[i + 3][j]]);
    let [a, b, c, d] = [part(0, 0), part(4, 0), part(0, 1), part(4, 1)];
    from_fn(|i| if i < 4 { [a[i], b[i]] } else { [c[i - 4], d[i - 4]] })
}

type Complex = (Lane, Lane);

/// The sum and the difference.
#[inline(always)]
fn both(a: Complex, b: Complex) -> (Complex, Complex) {
    let sum = (from_fn(|i| a.0[i] + b.0[i]), from_fn(|i| a.1[i] + b.1[i]));
    (sum, (from_fn(|i| a.0[i] - b.0[i]), from_fn(|i| a.1[i] - b.1[i])))
}

/// Turned back by 90 degrees.
#[inline(always)]
fn quarter(a: Complex) -> Complex {
    (a.1, a.0.map(|v| Four::all(0.0) - v))
}

#[inline(always)]
fn eighth(a: Complex) -> Complex {
    let s = Four::all(std::f32::consts::FRAC_1_SQRT_2);
    (from_fn(|i| (a.0[i] + a.1[i]) * s), from_fn(|i| (a.1[i] - a.0[i]) * s))
}

#[inline(always)]
fn four(a: Complex, b: Complex, c: Complex, d: Complex) -> [Complex; 4] {
    let ((p, q), (r, s)) = (both(a, c), both(b, d));
    let ((first, third), (second, fourth)) = (both(p, r), both(q, quarter(s)));
    [first, second, third, fourth]
}

#[inline(always)]
fn columns(tile: &mut Spectrum) {
    let x = |i: usize| (tile.re[i], tile.im[i]);
    let (even, odd) = (four(x(0), x(2), x(4), x(6)), four(x(1), x(3), x(5), x(7)));
    let odd = [odd[0], eighth(odd[1]), quarter(odd[2]), quarter(eighth(odd[3]))];
    for i in 0..SIDE / 2 {
        let (low, high) = both(even[i], odd[i]);
        (tile.re[i], tile.im[i]) = low;
        (tile.re[i + SIDE / 2], tile.im[i + SIDE / 2]) = high;
    }
}

/// Four numbers at once. Compilers do not find this by themselves in the code above, which makes it three times slower.
#[cfg(target_arch = "aarch64")]
mod four {
    use std::{arch::aarch64::*, ops};

    #[derive(Clone, Copy)]
    pub struct Four(float32x4_t);

    macro_rules! operator {
        ($trait:ident, $name:ident, $function:ident) => {
            impl ops::$trait for Four {
                type Output = Self;
                #[inline(always)]
                fn $name(self, other: Self) -> Self {
                    // SAFETY: every processor of this architecture has it.
                    Self(unsafe { $function(self.0, other.0) })
                }
            }
        };
    }
    operator!(Add, add, vaddq_f32);
    operator!(Sub, sub, vsubq_f32);
    operator!(Mul, mul, vmulq_f32);
    operator!(Div, div, vdivq_f32);

    // SAFETY, for all: every processor of this architecture has it, and the lengths are checked.
    impl Four {
        #[inline(always)]
        pub fn all(v: f32) -> Self {
            Self(unsafe { vdupq_n_f32(v) })
        }

        #[inline(always)]
        pub fn of(v: &[f32]) -> Self {
            Self(unsafe { vld1q_f32(v[..4].as_ptr()) })
        }

        #[inline(always)]
        pub fn pair(v: &[u16; 8]) -> [Self; 2] {
            unsafe {
                let v = vld1q_u16(v.as_ptr());
                [vcvtq_f32_u32(vmovl_u16(vget_low_u16(v))), vcvtq_f32_u32(vmovl_high_u16(v))].map(Self)
            }
        }

        #[inline(always)]
        pub fn put(self, to: &mut [f32]) {
            unsafe { vst1q_f32(to[..4].as_mut_ptr(), self.0) }
        }

        #[inline(always)]
        pub fn abs(self) -> Self {
            Self(unsafe { vabsq_f32(self.0) })
        }

        #[inline(always)]
        pub fn max(self, other: Self) -> Self {
            Self(unsafe { vmaxq_f32(self.0, other.0) })
        }

        #[inline(always)]
        pub fn sum(self) -> f32 {
            unsafe { vaddvq_f32(self.0) }
        }

        #[inline(always)]
        pub fn reversed(self) -> Self {
            let v = unsafe { vrev64q_f32(self.0) };
            Self(unsafe { vextq_f32::<2>(v, v) })
        }

        /// The last of these and the first three of `next`.
        #[inline(always)]
        pub fn last_and(self, next: Self) -> Self {
            Self(unsafe { vextq_f32::<3>(self.0, next.0) })
        }

        #[inline(always)]
        pub fn turned(v: [Self; 4]) -> [Self; 4] {
            unsafe {
                let (a, b) = (vzipq_f32(v[0].0, v[2].0), vzipq_f32(v[1].0, v[3].0));
                let (low, high) = (vzipq_f32(a.0, b.0), vzipq_f32(a.1, b.1));
                [low.0, low.1, high.0, high.1].map(Self)
            }
        }
    }
}

#[cfg(not(target_arch = "aarch64"))]
mod four {
    use std::{array::from_fn, ops};

    #[derive(Clone, Copy)]
    pub struct Four([f32; 4]);

    macro_rules! operator {
        ($trait:ident, $name:ident, $operator:tt) => {
            impl ops::$trait for Four {
                type Output = Self;
                fn $name(self, other: Self) -> Self {
                    Self(from_fn(|i| self.0[i] $operator other.0[i]))
                }
            }
        };
    }
    operator!(Add, add, +);
    operator!(Sub, sub, -);
    operator!(Mul, mul, *);
    operator!(Div, div, /);

    impl Four {
        pub fn all(v: f32) -> Self {
            Self([v; 4])
        }

        pub fn of(v: &[f32]) -> Self {
            Self(from_fn(|i| v[i]))
        }

        pub fn pair(v: &[u16; 8]) -> [Self; 2] {
            from_fn(|i| Self(from_fn(|j| f32::from(v[4 * i + j]))))
        }

        pub fn put(self, to: &mut [f32]) {
            to[..4].copy_from_slice(&self.0);
        }

        pub fn abs(self) -> Self {
            Self(self.0.map(f32::abs))
        }

        pub fn max(self, other: Self) -> Self {
            Self(from_fn(|i| self.0[i].max(other.0[i])))
        }

        pub fn sum(self) -> f32 {
            self.0.iter().sum()
        }

        pub fn reversed(self) -> Self {
            Self(from_fn(|i| self.0[3 - i]))
        }

        /// The last of these and the first three of `next`.
        pub fn last_and(self, next: Self) -> Self {
            Self([self.0[3], next.0[0], next.0[1], next.0[2]])
        }

        pub fn turned(v: [Self; 4]) -> [Self; 4] {
            from_fn(|i| Self(from_fn(|j| v[j].0[i])))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: Layout = Layout { width: 512, height: 384, stride: 656, black: 64.0, noise: (4.0, 0.5) };

    struct Random(u64);

    impl Random {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 40) as f32 / (1u64 << 24) as f32
        }

        fn normal(&mut self) -> f32 {
            (0..12).map(|_| self.next()).sum::<f32>() - 6.0
        }
    }

    fn pack(pixels: &[f32]) -> Vec<u8> {
        let mut raw = vec![0; LAYOUT.stride * LAYOUT.height];
        for (out, line) in raw.chunks_mut(LAYOUT.stride).zip(pixels.chunks(LAYOUT.width)) {
            for (out, p) in out.chunks_exact_mut(5).zip(line.chunks_exact(4)) {
                for i in 0..4 {
                    let v = (p[i] + 0.5).clamp(0.0, 1023.0) as u16;
                    out[i] = (v >> 2) as u8;
                    out[4] |= ((v & 3) as u8) << (2 * i);
                }
            }
        }
        raw
    }

    /// Waves in all directions, seen from another place.
    fn scene(down: f32, right: f32) -> Vec<f32> {
        let mut random = Random(5);
        let waves: Vec<[f32; 4]> = (0..24)
            .map(|i| (0.5f32.powi(i % 6), [random.next() - 0.5, random.next() - 0.5, 6.3 * random.next(), 12.0]))
            .map(|(scale, [y, x, start, light])| [y * scale, x * scale, start, light])
            .collect();
        let place = |i: usize| ((i / LAYOUT.width) as f32 + down, (i % LAYOUT.width) as f32 + right);
        let light = |(y, x): (f32, f32)| waves.iter().map(|w| w[3] * (w[0] * y + w[1] * x + w[2]).sin()).sum::<f32>();
        (0..LAYOUT.width * LAYOUT.height).map(|i| 264.0 + light(place(i))).collect()
    }

    fn error(a: &[f32], b: &[f32], counts: impl Fn(usize, usize) -> bool) -> f32 {
        let pixels = a.iter().zip(b).enumerate().filter(|(i, _)| counts(i / LAYOUT.width, i % LAYOUT.width));
        let (sum, count) = pixels.fold((0.0, 0), |(s, n), (_, (a, b))| (s + (a - b) * (a - b), n + 1));
        (sum / count as f32).sqrt()
    }

    fn merged(scenes: &[Vec<f32>]) -> (Vec<f32>, Vec<f32>, f32) {
        merged_with(scenes, &[1.0; 5])
    }

    /// `times`: how much less light each frame has.
    fn merged_with(scenes: &[Vec<f32>], times: &[f32]) -> (Vec<f32>, Vec<f32>, f32) {
        let mut random = Random(1);
        let noisy = |(scene, times): (&Vec<f32>, &f32)| {
            let light = |v: &f32| 64.0 + (v - 64.0) / times;
            let noise = |v: f32| v + random.normal() * (LAYOUT.noise.0 + LAYOUT.noise.1 * (v - 64.0)).sqrt();
            pack(&scene.iter().map(light).map(noise).collect::<Vec<_>>())
        };
        let raws: Vec<_> = scenes.iter().zip(times).map(noisy).collect();
        let frames = raws.iter().zip(times).map(|(raw, times)| Frame { raw, times: *times, noise: LAYOUT.noise });
        let raws: Vec<_> = frames.collect();
        let mut out = vec![0; raws[0].raw.len()];
        let used = merge(&raws, &LAYOUT, 2, &mut out);
        let plain = |raw: &[u8]| -> Vec<f32> {
            let lines = raw.chunks(LAYOUT.stride);
            lines
                .flat_map(|l| unpack(&l[..LAYOUT.width / 4 * 5]).flatten().map(f32::from).collect::<Vec<_>>())
                .collect()
        };
        (plain(raws[0].raw), plain(&out), used)
    }

    #[test]
    fn a_slope_shows_no_shift_along_it() {
        let slope = |y: usize, x: usize| (y + x) as f32 / 4.0;
        let data = (0..64 * 64).map(|i| slope(i / 64, i % 64)).collect();
        let grey = Grey { width: 64, height: 64, data };
        for noise in [0.01, 0.1, 1.0] {
            let (shift, [p, q, r]) = track::<16, 2>(&grey, &grey, (20, 20), (noise, 0.0), [0.0; 2]);
            assert!(p >= 0.0 && p * r >= 0.999 * q * q && shift == [0.0; 2], "{noise}: {p} {q} {r}, {shift:?}");
        }
    }

    #[test]
    fn shifted_frames_lose_their_noise() {
        let shifts = [(0.0, 0.0), (3.4, -5.1), (-9.0, 2.6), (14.7, 11.3), (-21.2, 30.9)];
        let scenes = shifts.map(|(y, x)| scene(y, x));
        let (one, all, used) = merged(&scenes);
        let inside = |y: usize, x: usize| (40..344).contains(&y) && (40..472).contains(&x);
        let (before, after) = (error(&one, &scenes[0], inside), error(&all, &scenes[0], inside));
        assert!(after < 0.5 * before && used > 4.5, "{before} {after}, {used} frames");
    }

    #[test]
    fn frames_with_other_light_merge_and_leave_white_parts() {
        let window = |y: usize, x: usize| (100..200).contains(&y) && (200..300).contains(&x);
        // White for the brighter frames only, and for the first one only.
        for (times, light) in [(0.75, 870.0), (1.4, 1120.0)] {
            let mut scene = scene(0.0, 0.0);
            let pixels = scene.iter_mut().enumerate();
            pixels.filter(|(i, _)| window(i / LAYOUT.width, i % LAYOUT.width)).for_each(|(_, v)| *v = light);
            let (one, all, used) = merged_with(&[(); 5].map(|_| scene.clone()), &[1.0, times, times, times, times]);
            let other = |y: usize, x: usize| !window(y, x);
            let (before, after) = (error(&one, &scene, other), error(&all, &scene, other));
            assert!(after < 0.65 * before && used > 3.0, "{times}: {before} {after}, {used} frames");
            let inside = (0..80 * 80).map(|i| all[(110 + i / 80) * LAYOUT.width + 210 + i % 80]).sum::<f32>() / 6400.0;
            assert!((inside - light.min(WHITE)).abs() < 1.0, "{times}: {inside}");
        }
    }

    #[test]
    fn a_moving_block_leaves_no_ghost() {
        let block = |i: usize, y: usize, x: usize| (150..230).contains(&y) && (100 + 45 * i..180 + 45 * i).contains(&x);
        let scenes: [_; 5] = from_fn(|i| {
            let mut scene = scene(i as f32, 0.0);
            let pixels = scene.iter_mut().enumerate();
            pixels.filter(|(p, _)| block(i, p / LAYOUT.width, p % LAYOUT.width)).for_each(|(_, v)| *v = 700.0);
            scene
        });
        let (one, all, _) = merged(&scenes);
        let (on, trail) = (|y, x| block(0, y, x), |y, x| (1..5).any(|i| block(i, y, x)) && !block(0, y, x));
        for (name, part) in [("block", &on as &dyn Fn(usize, usize) -> bool), ("trail", &trail)] {
            let (before, after) = (error(&one, &scenes[0], part), error(&all, &scenes[0], part));
            assert!(after < before, "{name}: {before} {after}");
        }
    }

    #[test]
    fn one_frame_stays_as_it_is() {
        let raw = pack(&scene(0.0, 0.0));
        let mut out = vec![0; raw.len()];
        assert_eq!(merge(&[Frame { raw: &raw, times: 1.0, noise: LAYOUT.noise }], &LAYOUT, 1, &mut out), 1.0);
        assert!(raw == out);
    }
}
