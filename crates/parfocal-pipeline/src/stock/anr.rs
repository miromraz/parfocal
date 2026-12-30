//! Spatial noise reduction (ANR 1.0): how strongly noise is smoothed inside one picture, for
//! its full size and for each smaller size, without washing out edges and detail.
//!
//! The registers and the 14 parameters of each size are what the original hands over for 8 bit
//! pictures without a margin and without known faces.

mod blend;
mod colour;
mod filter;
mod refine;
mod tuning;

use super::maths::require;
use super::{Picture, Result, Tree};
use tuning::*;

const MAX_PASSES: usize = 4;
const REGISTERS: usize = 327;
/// Parameters of one pass, and where the falloff and the frame are among them.
const PARAMETERS: usize = 14;
const FALLOFF: usize = 5;
const FRAME: usize = 13;
/// The noise model counts from the optical centre in units of 1/16384 of the picture.
const CENTRE_LIMIT: u32 = 16384;

type Registers = [u32; REGISTERS];

/// Settings for the picture and its three smaller sizes. What is not used is zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anr10 {
    pub regs: [[u32; 327]; 4],
    pub iq: [u32; 56],
}

pub fn anr10(entry: &Tree, gain: f64, lux: f64, drc: f64, frame: u32, picture: Picture) -> Result<Anr10> {
    require((1..=MAX_PASSES).contains(&picture.passes), "noise reduction has one to four passes")?;
    let passes = tuning::words(entry, gain, lux, drc, picture.passes)?;
    let mut out = Anr10 { regs: [[0; REGISTERS]; MAX_PASSES], iq: [0; MAX_PASSES * PARAMETERS] };
    let (mut width, mut height) = (picture.width, picture.height);
    for (p, (c, (w, iq))) in passes.iter().zip(out.regs.iter_mut().zip(out.iq.chunks_mut(PARAMETERS))).enumerate() {
        if p > 0 {
            [width, height] = [width, height].map(|side| (side.wrapping_add(7) >> 2) & !1);
        }
        let on = On::of(c);
        if on.any() {
            require(width >= 30 && height >= 26 && (width | height) & 1 == 0, "the picture is too small or odd")?;
            let next = passes.get(p + 1).map(On::of).unwrap_or_default();
            colour::by_colour(c, next, w);
            colour::wide_chroma(c, w);
            blend::with_smaller(c, next, w);
            refine::refine(c, p == 0, w);
            filter::filter(c, next, w);
        }
        iq[0] = on.any().into();
        iq[1] = w[1] & 1;
        iq[2] = (w[1] >> 1) & 1;
        iq[3] = w[34] & 1;
        iq[FRAME] = ((frame << 1) & 0x1fffe) + 23;

        let (x, y, weight) = (c[LENS_X], c[LENS_Y], c[LENS_WEIGHT]);
        if x > CENTRE_LIMIT || y > CENTRE_LIMIT {
            continue;
        }
        if c[LENS] != 0 {
            lens_tables(&passes[0], c, w);
        }
        if c[LENS] == 0 || weight == 0 || weight == 0x10000 {
            w[69] |= 1 << 8;
        } else {
            let falloff = falloff(picture, [x, y], [width, height], weight, 1 << (2 * p));
            iq[FALLOFF..FRAME].copy_from_slice(&falloff);
        }
        pack(w, 325, &c[COLOUR_FACES..][..5], &[0, 1, 2, 3, 4], 1);
        require(c[COLOURS] <= 234, "noise reduction has too many colours")?;
    }
    Ok(out)
}

/// Which of brightness (luma) and colour (chroma) a pass cleans.
#[derive(Debug, Clone, Copy, Default)]
struct On {
    luma: bool,
    chroma: bool,
}

impl On {
    fn of(c: &Words) -> Self {
        Self { luma: c[ANY_LUMA] != 0 && c[LUMA] != 0, chroma: c[ANY_CHROMA] != 0 && c[CHROMA] != 0 }
    }

    fn any(self) -> bool {
        self.luma || self.chroma
    }
}

/// The lowest `width` bits of a value, moved to bit `lsb`.
fn field(value: u32, lsb: u32, width: u32) -> u32 {
    (value & ((1 << width) - 1)) << lsb
}

/// Puts values into empty registers from `word` on, one at each of the bits `lsbs`. Returns the
/// next register.
fn pack(w: &mut Registers, word: usize, values: &[u32], lsbs: &[u32], width: u32) -> usize {
    for (row, out) in values.chunks(lsbs.len()).zip(&mut w[word..]) {
        *out |= row.iter().zip(lsbs).fold(0, |all, (value, lsb)| all | field(*value, *lsb, width));
    }
    word + values.len().div_ceil(lsbs.len())
}

/// `share` 128ths of a value.
fn scale(value: u32, share: u32) -> u32 {
    value.wrapping_mul(share) >> 7
}

