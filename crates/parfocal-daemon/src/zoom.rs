//! The statistics of a zoomed picture, for a driver that always measures the whole readout.

use parfocal_v4l2::Rect;

/// Bytes before the cells of a grid, and of a cell: the sums of red, blue and both greens, how many
/// pixels are in them, and the same for saturated ones, always 0.
const HEAD: usize = 48;
const CELL: usize = 48;
const WHITE: f64 = 16383.0;

/// The smallest part of the readout in its own shape that has everything shown. Stock Android
/// measures the light there, and counts a touch and faces from its corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Window {
    part: Rect,
    readout: (u32, u32),
}

impl Window {
    /// `None` without a zoom. The shape of the picture alone is none.
    pub fn around(shown: Rect, readout: (u32, u32)) -> Option<Self> {
        let (width, height) = readout;
        let share = (f64::from(shown.width) / f64::from(width)).max(f64::from(shown.height) / f64::from(height));
        let side = |start: i32, length: u32, all: u32| {
            let own = (f64::from(all) * share).round() as u32;
            ((start + (length as i32 - own as i32) / 2).clamp(0, (all - own) as i32), own)
        };
        (share < 1.0).then(|| {
            let ((left, width), (top, height)) =
                (side(shown.left, shown.width, width), side(shown.top, shown.height, height));
            Self { part: Rect { left, top, width, height }, readout }
        })
    }

    fn zoom(&self) -> f64 {
        f64::from(self.readout.0) / f64::from(self.part.width)
    }

    /// From fractions of the readout to those of the window.
    pub fn region(&self, [left, top, width, height]: [f32; 4]) -> [f32; 4] {
        let side = |start: f32, length: f32, from: i32, own: u32, all: u32| {
            let at = |v: f32| ((f64::from(v) * f64::from(all) - f64::from(from)) / f64::from(own)).clamp(0.0, 1.0);
            (at(start) as f32, (at(start + length) - at(start)) as f32)
        };
        let Self { part, readout } = self;
        let (x, w) = side(left, width, part.left, part.width, readout.0);
        let (y, h) = side(top, height, part.top, part.height, readout.1);
        [x, y, w, h]
    }

    /// Of an `A3D3` message.
    pub fn faces(&self, message: &mut [u8]) {
        let sides = [
            (self.part.left, self.readout.0),
            (self.part.top, self.readout.1),
            (0, self.readout.0),
            (0, self.readout.1),
        ];
        for face in message[16..][..2 * 10 * 24].chunks_exact_mut(24) {
            for (place, (from, all)) in face[8..].chunks_exact_mut(4).zip(sides) {
                let at = (f64::from(long(place, 0)) - f64::from(from)) * self.zoom();
                place.copy_from_slice(&(at.round().clamp(0.0, all.into()) as u32).to_le_bytes());
            }
        }
    }

    /// Changes a container of the known blocks to what the driver would have measured of the window.
    pub fn statistics(&self, data: &mut [u8]) -> Option<()> {
        let mut blocks = vec![];
        let mut at = 8;
        while at < data.len() {
            blocks.push((at, long(data.get(at..at + 8)?, 0) & 0xffff));
            at += (long(data, at + 4) as usize).max(8);
        }
        let find = |kind| blocks.iter().find(|b| b.1 == kind).map(|b| b.0);
        let (colours, light, rgb, luma) = (find(0x8001)?, find(0x8002)?, find(0x8003)?, find(0x8004)?);
        let grid = Grid::of(self, data.get(light..)?)?;
        let ranks = grid.ranks(&data[light..]);
        for block in [colours, light] {
            let block = &mut data[block..];
            let cells = grid.cells(block)?;
            block[HEAD..HEAD + cells.len()].copy_from_slice(&cells);
        }
        histogram(data.get_mut(luma + 8..luma + 8 + 4096)?, 0, 1, &ranks[3]);
        let rgb = data.get_mut(rgb + 24..rgb + 24 + 3072)?;
        (0..3).for_each(|c| histogram(rgb, c, 3, &ranks[c]));
        Some(())
    }
}

/// How much each column and each row of the driver's grid gives to those of the window.
struct Grid {
    columns: Vec<Vec<(usize, f64)>>,
    rows: Vec<Vec<(usize, f64)>>,
}

impl Grid {
    fn of(window: &Window, block: &[u8]) -> Option<Self> {
        let field = |i: usize| usize::from(u16::from_le_bytes([block[16 + 2 * i], block[17 + 2 * i]]));
        let Window { part, readout } = window;
        let side = |start: i32, own: u32, all: u32, count: usize, cell: usize| {
            let (from, step) = (f64::from(start) / cell as f64, f64::from(own) / f64::from(all));
            let shares = |i: usize| {
                let end = (from + (i + 1) as f64 * step).min(count as f64);
                let begin = (from + i as f64 * step).min(end - step / 2.0);
                let share = |k: usize| (k, (end.min((k + 1) as f64) - begin.max(k as f64)) / (end - begin));
                (begin as usize..end.ceil() as usize).map(share).collect()
            };
            (0..count).map(shares).collect()
        };
        let (columns, rows, width, height) = (field(2), field(3), field(4), field(5));
        (columns * rows > 0 && width * height > 0 && block.len() >= HEAD + CELL * columns * rows).then(|| Self {
            columns: side(part.left, part.width, readout.0, columns, width),
            rows: side(part.top, part.height, readout.1, rows, height),
        })
    }

