//! What Android's camera software on Titan 170 phones calculates for each frame: the settings
//! of the image processor (IFE), of the noise and sharpening processor (IPE) and of the one that
//! develops photos (BPS), from the manufacturer's tuning and the measured light.
//!
//! The tuning is not part of parfocal. Its owner can export it from their own phone. Without
//! it, none of this runs.
//!
//! The arithmetic has to match bit for bit, down to where a value is rounded to `f32`. It was
//! ported from a libcamera fork for the Galaxy A52 (LGPL-2.1-or-later): its `ipe` and
//! `a52q-bps` directories and `camss_bps.cpp`. What counts is the original: the tests named
//! `matches_the_original` compare with what it gave the hardware for the same light, block by
//! block. The others compare many more inputs with the fork. All of them need recordings and
//! tuning, which are not free, so they do not run by default.
//!
//! One part of the original is missing here: it corrects the lens shading of red and blue by the
//! colours of the scene. A service can do it, see `shading_gains` in `IspSettings`.
//!
//! The names of the parts (ANR, TF, LTM, ...) are Qualcomm's.

pub mod anr;
pub mod asf;
pub mod block;
pub mod bps;
pub mod colour;
pub mod ife;
pub mod lens;
pub mod ltm;
pub mod maths;
pub mod merged;
pub mod motion;
pub mod still;
pub mod tf;
mod tree;
pub mod video;

pub use tree::Tree;

/// The tuning lacks something, or a value is outside what the original accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

pub type Result<T> = std::result::Result<T, Refused>;

/// What a program works on: the picture, and how many of its sizes (1/1 to 1/64).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub passes: usize,
}

/// The light and what automatic control made of it, for one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shot {
    /// The sensor's gain.
    pub gain: f64,
    /// Qualcomm's light index: high in the dark, and 23.4 less for twice the light.
    pub lux: f64,
    pub temperature_k: f64,
    /// How many times longer the shadows were exposed than the highlights. 1 without that.
    pub contrast: f64,
    pub digital_gain: f64,
    /// R, G, B
    pub white_balance: [f64; 3],
    /// The colour matrix, row by row, and the first tone curve, if not those of the tuning.
    pub matrix: Option<[f32; 9]>,
    pub tones: Option<[u32; 128]>,
    /// How many times brighter the phone's lamp makes the scene, or 0 without it.
    pub led: f64,
}

/// The gains against the lens's darker edges at the points where the hardware wants them. All
/// lengths are in pixels of the readout.
#[derive(Debug, Clone, PartialEq)]
pub struct ShadingMesh {
    /// From one point to the next there are `cells` of these.
    pub cell: [u32; 2],
    pub cells: u32,
    /// How far the first point is outside of the readout.
    pub outside: [u32; 2],
    /// 17 columns and 13 rows for each of R, Gr, Gb and B.
    pub gains: Vec<f32>,
}

/// Colour temperature in kelvin of light that needs this white balance, for a usual sensor.
pub fn temperature(white_balance: [f64; 3]) -> f64 {
    // To CIE XYZ, then McCamy's formula. libcamera estimates it like this too.
    const XYZ: [[f64; 3]; 3] =
        [[-0.14282, 1.54924, -0.95641], [-0.32466, 1.57837, -0.73191], [-0.68202, 0.77073, 0.56332]];
    let [x, y, z] = XYZ.map(|row| row.iter().zip(white_balance).map(|(m, gain)| m / gain).sum::<f64>());
    let (x, y) = (x / (x + y + z), y / (x + y + z));
    let n = (x - 0.3320) / (0.1858 - y);
    let kelvin = 449.0 * n.powi(3) + 3525.0 * n.powi(2) + 6823.3 * n + 5520.33;
    // Every change makes all settings new, so small ones do not count.
    const STEP: f64 = 50.0;
    if kelvin.is_finite() {
        (kelvin.clamp(2000.0, 10000.0) / STEP).round() * STEP
    } else {
        5000.0
    }
}

#[cfg(test)]
pub(crate) mod recorded {
    use super::{Picture, Result, Tree};
    use std::collections::BTreeMap;

    /// Compare `run` with every recorded case of `name.bin`, for each tuning. `start` makes a
    /// new one for each tuning, so it can keep a state from case to case.
    pub fn check<F: FnMut(&Tree, &[f64]) -> Result<Vec<u32>>>(name: &str, start: impl Fn() -> F) {
        each(name, |camera, tree, cases| {
            let mut run = start();
            for (i, (input, expected)) in cases.into_iter().enumerate() {
                let shown = &input[..input.len().min(16)];
                compare(run(tree, &input), expected, &format!("{camera} {name} case {i} {shown:?}"));
            }
        });
    }