fn scale_rounded(value: u32, share: u32) -> u32 {
    value.wrapping_mul(share).wrapping_add(64) >> 7
}

fn byte(value: u32) -> u8 {
    value.min(255) as u8
}

/// Lenses darken towards the corners, so there is more noise there once that is corrected.
/// These tables raise the thresholds with the distance from the centre. A pass has its own
/// tables, or takes those of the full size and pulls them towards 128 (no change).
fn lens_tables(full: &Words, c: &Words, w: &mut Registers) {
    let table = |first: usize, influence: usize| -> [u32; 17] {
        std::array::from_fn(|i| {
            if c[LENS_FROM_FULL] == 0 {
                return c[first + i];
            }
            let share = c[influence];
            share.wrapping_mul(full[first + i]).wrapping_sub(share << 7).wrapping_add(16384) >> 7
        })
    };
    for (i, influence) in [LENS_LUMA_SHARE, LENS_LUMA_SHARE, LENS_CHROMA_SHARE, LENS_CHROMA_SHARE].iter().enumerate() {
        pack(w, 82 + 9 * i, &table(LENS_THRESHOLDS + 17 * i, *influence), &[0, 16], 11);
    }
    // The strength has twice the steps: each second one is the mean of its neighbours.
    let strength = table(LENS_STRENGTH, LENS_STRENGTH_SHARE);
    let fine: [u32; 33] = std::array::from_fn(|i| strength[i / 2].wrapping_add(strength[i.div_ceil(2)]) >> 1);
    pack(w, 118, &fine, &[0, 8, 16, 24], 8);
}

/// The position of one axis relative to the lens centre, and its squared share of the radius.
fn axis(full: u32, centre: u32, size: u32, weight: u32, scale: u32) -> (u32, u64) {
    let sum = ((full.wrapping_mul(centre) >> 4) & 0x0fff_fc00).wrapping_add(scale << 9);
    let position = sum as i32 / (scale << 10) as i32;
    let edge = size.wrapping_sub(1) as i32;
    let mut far = edge.wrapping_sub(position);
    if far <= 0 {
        far = 1i32.wrapping_sub(position).wrapping_sub(size as i32);
    }
    let corner = if i64::from(position).abs() >= i64::from(far) { 0 } else { edge };
    let distance = i64::from(corner.wrapping_sub(position));
    let weighted = ((distance * i64::from(weight as i32)) >> 10) as u64;
    (position as u32, weighted.wrapping_mul(weighted) >> 10)
}

/// The ellipse around the lens centre along which the noise grows: for each axis where it starts
/// and its step for a pixel, then how far both are shifted to fit into the registers.
fn falloff(picture: Picture, centre: [u32; 2], [width, height]: [u32; 2], weight: u32, scale: u32) -> [u32; 8] {
    let weight_y = 0x10000u32.wrapping_sub(weight);
    let (x, square_x) = axis(picture.width, centre[0], width, weight, scale);
    let (y, square_y) = axis(picture.height, centre[1], height, weight_y, scale);
    let radius = (((square_x + square_y) as f64).sqrt().ceil() as u64).max(1);
    let step = |weight: u32| ((0xffff_0000 / radius).wrapping_mul(i64::from(weight as i32) as u64) >> 23) as u32 as i32;
    let (mut step_x, mut step_y) = (step(weight), step(weight_y));
    let (start_x, start_y) = (x.wrapping_neg(), y.wrapping_neg());
    // The original takes the height for x and the width for y.
    let ends_x = [start_x, height.wrapping_sub(1).wrapping_sub(x)];
    let ends_y = [start_y, width.wrapping_sub(1).wrapping_sub(y)];
    let fits = |step: i32, ends: [u32; 2]| {
        (-0x10000..0x10000).contains(&step)
            && ends.iter().all(|end| (step as u32).wrapping_mul(*end).wrapping_add(0x0100_0001) >> 25 == 0)
    };
    let mut shift = 7i32;
    while !(fits(step_x, ends_x) && fits(step_y, ends_y)) {
        shift -= 1;
        step_x /= 2;
        step_y /= 2;
    }
    let start = |step: i32, start: u32| signed((step as u32).wrapping_mul(start).wrapping_add(1) >> 1, 24);
    let (at_x, at_y) = (start(step_x, start_x), start(step_y, start_y));
    [at_x, signed(step_x as u32, 17), at_y, 0, signed(step_y as u32, 17), 0, shift as u32, 0]
}

/// The lowest `width` bits as a signed number.
fn signed(value: u32, width: u32) -> u32 {
    ((value << (32 - width)) as i32 >> (32 - width)) as u32
}

#[cfg(test)]
mod tests {
    use super::super::recorded;
    use super::*;