    fn cells(&self, block: &[u8]) -> Option<Vec<u8>> {
        let source = block.get(HEAD..HEAD + CELL * self.columns.len() * self.rows.len())?;
        let mut out = vec![0; source.len()];
        for (i, cell) in out.chunks_exact_mut(CELL).enumerate() {
            let (row, column) = (&self.rows[i / self.columns.len()], &self.columns[i % self.columns.len()]);
            let (mut sums, mut counts) = ([0.0; 4], [0.0; 4]);
            for (y, down) in row {
                for (x, across) in column {
                    let from = &source[CELL * (y * self.columns.len() + x)..];
                    for c in 0..4 {
                        sums[c] += down * across * f64::from(long(from, 4 * c));
                        counts[c] += down * across * f64::from(short(from, 16 + 2 * c));
                    }
                }
            }
            for c in 0..4 {
                let count = counts[c].round();
                let sum = sums[c].round().min(count * WHITE) as u32;
                cell[4 * c..4 * c + 4].copy_from_slice(&sum.to_le_bytes());
                cell[16 + 2 * c..18 + 2 * c].copy_from_slice(&(count as u16).to_le_bytes());
            }
        }
        Some(out)
    }

    /// How much of each of the driver's cells is in the window, from the darkest cell to the brightest in
    /// red, green, blue and all together.
    fn ranks(&self, block: &[u8]) -> [Vec<f64>; 4] {
        let covered = |side: &[Vec<(usize, f64)>]| {
            let mut covered = vec![0.0; side.len()];
            side.iter().flatten().for_each(|(k, share)| covered[*k] += share);
            covered
        };
        let (across, down) = (covered(&self.columns), covered(&self.rows));
        let cells = block[HEAD..].chunks_exact(CELL).take(across.len() * down.len());
        let full = cells.clone().flat_map(|c| (0..4).map(|i| short(c, 16 + 2 * i))).max().unwrap_or(0).max(1);
        let levels: Vec<[f64; 4]> = cells
            .map(|cell| {
                // The sums leave saturated pixels out.
                let level = |c: usize| f64::from(long(cell, 4 * c)) + f64::from(full - short(cell, 16 + 2 * c)) * WHITE;
                let [r, g, b] = [level(0), (level(2) + level(3)) / 2.0, level(1)];
                [r, g, b, 0.299 * r + 0.587 * g + 0.114 * b]
            })
            .collect();
        std::array::from_fn(|c| {
            let mut order: Vec<usize> = (0..levels.len()).collect();
            order.sort_by(|a, b| levels[*a][c].total_cmp(&levels[*b][c]));
            order.iter().map(|i| across[i % across.len()] * down[i / across.len()]).collect()
        })
    }
}

/// The driver counts single pixels, and only of the whole readout. The darkest cell has the darkest of
/// them, and so on, so those of the cells outside the window go. The sum stays.
fn histogram(data: &mut [u8], first: usize, step: usize, ranks: &[f64]) {
    let bins = || (first..data.len() / 4).step_by(step);
    let all: f64 = bins().map(|i| f64::from(long(data, 4 * i))).sum();
    let share = all / ranks.len() as f64;
    // Of the cells up to this one, and how many pixels of the window are among the darkest `pixels`.
    let mut sums = vec![0.0];
    ranks.iter().for_each(|r| sums.push(sums[sums.len() - 1] + r));
    let within = |pixels: f64| {
        let cells = if share > 0.0 { pixels / share } else { 0.0 };
        let cell = (cells as usize).min(ranks.len() - 1);
        (sums[cell] + (cells - cell as f64) * ranks[cell]) / sums[ranks.len()] * all
    };
    let (mut pixels, mut before) = (0.0, 0.0);
    for i in bins().collect::<Vec<_>>() {
        pixels += f64::from(long(data, 4 * i));
        let now = within(pixels).round();
        data[4 * i..4 * i + 4].copy_from_slice(&((now - before) as u32).to_le_bytes());
        before = now;
    }
}

fn long(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([0, 1, 2, 3].map(|i| data[at + i]))
}

