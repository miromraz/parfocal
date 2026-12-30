//! Straightens the lines that the ultra-wide lens bends. The original does this to photos only,
//! on the finished picture, with a table of its own: neither its photos nor its streams use the
//! warp unit of the noise and sharpening processor for the lens.

use super::{maths::require, Result, Tree};
use std::thread;

/// Points of the table in a row, and rows. They span the whole picture.
const NODES: usize = 33;
/// The size of the picture that the table is for.
const SIZE: [f32; 2] = [4032.0, 3024.0];
/// The original reads nothing closer to the edge, in pixels.
const MARGIN: f32 = 2.00001;
const THREADS: usize = 4;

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
        for (from, to, samples) in [(&from[..luma], to_luma, 1), (&from[luma..], to_chroma, 2)] {
            let rows = (height / samples).div_ceil(THREADS);
            thread::scope(|scope| {
                for (part, to) in to.chunks_mut(rows * stride).enumerate() {
                    scope.spawn(move || {
                        for (i, line) in to.chunks_exact_mut(stride).enumerate() {
                            let places = self.places([width / samples, height / samples], part * rows + i, samples);
                            match samples {
                                1 => read::<1>(from, stride, places, line),
                                _ => read::<2>(from, stride, places, line),
                            }
                        }
                    });
                }
            });
        }
        Ok(())
    }

    /// Where to read the points of a line, in 1/256 of the distance between two samples. There
    /// is a sample for every `step` pixels, and `size` of them.
    fn places(&self, size: [usize; 2], row: usize, step: usize) -> impl Iterator<Item = [usize; 2]> + '_ {
        const CELLS: f32 = (NODES - 1) as f32;
        let v = row as f32 * CELLS / size[1] as f32;
        let line: [[f32; NODES]; 2] = [0, 1].map(|axis| {
            let rows = &self.0[(axis * NODES + v as usize) * NODES..];
            std::array::from_fn(|i| rows[i] + (rows[NODES + i] - rows[i]) * v.fract())
        });
        let step = step as f32;
        let axes = [0, 1].map(|axis| {
            let pixels = size[axis] as f32 * step;
            (pixels / SIZE[axis] / step, MARGIN / step, (pixels - MARGIN) / step)
        });
        (0..size[0]).map(move |column| {
            let u = column as f32 * CELLS / size[0] as f32;
            [0, 1].map(|axis| {
                let (near, next) = (line[axis][u as usize], line[axis][u as usize + 1]);
                let (scale, low, high) = axes[axis];
                let place = ((near + (next - near) * u.fract()) * scale).clamp(low, high);
                // There has to be a next sample.
                ((place * 256.0 + 0.5) as usize).min((size[axis] - 1) * 256 - 1)
            })
        })
    }
}

/// Mix the four samples around each place. One has `BYTES`.
fn read<const BYTES: usize>(from: &[u8], stride: usize, places: impl Iterator<Item = [usize; 2]>, to: &mut [u8]) {
    for ([x, y], to) in places.zip(to.chunks_exact_mut(BYTES)) {
        let at = (y >> 8) * stride + (x >> 8) * BYTES;
        let (upper, lower) = (&from[at..at + 2 * BYTES], &from[at + stride..at + stride + 2 * BYTES]);
        let (right, down) = (x as u32 & 255, y as u32 & 255);
        for (i, to) in to.iter_mut().enumerate() {
            let mix = |line: &[u8]| u32::from(line[i]) * (256 - right) + u32::from(line[i + BYTES]) * right;
            *to = ((mix(upper) * (256 - down) + mix(lower) * down + 32768) >> 16) as u8;
        }
    }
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
                let place = lens.places([width, height], y, 1).nth(x).unwrap();
                // It has them in `f32`, and we in steps of 1/256 pixel.
                let near = expected.unwrap().iter().zip(place).all(|(v, own)| own.abs_diff(*v as usize) <= 1);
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
    fn refuses_other_pictures() {
        let (lens, mut out) = (barrel(), vec![0; 256 * 270]);
        assert!(lens.straighten((240, 136), 256, &[0; 256 * 270], &mut out).is_err());
        assert!(lens.straighten((240, 180), 200, &[0; 256 * 270], &mut out).is_err());
        assert!(lens.straighten((240, 180), 256, &[0; 256 * 200], &mut out).is_err());
        assert!(Lens::new(&Tree::Members(vec![("lens".into(), Tree::List(vec![]))])).is_err());
    }
}
