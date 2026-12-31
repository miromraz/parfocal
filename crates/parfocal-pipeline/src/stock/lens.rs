//! Straightens the lines that the ultra-wide lens bends. The original does this to photos only,
//! on the finished picture, with a table of its own: neither its photos nor its streams use the
//! warp unit of the noise and sharpening processor for the lens.

use super::{maths::require, Result, Tree};
use std::{ops::Range, sync::Mutex, thread};

/// Points of the table in a row, and rows. They span the whole picture.
const NODES: usize = 33;
const CELLS: f32 = (NODES - 1) as f32;
/// The size of the picture that the table is for.
const SIZE: [f32; 2] = [4032.0, 3024.0];
/// The original reads nothing closer to the edge, in pixels.
const MARGIN: f32 = 2.00001;
/// Lines of a part of the work. The parts are small, because a phone has slow and fast processor cores.
const PART: usize = 32;

/// Where to read each point of the picture: all columns, then all rows.
pub struct Lens(Vec<f32>);

impl Lens {
    /// `None` for a camera whose pictures stay as they are.
    pub fn new(tree: &Tree) -> Result<Option<Self>> {
        let Some(table) = tree.member("lens") else { return Ok(None) };
        let table: Vec<f32> = table.numbers()?.into_iter().map(|v| v as f32).collect();
        require(table.len() == 2 * NODES * NODES, "the lens table has a wrong size")?;
        require(table.iter().all(|v| (0.0..=SIZE[0]).contains(v)), "the lens table points outside")?;
        Ok(Some(Self(table)))
    }

    /// `from` and `to` are NV12 pictures whose lines have `stride` bytes.
    pub fn straighten(&self, size: (u32, u32), stride: usize, from: &[u8], to: &mut [u8]) -> Result<()> {
        let (width, height) = (size.0 as usize, size.1 as usize);
        // The original has other tables for other shapes.
        let known =
            width >= 64 && width % 2 == 0 && height % 2 == 0 && (3 * width).abs_diff(4 * height) * 100 < 3 * height;
        require(known && stride >= width, "no lens correction for this size")?;
        let luma = stride * height;
        require(from.len() >= luma * 3 / 2 && to.len() >= luma * 3 / 2, "a picture is too short")?;
        let (to_luma, to_chroma) = to[..luma * 3 / 2].split_at_mut(luma);
        let threads = thread::available_parallelism().map_or(1, |n| n.get());
        for (from, to, samples) in [(&from[..luma], to_luma, 1), (&from[luma..], to_chroma, 2)] {
            let columns = Columns::new(width / samples);
            let parts = Mutex::new(to.chunks_mut(PART * stride).enumerate());
            let work = || {
                let mut places = [vec![0; width / samples], vec![0; width / samples]];
                loop {
                    // Not in the condition of a loop, which would keep the lock.
                    let next = parts.lock().ok().and_then(|mut parts| parts.next());
                    let Some((part, to)) = next else { return };
                    for (i, line) in to.chunks_exact_mut(stride).enumerate() {
                        self.places(&columns, height / samples, part * PART + i, samples, &mut places);
                        let places = places.each_ref().map(Vec::as_slice);
                        match samples {
                            1 => read_all::<1>(from, stride, places, line),
                            _ => read_all::<2>(from, stride, places, line),
                        }
                    }
                }
            };
            thread::scope(|scope| (0..threads).for_each(|_| drop(scope.spawn(work))));
        }
        Ok(())
    }

    /// Where to read the points of a line, in 1/256 of the distance between two samples. There
    /// is a sample for every `step` pixels, and `rows` lines of them.
    fn places(&self, columns: &Columns, rows: usize, row: usize, step: usize, places: &mut [Vec<u32>; 2]) {
        let v = row as f32 * CELLS / rows as f32;
        let step = step as f32;
        for (axis, (places, size)) in places.iter_mut().zip([columns.right.len(), rows]).enumerate() {
            let table = &self.0[(axis * NODES + v as usize) * NODES..];
            let line: [f32; NODES] = std::array::from_fn(|i| table[i] + (table[NODES + i] - table[i]) * v.fract());
            let pixels = size as f32 * step;
            let (scale, low, high) = (pixels / SIZE[axis] / step, MARGIN / step, (pixels - MARGIN) / step);
            // There has to be a next sample.
            let last = (size as u32 - 1) * 256 - 1;
            for (ends, cell) in line.windows(2).zip(&columns.cells) {
                let (near, way) = (ends[0], ends[1] - ends[0]);
                for (place, right) in places[cell.clone()].iter_mut().zip(&columns.right[cell.clone()]) {
                    let at = ((near + way * right) * scale).clamp(low, high);
                    *place = ((at * 256.0 + 0.5) as u32).min(last);
                }
            }
        }
    }
}