    const PHOTO: Picture = Picture { width: 4624, height: 3468, passes: 4 };

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn equals_the_recordings() {
        recorded::check("anr", || {
            |tree, input| {
                let picture = recorded::picture(&input[3..]);
                let out = anr10(tree.get("anr10")?, input[0], input[1], input[2], input[6] as u32, picture)?;
                Ok(out.regs.into_iter().flatten().chain(out.iq).collect())
            }
        });
    }

    fn members(all: Vec<(&str, Tree)>) -> Tree {
        Tree::Members(all.into_iter().map(|(name, node)| (name.into(), node)).collect())
    }

    /// Tuning for two scene ranges with two gains each, with a number from `next` for everything.
    fn tuning(mut next: impl FnMut() -> f64) -> Tree {
        let mut list = |count: usize| Tree::List((0..count).map(|_| Tree::Number(next())).collect());
        let range = |from: f64, to: f64| Tree::List(vec![Tree::Number(from), Tree::Number(to)]);
        let mut regions = Vec::new();
        for drc in [range(1.0, 1.5), range(2.0, 4.0)] {
            for gain in [range(1.0, 2.0), range(4.0, 8.0)] {
                let selection =
                    members(vec![("drc_gain", drc.clone()), ("lux_index", range(0.0, 500.0)), ("aec_gain", gain)]);
                let passes = (0..4).map(|_| members(vec![("values", list(539))])).collect();
                regions.push(members(vec![("selection", selection), ("passes", Tree::List(passes))]));
            }
        }
        let fields = |list: &mut dyn FnMut(usize) -> Tree| {
            let field = |(_, count, name): &(usize, usize, &'static str)| match list(*count) {
                Tree::List(mut one) if *count == 1 => (*name, one.remove(0)),
                several => (*name, several),
            };
            members(vec![("fields", members(FIXED.iter().map(field).collect()))])
        };
        let reserve = (0..4).map(|_| fields(&mut list)).collect();
        members(vec![
            ("aec_exp_control", Tree::Text("real_gain".into())),
            ("regions", Tree::List(regions)),
            ("reserve", Tree::List(reserve)),
        ])
    }

    fn numbers(seed: u64, choice: &[f64]) -> impl FnMut() -> f64 + '_ {
        let mut state = seed;
        move || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            choice[(state >> 33) as usize % choice.len()]
        }
    }

    /// Bad tuning gives useless settings, but it does not stop the program.
    #[test]
    fn survives_any_tuning() {
        let extremes = [0.0, 1.0, -1.0, 2.5, 16.0, 129.0, 65536.0, 1e6, -1e6, 2147483648.0, -1e30, 1e30];
        for seed in 0..200 {
            let entry = tuning(numbers(seed, &extremes));
            let _ = anr10(&entry, 3.0, 300.0, 1.7, u32::MAX, PHOTO);
        }
        let run = |value: f64, picture| anr10(&tuning(|| value), 3.0, 300.0, 1.7, 5, picture);
        assert!(run(f64::NAN, PHOTO).is_err() && run(1.0, Picture { passes: 5, ..PHOTO }).is_err());
        assert!(run(1.0, Picture { width: 99, ..PHOTO }).is_err());
        assert!(run(1.0, PHOTO).is_ok_and(|out| out.iq[0] == 1 && out.iq[FRAME] == 33));
        // All switches are off: nothing but the frame, and no noise model for the lens.
        let off = run(0.0, PHOTO).unwrap();
        assert!(off.regs[0].iter().enumerate().all(|(i, w)| *w == if i == 69 { 0x100 } else { 0 }));
        assert_eq!(off.iq[..PARAMETERS], [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 33]);
    }

    /// Mostly the numbers at which the arithmetic takes another way. The sum was calculated with
    /// the Python program from which the reference itself was ported.
    #[test]
    fn takes_every_way_like_the_original() {
        let choice = [
            0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 2.0, 2.0, 3.0, 4.0, 5.0, 6.0, 9.0, 16.0, 40.0, 65.0, 100.0, 127.0, 128.0,
            128.0, 129.0, 255.0, 256.0, 300.0, 1000.0, 2.5, 40000.0,
        ];
        let mut sum = 0u64;
        for seed in 0..300 {
            let entry = tuning(numbers(seed, &choice));
            let picture = Picture { passes: 1 + seed as usize % 4, ..PHOTO };
            let (gain, drc) = ([1.0, 2.7, 3.5, 9.0][seed as usize % 4], [1.0, 1.6, 1.9, 3.0][seed as usize / 4 % 4]);
            let Ok(out) = anr10(&entry, gain, 300.0, drc, seed as u32, picture) else { continue };
            let hash = |hash: u64, value: &u32| (hash ^ u64::from(*value)).wrapping_mul(0x100_0000_01b3);
            sum = sum.wrapping_add(out.regs.iter().flatten().chain(&out.iq).fold(seed, hash));
        }
        assert_eq!(sum, 0xf35c_a617_572d_6233);
    }
}
