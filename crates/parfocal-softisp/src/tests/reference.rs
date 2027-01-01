//! Scalar oracle, independent of the GPU's tile and word packing.

use super::*;

pub const BLACK: [u32; 4] = [55, 64, 69, 72];
type Rgb = [f32; 3];

pub struct Scene {
    pub packed: Vec<u8>,
    format: PixelFormat,
    order: [usize; 4],
    dn: Vec<u32>,
}

impl Scene {
    pub fn new(f: PixelFormat, order: BayerOrder) -> Self {
        let map = match order {
            BayerOrder::RGGB => [0, 1, 2, 3],
            BayerOrder::GRBG => [1, 0, 3, 2],
            BayerOrder::GBRG => [2, 3, 0, 1],
            BayerOrder::BGGR => [3, 2, 1, 0],
        };
        let mut packed = vec![0x5a; f.size as usize];
        let mut dn = Vec::new();
        for y in 0..f.height {
            for x in 0..f.width {
                let c = map[((y % 2) * 2 + x % 2) as usize];
                let v = match (x, y) {
                    (0..=9, 0..=11) => 0,
                    (10..=21, 0..=11) => 1023,
                    (22..=33, 0..=11) => [870, 240, 240, 149][c],
                    (34..=45, 0..=11) => [330, 222, 222, 915][c],
                    (46..=59, 0..=11) => [730, 925, 925, 861][c],
                    (60..=67, 0..=5) => [1023, 64, 69, 72][c],
                    (60..=67, 6..=11) => [55, 64, 69, 1023][c],
                    (_, 12..=23) => x * 1023 / (f.width - 1),
                    (_, 24..=37) => (510. + 475. * (0.032 * (x * x + y * y) as f32).sin()) as u32,
                    _ => (x * 37 + y * 31 + x * y * 17) % 1024,
                };
                dn.push(v);
                let base = (y * f.stride + x / 4 * 5) as usize;
                packed[base + (x % 4) as usize] = (v >> 2) as u8;
                if x % 4 == 0 {
                    packed[base + 4] = 0;
                }
                packed[base + 4] |= ((v & 3) << (x % 4 * 2)) as u8;
            }
        }
        Self { packed, format: f, order: map, dn }
    }

    fn sample(&self, x: i32, y: i32) -> (usize, u32) {
        let mirror = |a: i32, n: u32| {
            if a < 0 {
                -a
            } else if a >= n as i32 {
                2 * n as i32 - 2 - a
            } else {
                a
            }
        };
        let x = mirror(x, self.format.width);
        let y = mirror(y, self.format.height);
        let c = self.order[((y % 2) * 2 + x % 2) as usize];
        (c, self.dn[y as usize * self.format.width as usize + x as usize].saturating_sub(BLACK[c]))
    }

    pub fn stats(&self, crop: Rect, sequence: u32, step: usize, window: bool) -> FrameStats {
        let mut hist = vec![0; 256];
        let mut sums = [0; 3];
        let (mut count, mut edges, mut level) = (0, 0, 0);
        let read = |x, y| {
            let (c, v) = self.sample(x, y);
            (c, (v as f64 * 1023. / (1023 - BLACK[c]) as f64).round() as u32)
        };
        for y in (0..crop.height - 1).step_by(step) {
            for x in (0..crop.width - 1).step_by(step) {
                let mut cell = [0; 4];
                for j in 0..2 {
                    for i in 0..2 {
                        let xx = crop.left + x as i32 + i;
                        let yy = crop.top + y as i32 + j;
                        let (c, v) = read(xx, yy);
                        cell[c] = v;
                        let centre = (crop.width..3 * crop.width).contains(&(x * 4))
                            && (crop.height..3 * crop.height).contains(&(y * 4));
                        if c == 1
                            && (window || centre)
                            && xx + 2 < crop.left + crop.width as i32
                            && yy + 2 < crop.top + crop.height as i32
                        {
                            edges += (v.abs_diff(read(xx + 2, yy).1) + v.abs_diff(read(xx, yy + 2).1)) / 2;
                            level += v;
                        }
                    }
                }
                let [r, gr, gb, b] = cell;
                let g = (gr + gb).div_ceil(2);
                hist[((54 * r + 183 * g + 19 * b) / 1024) as usize] += 1;
                if cell.iter().all(|v| (1..1023).contains(v)) {
                    for (sum, v) in sums.iter_mut().zip([r, g, b]) {
                        *sum += v;
                    }
                    count += 1;
                }
            }
        }
        FrameStats {
            sequence,
            luma_histogram: hist,
            mean_rgb: sums.map(|v| v as f32 / (1023 * count.max(1)) as f32),
            sharpness: edges as f32 / level.max(1) as f32,
            cells: Default::default(),
        }
    }