/// The columns of a picture between the points of the table.
struct Columns {
    cells: Vec<Range<usize>>,
    /// The way of each to the next point, from 0 to 1.
    right: Vec<f32>,
}

impl Columns {
    fn new(count: usize) -> Self {
        let at = |column: usize| column as f32 * CELLS / count as f32;
        let mut end = 0;
        let cell = |i: usize| {
            let start = end;
            end += (start..count).take_while(|column| at(*column) as usize == i).count();
            start..end
        };
        Self { cells: (0..NODES - 1).map(cell).collect(), right: (0..count).map(|i| at(i).fract()).collect() }
    }
}

/// Mix the four samples around each place. One has `BYTES`.
fn read_all<const BYTES: usize>(from: &[u8], stride: usize, places: [&[u32]; 2], to: &mut [u8]) {
    let done = read_quickly::<BYTES>(from, stride, places, to);
    read::<BYTES>(from, stride, places.map(|axis| &axis[done..]), &mut to[done * BYTES..]);
}

/// The plain way to do that.
fn read<const BYTES: usize>(from: &[u8], stride: usize, [x, y]: [&[u32]; 2], to: &mut [u8]) {
    for ((x, y), to) in x.iter().zip(y).zip(to.chunks_exact_mut(BYTES)) {
        let (x, y) = (*x as usize, *y as usize);
        let at = (y >> 8) * stride + (x >> 8) * BYTES;
        let (upper, lower) = (&from[at..at + 2 * BYTES], &from[at + stride..at + stride + 2 * BYTES]);
        let (right, down) = (x as u32 & 255, y as u32 & 255);
        for (i, to) in to.iter_mut().enumerate() {
            let mix = |line: &[u8]| u32::from(line[i]) * (256 - right) + u32::from(line[i + BYTES]) * right;
            *to = ((mix(upper) * (256 - down) + mix(lower) * down + 32768) >> 16) as u8;
        }
    }
}