    /// Compare the blocks of settings that `run` makes with those that the original software gave
    /// the hardware in the same light. Each has a number. The recording has some parts of them:
    /// the block's number, the first byte, how many bytes, and the bytes. No bytes from the start
    /// stand for a block that has to be missing.
    pub fn stock<F: FnMut(&Tree, &[f64]) -> Result<Vec<(u32, Vec<u8>)>>>(name: &str, start: impl Fn() -> F) {
        let mut wrong = false;
        each(&format!("stock-{name}"), |camera, tree, cases| {
            let mut run = start();
            // For each block: frames, frames with a difference, and the first difference.
            let mut blocks = BTreeMap::<u32, (u32, u32, String)>::new();
            for (i, (input, expected)) in cases.into_iter().enumerate() {
                let made = run(tree, &input).unwrap_or_else(|why| panic!("{camera} {name} case {i}: {}", why.0));
                let expected = expected.unwrap();
                let mut rest = &expected[..];
                while let [id, first, length, after @ ..] = rest {
                    let (words, after) = after.split_at(length.div_ceil(4) as usize);
                    rest = after;
                    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(*length as usize).collect();
                    let block = made.iter().find(|(made, _)| made == id);
                    let part = block.and_then(|(_, data)| data.get(*first as usize..)?.get(..bytes.len()));
                    let same = if (*first, *length) == (0, 0) { block.is_none() } else { part == Some(&bytes[..]) };
                    let (frames, bad, example) = blocks.entry(*id).or_default();
                    *frames += 1;
                    if !same {
                        let part = part.unwrap_or_default();
                        let differ: Vec<_> = (0..part.len()).filter(|&i| part[i] != bytes[i]).collect();
                        if *bad == 0 {
                            let at = differ.first().map_or(0, |i| i & !1);
                            let near = |data: &[u8]| data.get(at..data.len().min(at + 8)).map(<[u8]>::to_vec);
                            *example = format!(
                                "case {i} {:.4?}: {} of {length} bytes, at {at} {:?}, not {:?}",
                                &input[..input.len().min(9)],
                                differ.len(),
                                near(part),
                                near(&bytes)
                            );
                        }
                        *bad += 1;
                    }
                }
            }
            let good: Vec<_> =
                blocks.iter().filter(|(_, b)| b.1 == 0).map(|(id, b)| format!("{id:#x}:{}", b.0)).collect();
            println!("{camera} {name}: equal {}", good.join(" "));
            for (id, (frames, bad, example)) in blocks.iter().filter(|(_, b)| b.1 > 0) {
                println!("{camera} {name}: block {id:#x} DIFFERS in {bad} of {frames} frames, {example}");
                wrong = true;
            }
        });
        assert!(!wrong, "{name} differs from the original software");
    }

    type Case = (Vec<f64>, Option<Vec<u32>>);

    /// Read `name.bin` of each camera that has one, beside its tuning.
    ///
    /// A case is a count and that many `f64` inputs, then a count and that many `u32`
    /// results. The count `u32::MAX` stands for a refusal.
    pub fn each(name: &str, mut test: impl FnMut(&str, &Tree, Vec<Case>)) {
        let root = std::env::var("PARFOCAL_RECORDED").expect("PARFOCAL_RECORDED has to name the recordings");
        let mut count = 0;
        for camera in std::fs::read_dir(root).unwrap() {
            let camera = camera.unwrap().path();
            let Ok(data) = std::fs::read(camera.join(name).with_extension("bin")) else { continue };
            let tree = Tree::parse(&std::fs::read(camera.join("tree")).unwrap()).unwrap();
            let (mut rest, mut cases) = (&data[..], vec![]);
            while !rest.is_empty() {
                let count = u32::from_le_bytes(take(&mut rest, 4).try_into().unwrap()) as usize;
                let input =
                    take(&mut rest, 8 * count).chunks(8).map(|b| f64::from_le_bytes(b.try_into().unwrap())).collect();
                let count = u32::from_le_bytes(take(&mut rest, 4).try_into().unwrap());
                let expected = (count != u32::MAX).then(|| {
                    take(&mut rest, 4 * count as usize)
                        .chunks(4)
                        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
                        .collect()
                });
                cases.push((input, expected));
            }
            count += cases.len();
            test(&camera.file_name().unwrap().to_string_lossy(), &tree, cases);
        }
        assert!(count > 0, "no recordings");
        println!("{name}: {count} cases");
    }

    fn take<'a>(data: &mut &'a [u8], count: usize) -> &'a [u8] {
        let (taken, rest) = data.split_at(count);
        *data = rest;
        taken
    }

    fn compare(result: Result<Vec<u32>>, expected: Option<Vec<u32>>, case: &str) {
        match (result, expected) {
            (Ok(got), Some(expected)) => {
                assert_eq!(got.len(), expected.len(), "{case}: number of results");
                let wrong: Vec<usize> = (0..got.len()).filter(|&i| got[i] != expected[i]).collect();
                if let Some(&i) = wrong.first() {
                    panic!("{case}: {} wrong, first {i}: {:#x}, not {:#x}", wrong.len(), got[i], expected[i]);
                }
            }
            (Err(_), None) => {}
            (Ok(_), None) => panic!("{case}: has to be refused"),
            (Err(why), Some(_)) => panic!("{case}: refused: {}", why.0),
        }
    }

    pub fn picture(input: &[f64]) -> Picture {
        Picture { width: input[0] as u32, height: input[1] as u32, passes: input[2] as usize }
    }
}

#[cfg(test)]
mod tests {
    use super::temperature;

    #[test]
    fn temperatures_follow_the_white_balance() {
        // The main camera of the Galaxy A52 under a warm lamp.
        assert_eq!(temperature([1.06, 1.0, 2.57]), 3050.0);
        assert!(temperature([1.9, 1.0, 1.5]) > 4500.0);
        assert_eq!(temperature([0.0, 1.0, 0.0]), 5000.0);
    }
}