    fn linear(&self, x: i32, y: i32) -> f32 {
        let (c, v) = self.sample(x, y);
        v as f32 / (1023 - BLACK[c]) as f32
    }

    fn shade(&self, x: i32, y: i32, grid: Option<&LensShading>) -> f32 {
        let Some(g) = grid else { return 1. };
        let c = self.sample(x, y).0;
        let coord = |i: i32, n: u32, len: usize| {
            let i = i.abs().min(2 * n as i32 - 2 - i);
            let u = i as f32 / (n - 1) as f32 * (len - 1) as f32;
            let col = (u as usize).min(len - 2);
            (col, u - col as f32)
        };
        let (i, u) = coord(x, self.format.width, g.columns);
        let (j, t) = coord(y, self.format.height, g.rows);
        let plane = [&g.r, &g.gr, &g.gb, &g.b][c];
        let row = |r: usize| plane[r * g.columns + i] * (1. - u) + plane[r * g.columns + i + 1] * u;
        row(j) * (1. - t) + row(j + 1) * t
    }

    fn demosaic(&self, x: i32, y: i32, params: &IspParams, grid: Option<&LensShading>) -> Rgb {
        let filter = params.demosaic;
        let v = |i, j| {
            let at = |u, v| self.linear(x + i + u, y + j + v);
            let gain = self.shade(x + i, y + j, grid);
            let centre = at(0, 0);
            let [read, shot] = params.noise;
            if [read, shot] == [0.; 2] {
                return centre * gain;
            }
            let values: [f32; 9] = std::array::from_fn(|k| at((k % 3) as i32 * 2 - 2, (k / 3) as i32 * 2 - 2));
            let mean = values.iter().sum::<f32>() / 9.;
            let variance = values.iter().map(|n| (n - mean).powi(2)).sum::<f32>() / 9.;
            gain * (mean + (centre - mean) * (1. - (read + shot * mean) / variance.max(1e-10)).max(0.))
        };
        let c = self.sample(x, y).0;
        let centre = v(0, 0);
        let (g, other, h, vert) = if filter == Demosaic::Bilinear {
            let h = (v(-1, 0) + v(1, 0)) / 2.;
            let vert = (v(0, -1) + v(0, 1)) / 2.;
            ((h + vert) / 2., (v(-1, -1) + v(-1, 1) + v(1, -1) + v(1, 1)) / 4., h, vert)
        } else {
            // Kernels scaled by 16, reflected at the source boundary.
            let apply = |kernel: [[i8; 5]; 5], transpose: bool| {
                let mut sum = 0.;
                for (j, row) in kernel.iter().enumerate() {
                    for (i, &weight) in row.iter().enumerate() {
                        let (dx, dy) = (i as i32 - 2, j as i32 - 2);
                        if weight != 0 {
                            sum += f32::from(weight) * if transpose { v(dy, dx) } else { v(dx, dy) };
                        }
                    }
                }
                sum / 16.
            };
            let green = [[0, 0, -2, 0, 0], [0, 0, 4, 0, 0], [-2, 4, 8, 4, -2], [0, 0, 4, 0, 0], [0, 0, -2, 0, 0]];
            let opposite = [[0, 0, -3, 0, 0], [0, 4, 0, 4, 0], [-3, 0, 12, 0, -3], [0, 4, 0, 4, 0], [0, 0, -3, 0, 0]];
            let side = [[0, 0, 1, 0, 0], [0, -2, 0, -2, 0], [-2, 8, 10, 8, -2], [0, -2, 0, -2, 0], [0, 0, 1, 0, 0]];
            (apply(green, false), apply(opposite, false), apply(side, false), apply(side, true))
        };
        match c {
            0 => [centre, g, other],
            1 => [h, centre, vert],
            2 => [vert, centre, h],
            _ => [other, g, centre],
        }
    }