/// The same for as many groups of eight places as possible, 2.5 times as fast on a phone. Returns how
/// many places are done.
#[cfg(target_arch = "aarch64")]
fn read_quickly<const BYTES: usize>(from: &[u8], stride: usize, [x, y]: [&[u32]; 2], to: &mut [u8]) -> usize {
    use std::arch::aarch64::*;
    /// Samples of a line that one step looks at.
    const REACH: usize = 16;
    let groups = x.chunks_exact(8).zip(y.chunks_exact(8)).zip(to.chunks_exact_mut(8 * BYTES));
    let done = 8 * groups.len();
    for ((x, y), to) in groups {
        // SAFETY: every aarch64 processor has NEON. `x`, `y`, `to` and `line` are slices with all that
        // is read or written, and these loads and stores need no alignment.
        unsafe {
            let load = |v: &[u32]| (vld1q_u32(v.as_ptr()), vld1q_u32(v[4..].as_ptr()));
            let whole = |(a, b)| vcombine_u16(vshrn_n_u32::<8>(a), vshrn_n_u32::<8>(b));
            let part = |(a, b)| vmovn_u16(vcombine_u16(vmovn_u32(a), vmovn_u32(b)));
            let (columns, rows) = (whole(load(x)), whole(load(y)));
            let (left, top) = (vminvq_u16(columns), vminvq_u16(rows));
            let (width, height) = (vmaxvq_u16(columns) - left, usize::from(vmaxvq_u16(rows) - top));
            let start = usize::from(top) * stride + usize::from(left) * BYTES;
            // The lens bends lines so little that this is rare.
            if usize::from(width) + 2 > REACH
                || height > 1
                || start + (height + 1) * stride + REACH * BYTES > from.len()
            {
                read::<BYTES>(from, stride, [x, y], to);
                continue;
            }
            let near = vmovn_u16(vsubq_u16(columns, vdupq_n_u16(left)));
            let (right, down) = (part(load(x)), vmovl_u8(part(load(y))));
            // All first bytes of the samples, and all second ones.
            let line = |row: usize| {
                let line = &from[start + row * stride..][..REACH * BYTES];
                match BYTES {
                    1 => uint8x16x2_t(vld1q_u8(line.as_ptr()), vdupq_n_u8(0)),
                    _ => vld2q_u8(line.as_ptr()),
                }
            };
            let across = |line| {
                let (a, b) = (vqtbl1_u8(line, near), vqtbl1_u8(line, vadd_u8(near, vdup_n_u8(1))));
                vmlsl_u8(vmlal_u8(vshlq_n_u16::<8>(vmovl_u8(a)), b, right), a, right)
            };
            let half = |a, b, down| vrshrn_n_u32::<16>(vmlsl_u16(vmlal_u16(vshll_n_u16::<8>(a), b, down), a, down));
            let mix = |upper, lower| {
                let (a, b) = (across(upper), across(lower));
                let first = half(vget_low_u16(a), vget_low_u16(b), vget_low_u16(down));
                vmovn_u16(vcombine_u16(first, half(vget_high_u16(a), vget_high_u16(b), vget_high_u16(down))))
            };
            let (upper, lower) = (line(0), line(1));
            let mut mixed = uint8x8x2_t(mix(upper.0, lower.0), mix(upper.1, lower.1));
            if height == 1 {
                let (last, first) = (line(2), vmovn_u16(vceqq_u16(rows, vdupq_n_u16(top))));
                mixed.0 = vbsl_u8(first, mixed.0, mix(lower.0, last.0));
                mixed.1 = vbsl_u8(first, mixed.1, mix(lower.1, last.1));
            }
            match BYTES {
                1 => vst1_u8(to.as_mut_ptr(), mixed.0),
                _ => vst2_u8(to.as_mut_ptr(), mixed),
            }
        }
    }
    done
}

#[cfg(not(target_arch = "aarch64"))]
fn read_quickly<const BYTES: usize>(_: &[u8], _: usize, _: [&[u32]; 2], _: &mut [u8]) -> usize {
    0
}

#[cfg(test)]
mod tests {
    use super::{super::recorded::each, *};

    /// Places along a line of a photo, for the table of the original and by its arithmetic.
    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_original() {
        each("stock-lens", |camera, tree, cases| {
            let lens = Lens::new(tree).unwrap().expect("a lens table");
            for (input, expected) in cases {
                let [width, height, x, y] = input[..].try_into().map(|v: [f64; 4]| v.map(|v| v as usize)).unwrap();
                let mut places = [vec![0; width], vec![0; width]];
                lens.places(&Columns::new(width), height, y, 1, &mut places);
                let place = places.map(|axis| axis[x]);
                // It has them in `f32`, and we in steps of 1/256 pixel.
                let near = expected.unwrap().iter().zip(place).all(|(v, own)| own.abs_diff(*v) <= 1);
                assert!(near, "{camera} {x} {y}: {place:?}");
            }
        });
    }

    #[test]
    fn a_good_lens_changes_nothing() {
        let node = |i: usize| [(i % NODES) as f32 * 126.0, (i / NODES % NODES) as f32 * 94.5][i / (NODES * NODES)];
        let lens = Lens((0..2 * NODES * NODES).map(node).collect());
        let picture: Vec<u8> = (0..240 * 270).map(|i| (i * 7 % 251) as u8).collect();
        let mut out = vec![0; picture.len()];
        lens.straighten((240, 180), 240, &picture, &mut out).unwrap();
        for (i, (new, old)) in out.iter().zip(&picture).enumerate() {
            let (row, column) = (i / 240, i % 240);
            let edge = !(2..238).contains(&column) || !(2..178).contains(&row) && !(181..269).contains(&row);
            assert!(edge || new == old, "{row} {column}");
        }
    }