fn short(data: &[u8], at: usize) -> u32 {
    u32::from(u16::from_le_bytes([data[at], data[at + 1]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: (u32, u32) = (4624, 3468);
    const FULL: u16 = 1296;

    fn rect(left: i32, top: i32, width: u32, height: u32) -> Rect {
        Rect { left, top, width, height }
    }

    /// 64 x 48 cells of 72 x 72, each of one level in 0..1024, which is also its bin.
    fn statistics(level: impl Fn(usize, usize) -> u32) -> Vec<u8> {
        let levels: Vec<u32> = (0..3072).map(|i| level(i % 64, i / 64)).collect();
        let grid = |kind: u32| {
            let mut block = [kind, 48 + 48 * 3072, 1, 0].map(u32::to_le_bytes).concat();
            block.extend([0u16, 0, 64, 48, 72, 72].map(u16::to_le_bytes).concat());
            block.resize(HEAD, 0);
            for l in &levels {
                block.extend([l * u32::from(FULL); 4].map(u32::to_le_bytes).concat());
                block.extend([FULL; 4].map(u16::to_le_bytes).concat());
                block.resize(block.len() + 24, 0);
            }
            block
        };
        let counted = |kind: u32, head: usize, colours: usize, bins: usize| {
            let mut counts = vec![0u32; bins * colours];
            levels
                .iter()
                .for_each(|l| (0..colours).for_each(|c| counts[*l as usize * bins / 1024 * colours + c] += 100));
            let mut block = [kind, (head + 4 * counts.len()) as u32].map(u32::to_le_bytes).concat();
            block.resize(head, 0);
            block.extend(counts.iter().flat_map(|c| c.to_le_bytes()));
            block
        };
        let blocks = [counted(0x8004, 8, 1, 1024), grid(0x8001), grid(0x8002), counted(0x8003, 24, 3, 256)].concat();
        [[1, blocks.len() as u32].map(u32::to_le_bytes).concat(), blocks].concat()
    }

    #[test]
    fn a_window_has_the_shape_of_the_readout() {
        for shape in [rect(0, 433, 4624, 2601), rect(578, 0, 3468, 3468), rect(0, 0, 4624, 3468)] {
            assert_eq!(Window::around(shape, MAIN), None);
        }
        let window = Window::around(rect(1156, 1084, 2312, 1300), MAIN).unwrap();
        assert_eq!(window.part, rect(1156, 867, 2312, 1734));
        assert_eq!(window.region([0.375, 0.5, 0.125, 0.25]), [0.25, 0.5, 0.25, 0.5]);
        assert_eq!(window.region([0.0, 0.5, 0.5, 0.5]), [0.0, 0.5, 0.5, 0.5]);
        assert_eq!(Window::around(rect(0, 0, 2312, 1300), MAIN).unwrap().part, rect(0, 0, 2312, 1734));
    }

    #[test]
    fn faces_count_from_the_corner_of_the_window() {
        let mut message = [b"A3D3".to_vec(), vec![0; 496]].concat();
        for list in [16, 256] {
            message[list..list + 24].copy_from_slice(&[7, 800, 1256, 967, 200, 300].map(u32::to_le_bytes).concat());
        }
        Window::around(rect(1156, 867, 2312, 1734), MAIN).unwrap().faces(&mut message);
        for list in [16, 256] {
            assert_eq!([0, 4, 8, 12, 16, 20].map(|i| long(&message, list + i)), [7, 800, 200, 200, 400, 600]);
        }
        assert!(message[40..256].iter().chain(&message[280..]).all(|v| *v == 0));
    }

    #[test]
    fn statistics_are_those_of_the_window() {
        // 8 x 6 parts, so that the edges of the window are edges of cells there and here.
        let scene = |x: usize, y: usize| (40 + 16 * (x / 8 + 8 * (y / 8))) as u32;
        let (whole, half) = ((4608, 3456), rect(1152, 864, 2304, 1728));
        let mut data = statistics(scene);
        Window::around(half, whole).unwrap().statistics(&mut data).unwrap();
        assert!(data == statistics(|x, y| scene(16 + x / 2, 12 + y / 2)));
    }

    #[test]
    fn every_window_keeps_the_numbers_in_their_limits() {
        for shown in [rect(0, 0, 309, 232), rect(4315, 3236, 309, 232), rect(2001, 1111, 1000, 750)] {
            let mut data = statistics(|x, y| (x * y % 1024) as u32);
            let sum = |data: &[u8]| (0..1024).map(|i| u64::from(long(data, 16 + 4 * i))).sum::<u64>();
            let before = sum(&data);
            Window::around(shown, MAIN).unwrap().statistics(&mut data).unwrap();
            assert_eq!(sum(&data), before);
            for cell in data[16 + 4096 + HEAD..].chunks_exact(CELL).take(3072) {
                assert!((0..4).all(|c| short(cell, 16 + 2 * c) == u32::from(FULL)));
            }
        }
        assert!(Window::around(rect(0, 0, 309, 232), MAIN).unwrap().statistics(&mut [0; 100]).is_none());
    }
}