    pub fn render(&self, crop: Rect, out: PixelFormat, p: &IspParams, grid: Option<&LensShading>) -> Vec<u8> {
        let mut rgb = Vec::new();
        for y in 0..out.height {
            for x in 0..out.width {
                let axis = |i: u32, span: u32, size: u32| {
                    let pos = (i as f64 + 0.5) * span as f64 / size as f64 - 0.5;
                    (pos.floor() as i32, pos - pos.floor())
                };
                let (left, u) = axis(x, crop.width, out.width);
                let (top, t) = axis(y, crop.height, out.height);
                let mut s = [0.; 3];
                for (dy, fy) in [1. - t, t].into_iter().enumerate() {
                    for (dx, fx) in [1. - u, u].into_iter().enumerate() {
                        if fx * fy == 0. {
                            continue;
                        }
                        let v = self.demosaic(crop.left + left + dx as i32, crop.top + top + dy as i32, p, grid);
                        for (a, b) in s.iter_mut().zip(v) {
                            *a += b * (fx * fy) as f32;
                        }
                    }
                }
                rgb.push(develop(s, p));
            }
        }
        encode(&rgb, out)
    }
}

fn develop(s: Rgb, p: &IspParams) -> Rgb {
    let a: Rgb = std::array::from_fn(|i| s[i] * p.white_balance[i] * p.digital_gain);
    let min = |v: Rgb| v.into_iter().fold(f32::INFINITY, f32::min);
    let smooth = |lo: f32, hi: f32, v: f32| {
        let x = ((v - lo) / (hi - lo)).clamp(0., 1.);
        x * x * (3. - 2. * x)
    };
    let peak = a.into_iter().fold(f32::NEG_INFINITY, f32::max);
    let fade = smooth(0.9, 1., min(s)).max(smooth(0.75, 0.9, min(a)) * smooth(0.98, 1., peak));
    p.colour_matrix.map(|row| {
        let l = row.into_iter().zip(a).map(|(x, y)| x * y).sum::<f32>().clamp(0., 1.);
        let l = l * (1. - fade) + fade;
        if l <= 0.0031308 {
            12.92 * l
        } else {
            1.055 * l.powf(1. / 2.4) - 0.055
        }
    })
}

fn encode(rgb: &[Rgb], out: PixelFormat) -> Vec<u8> {
    let mut bytes = vec![0; out.size as usize];
    let w = out.width as usize;
    let h = out.height as usize;
    let stride = out.stride as usize;
    let yuv = |[r, g, b]: Rgb| {
        let y = 0.299 * r + 0.587 * g + 0.114 * b;
        [255. * y, 128. + 255. * (b - y) / 1.772, 128. + 255. * (r - y) / 1.402]
    };
    for y in 0..h {
        for x in 0..w {
            let p = rgb[y * w + x];
            let line = y * stride;
            if out.fourcc == ARGB8888 {
                let [r, g, b] = p.map(|x| (255. * x).round() as u8);
                bytes[line + 4 * x..line + 4 * x + 4].copy_from_slice(&[b, g, r, 255]);
                continue;
            }
            let nv = out.fourcc == NV12;
            bytes[line + if nv { x } else { 2 * x }] = yuv(p)[0].round() as u8;
            if x % 2 == 1 || (nv && y % 2 == 1) {
                continue;
            }
            for c in [1, 2] {
                let mut sum = 0.;
                let rows = if nv { 2 } else { 1 };
                for j in y..y + rows {
                    for i in x..x + 2 {
                        sum += yuv(rgb[j * w + i])[c];
                    }
                }
                let address = if nv { (h + y / 2) * stride + x + c - 1 } else { line + 2 * x + 2 * c - 1 };
                bytes[address] = (sum / (2 * rows) as f32).round() as u8;
            }
        }
    }
    bytes
}