    /// A lens that shows straight lines as a barrel: 6 % shorter in the corners.
    fn barrel() -> Lens {
        let node = |i: usize| {
            let (x, y) = ((i % NODES) as f32 * 126.0 - 2016.0, (i / NODES % NODES) as f32 * 94.5 - 1512.0);
            let shorter = 1.0 - 0.06 * (x * x + y * y) / (2016.0f32.powi(2) + 1512.0f32.powi(2));
            [2016.0 + x * shorter, 1512.0 + y * shorter][i / (NODES * NODES)]
        };
        Lens((0..2 * NODES * NODES).map(node).collect())
    }

    #[test]
    fn a_pixel_comes_from_where_the_table_says() {
        let (lens, size, stride) = (barrel(), (240, 180), 256);
        // The value of a pixel is its column, or its row.
        for axis in [0, 1] {
            let picture: Vec<u8> = (0..stride * 270)
                .map(|i| match (i / stride, i % stride) {
                    (row, column) if row < 180 => [column, row][axis] as u8,
                    (row, column) => [column / 2, row - 180][axis] as u8,
                })
                .collect();
            let mut out = vec![0; picture.len()];
            lens.straighten(size, stride, &picture, &mut out).unwrap();
            for (x, y) in [(0, 0), (60, 45), (120, 90), (200, 20), (239, 179)] {
                let bent = [(x as f32 / 120.0 - 1.0) * 2016.0, (y as f32 / 90.0 - 1.0) * 1512.0];
                let shorter =
                    1.0 - 0.06 * (bent[0].powi(2) + bent[1].powi(2)) / (2016.0f32.powi(2) + 1512.0f32.powi(2));
                let place = (bent[axis] * shorter / [2016.0, 1512.0][axis] + 1.0) * [120.0, 90.0][axis];
                assert!((f32::from(out[y * stride + x]) - place).abs() < 1.1, "{axis} {x} {y}: {place}");
                let chroma = out[(180 + y / 2) * stride + x / 2 * 2];
                assert!((f32::from(chroma) - place / 2.0).abs() < 1.6, "{axis} {x} {y}: {chroma}, {place}");
            }
        }
    }

    #[test]
    fn the_quick_way_gives_the_same() {
        fn check<const BYTES: usize>(places: [&[u32]; 2], picture: &[u8]) {
            let [mut quick, mut plain] = [vec![0; 203 * BYTES], vec![0; 203 * BYTES]];
            read_all::<BYTES>(picture, 512, places, &mut quick);
            read::<BYTES>(picture, 512, places, &mut plain);
            assert_eq!(quick, plain);
        }
        let mut random = 1u32;
        let mut next = || {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            random >> 8
        };
        let picture: Vec<u8> = (0..512 * 64).map(|_| next() as u8).collect();
        // Along a row, across some, back, and with holes. The last ones end at the last sample.
        for (step_x, step_y) in [(256, 0), (243, 9), (270, -14), (-256, 40), (280, 256), (700, 3), (0, 600)] {
            for _ in 0..50 {
                let place = |step: i32, limit: u32, start: u32| -> Vec<u32> {
                    (0..203).map(|i| (start as i32 + i * step).clamp(0, limit as i32 * 256 - 1) as u32).collect()
                };
                let x = place(step_x, 255, next() % (255 * 256));
                let y = place(step_y, 63, next() % (63 * 256));
                check::<1>([&x, &y], &picture);
                check::<2>([&x, &y], &picture);
            }
        }
    }

    #[test]
    fn refuses_other_pictures() {
        let (lens, mut out) = (barrel(), vec![0; 256 * 270]);
        assert!(lens.straighten((240, 136), 256, &[0; 256 * 270], &mut out).is_err());
        assert!(lens.straighten((240, 180), 200, &[0; 256 * 270], &mut out).is_err());
        assert!(lens.straighten((240, 180), 256, &[0; 256 * 200], &mut out).is_err());
        assert!(Lens::new(&Tree::Members(vec![("lens".into(), Tree::List(vec![]))])).is_err());
    }
}
