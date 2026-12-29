//! Cleaning that depends on the colour, such as skin or sky, and the filter for wide coloured
//! blotches.

use super::blend;
use super::tuning::*;
use super::{field, pack, scale, On, Registers};

const PER_WORD_10: [u32; 3] = [0, 10, 20];
const PER_WORD_11: [u32; 2] = [0, 11];

/// For up to five colours: how to recognise them, and how they change the thresholds.
pub fn by_colour(c: &Words, next: On, w: &mut Registers) {
    let count = c[COLOURS].min(5) as usize;
    if c[BY_COLOUR] == 0 || count == 0 {
        w[252] = 1;
        return;
    }
    let five = |first: usize| &c[first..first + 5];
    w[253] =
        u32::from(c[COLOUR_INPUT] != 0 && next.chroma) | field(c[COLOURS], 1, 3) | field(c[SKIN_EXTERNAL], 4, 1) | 0x20;
    w[255] = 0xf;
    pack(w, 257, five(SATURATION_MODE), &[0, 1, 2, 3, 4], 1);
    pack(w, 271, five(COLOUR_LUMA_START), &PER_WORD_10, 10);
    pack(w, 273, five(COLOUR_LUMA_END), &PER_WORD_10, 10);
    pack(w, 275, five(COLOUR_BOUNDARY), &[0, 4, 8, 12, 16], 4);
    let mut word = 278;
    for (i, thresholds) in c[COLOUR_THRESHOLDS..COLOUR_FACES].chunks(5).enumerate() {
        // Three tables of brightness and scales, then two of colour offsets.
        word = match i % 5 {
            0..=2 => pack(w, word, thresholds, &PER_WORD_11, 11),
            _ => pack(w, word, thresholds, &[0, 9, 18], 9),
        };
    }

    // A range of angles that passes zero is stored the other way round.
    let mut angles: [[u32; 2]; 5] = std::array::from_fn(|i| [c[COLOUR_START + i], c[COLOUR_END + i]]);
    let mut saturations = [[0; 2]; 5];
    let mut direct = [0; 5];
    let mut transitions = [0; 5];
    for i in 0..count {
        direct[i] = (angles[i][0] <= angles[i][1]).into();
        angles[i].sort_unstable();
        saturations[i] =
            [SATURATION_START, SATURATION_END].map(|first| saturation(c[first + i], c[SATURATION_MODE + i]));
        let rest = 16u32.wrapping_sub(c[COLOUR_BOUNDARY + i]);
        transitions[i] = c[COLOUR_TRANSITION + i].checked_div(rest).unwrap_or(0);
    }
    w[256] = field(c[SKIN_MODE], 0, 2) | field(c[SKIN_TRANSITION].checked_div(c[COLOUR_BOUNDARY]).unwrap_or(0), 22, 8);
    if c[SKIN_MODE] == 0 {
        let (limits, slopes) = skin(c);
        saturations[0] = limits;
        w[256] |= (slopes[0] << 2) | (slopes[1] << 12);
    }
    for side in 0..2 {
        pack(w, 258 + 3 * side, &angles.map(|angle| angle[side]), &PER_WORD_11, 11);
        pack(w, 265 + 3 * side, &saturations.map(|saturation| saturation[side]), &PER_WORD_11, 11);
    }
    pack(w, 264, &direct, &[0, 1, 2, 3, 4], 1);
    pack(w, 276, &transitions, &[0, 8, 16, 24], 8);
}

/// A limit in the units of the hardware. Mode 1 measures the distance in another way, which
/// gives larger values.
fn saturation(limit: u32, mode: u32) -> u32 {
    let limit = match mode {
        1 => limit.wrapping_mul(0x12_a038).wrapping_add(0x8_0000) as i32 >> 20,
        _ => limit as i32,
    };
    (limit.wrapping_add(2) >> 2) as u32
}

/// The least and the most saturation of skin in the dark, and how both change with brightness.
fn skin(c: &Words) -> ([u32; 2], [u32; 2]) {
    let level = |i: usize| match c[SATURATION_MODE] {
        0 => c[SKIN_SATURATION + i] << 10,
        _ => (c[SKIN_SATURATION + i].wrapping_mul(1686) as i32 >> 1) as u32,
    };
    let span = c[COLOUR_LUMA_END].wrapping_sub(c[COLOUR_LUMA_START]).max(1) as i32;
    let slope = |i: usize| {
        let rise = level(i).wrapping_sub(level(i + 2)) << 8;
        let slope = i64::from((rise as i32).wrapping_div(span));
        ((slope + 512) >> 10).clamp(0, 255) as u32
    };
    ([2, 3].map(|i| (level(i) as i32 >> 12).clamp(0, 255) as u32), [0, 1].map(slope))
}

/// A median and a bilateral filter over 9x9 and 11x11 pixels, where the colour is flat or grey.
pub fn wide_chroma(c: &Words, w: &mut Registers) {
    if !blend::wide_chroma(c) {
        w[34] = 1;
        return;
    }
    let bilateral = c[BILATERAL] != 0 && c[BILATERAL_MINIMUM] != 6;
    let corners = c[MEDIAN] != 0 && c[MEDIAN_CORNER_LUMA] != 65;
    w[36] = (u32::from(c[GREY_BLEND] == 0) << 2) | (u32::from(!bilateral) << 3) | (u32::from(!corners) << 4);
    w[37] = c[BILATERAL_MINIMUM] & 7;
    for (i, width) in [4, 4, 5, 6].into_iter().enumerate() {
        w[38 + i] = field(c[WIDE_CHROMA_LIMITS + i], 0, width);
    }
    w[42] = c[BILATERAL_SIZE] & 3 | 4;
    if c[MEDIAN] == 0 {
        return;
    }

    // How many neighbours may show detail: fewer when they count more.
    let counts = |first: usize| {
        let (near, far) = (c[first + 1], c[first + 2]);
        (u32::from(c[first] == 0), 128u32.wrapping_sub(near), 128u32.saturating_sub(far.wrapping_mul(near) >> 4))
    };
    let (own, near, far) = counts(MEDIAN_ROUND);
    w[43] = own | field(scale(near, 9), 2, 4) | 0x100 | field(scale(far, 25), 9, 5) | 0x9_0000;
    let (own, near, far) = counts(MEDIAN_DIRECTED);
    let part = |rest: u32, of: u32, lsb: u32, width: u32| field(scale(rest, of) + 1, lsb, width);
    let both = own | part(near, 3, 2, 3) | part(near, 5, 5, 3) | part(near, 9, 8, 4) | part(far, 25, 17, 5);
    w[44] = both | part(far, 15, 12, 5);
    w[45] = both | part(far, 19, 12, 5);
}
