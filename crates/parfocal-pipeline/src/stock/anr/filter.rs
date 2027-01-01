//! The main filter. It tells flat areas from edges, and averages along what it finds.

use super::tuning::*;
use super::{field, pack, On, Registers};

pub fn filter(c: &Words, next: On, w: &mut Registers) {
    let on = On::of(c);
    let flatness = [
        on.luma && next.luma && c[LUMA_FLATNESS_SCALE] != 0,
        on.chroma && next.chroma && c[CHROMA_FLATNESS_SCALE] != 0,
    ];
    if flatness[0] {
        let [near, far, _] = flatness_gains(c[LUMA_FLATNESS_SCALE], &LUMA_GAINS);
        for (gains, words) in [(near, &[208, 209, 212, 214][..]), (far, &[210, 211, 213, 215, 216])] {
            words.iter().for_each(|word| w[*word] = gains);
        }
    }
    if flatness[1] {
        let [near, far, furthest] = flatness_gains(c[CHROMA_FLATNESS_SCALE], &CHROMA_GAINS);
        for (gains, words) in [(near, &[242, 243, 246, 248][..]), (far, &[244, 245, 247, 249, 251]), (furthest, &[250])]
        {
            words.iter().for_each(|word| w[*word] = gains);
        }
    }

    luma_kernels(c, w);
    let grey = Grey::of(c);
    if on.chroma {
        w[229] = chroma_derivatives(&c[CHROMA_DERIVATIVES[1]..]);
        w[230] = chroma_derivatives(&c[CHROMA_DERIVATIVES[0]..]);
        chroma_corners(c, w);
        grey_detection(c, grey, w);
    }
    bypasses(c, on, flatness, grey, w);
    if on.luma {
        luma_thresholds(c, w);
    }
    if on.chroma {
        chroma_thresholds(c, grey, w);
    }

    w[71] =
        u32::from(c[GREY_COLOUR_RADIUS] == 0) | field(c[THRESHOLD_BLOCK], 1, 2) | field(c[GREY_SLOPE_RADIUS], 14, 1);
    w[72] = 9;
    if c[SECOND_DERIVATIVE] != 0 {
        let radius = |i: usize| (1 << c[SECOND_DERIVATIVE_RADIUS + i].min(4)) - 1;
        w[196] = (radius(0) << 4) | radius(1);
    }
    for word in [197, 231] {
        w[word] = 0xffff_0000;
        w[word + 1] = 0xff00;
    }
    if c[BY_COLOUR] != 0 {
        for (i, word) in [128, 129, 160, 161].into_iter().enumerate() {
            w[word] = c[COLOUR_FAR + i] & 7;
        }
    }
}

/// Gains in 16ths for the scales 1, 2, 4 and 5, for each kernel size from 1x1 up.
const LUMA_GAINS: [[u32; 4]; 5] =
    [[16, 16, 16, 16], [16, 18, 24, 26], [16, 21, 32, 37], [16, 26, 48, 58], [16, 32, 64, 80]];
const CHROMA_GAINS: [[u32; 4]; 4] = [[16, 16, 16, 16], [16, 19, 26, 29], [16, 25, 44, 53], [16, 32, 64, 80]];

/// A code of 6 bits for each kernel size. The other registers have 3/4 and 1/2 of the gains.
fn flatness_gains(scale: u32, gains: &[[u32; 4]]) -> [u32; 3] {
    let scale = scale.clamp(16, 80);
    let mut words = [0; 3];
    for (i, row) in gains.iter().enumerate() {
        let (low, high, part) = match scale {
            0..=31 => (row[0], row[1], scale - 16),
            32..=63 => (row[1], row[2], (scale - 32) >> 1),
            _ => (row[2], row[3], scale - 64),
        };
        let gain = (((high - low) * part + (low << 4)) >> 4).min(80);
        for (word, gain) in words.iter_mut().zip([gain, ((gain * 3) >> 2).max(16), (gain >> 1).max(16)]) {
            *word |= gain_code(gain) << (6 * i);
        }
    }
    words
}

/// The code with the nearest gain in 16ths. The hardware adds or subtracts two powers of two.
/// Measured on a Galaxy A52 on 2027-01-01, see docs/titan170-tables.md.
fn gain_code(gain: u32) -> u32 {
    let distance = |code: &u32| {
        let (first, second) =
            ([16, 32, 64, 16][((code >> 3) & 3) as usize], [64, 32, 16, 8, 4, 2, 1, 16][(code & 7) as usize]);
        let has: u32 = if code >> 5 == 0 { first + second } else { first.saturating_sub(second) };
        (has.max(gain) << 16) / has.min(gain).max(1)
    };
    (0..64).min_by_key(distance).unwrap_or(0)
}

/// From the tuning, unless the weights add up to more than 256, or ready ones.
fn luma_kernels(c: &Words, w: &mut Registers) {
    const READY_MODE: u32 = 2;
    let size = c[EDGE_KERNEL_SIZE];
    let flat_size = if c[MANUAL_KERNEL] != 0 { c[FLAT_KERNEL_SIZE] } else { 0 };
    if size == 0 && flat_size == 0 {
        return;
    }
    let kernels = [EDGE_KERNEL, FLAT_KERNEL].map(|first| manual_kernel(&c[first..][..12]));
    let modes = match kernels {
        [Some(edge), Some(flat)] if c[MANUAL_KERNEL] != 0 => {
            w[192] = edge;
            w[193] = flat;
            [c[EDGE_KERNEL_COMPLEMENT], c[FLAT_KERNEL_COMPLEMENT]]
        }
        _ => {
            if size != 0 {
                w[192] = gaussian(c[KERNEL_GRAIN], if size <= 3 { size } else { 4 });
            }
            [READY_MODE; 2]
        }
    };
    w[191] = field(size, 0, 3) | field(modes[0], 3, 2) | field(flat_size, 12, 3) | field(modes[1], 15, 2);
    w[194] = luma_derivatives(&c[LUMA_DERIVATIVES[1]..]);
    w[195] = luma_derivatives(&c[LUMA_DERIVATIVES[0]..]);
}

/// A Gaussian whose width leaves as much noise as Android's kernel of that size does. Measured is
/// where the shifts act, that the hardware divides by the sum, and that only the first two can be 3.
fn gaussian(grain: u32, radius: u32) -> u32 {
    /// Of the pixels with each shift, the radius of the kernel and the squared distances.
    const PLACES: [(u32, &[u32]); 11] = [
        (1, &[1]),
        (1, &[2]),
        (2, &[4]),
        (2, &[8]),
        (2, &[5]),
        (3, &[9]),
        (3, &[18]),
        (3, &[10, 13]),
        (4, &[16]),
        (4, &[32]),
        (4, &[17, 20, 25]),
    ];
    let sigma = f64::from(radius) * [0.75, 0.75, 0.7, 0.55][grain.min(3) as usize];
    let wanted = PLACES.map(|(reach, squares)| {
        let sum: f64 = squares.iter().map(|square| (f64::from(*square) / (-2.0 * sigma * sigma)).exp()).sum();
        if reach <= radius {
            sum / squares.len() as f64
        } else {
            0.0
        }
    });
    let sum =
        |weights: &[f64; 11]| weights.iter().zip(SHIFTS).map(|(w, (_, pixels))| w * f64::from(pixels)).sum::<f64>();
    let all = 1.0 + sum(&wanted);
    let kernel = |centre: u32| {
        let mut values = [0; 12];
        values[0] = centre;
        let mut weights = [0.0; 11];
        for (i, wanted) in wanted.iter().enumerate().filter(|(_, wanted)| **wanted > 0.0) {
            values[i + 1] =
                (f64::from(centre) * wanted).log2().round().clamp(0.0, if i < 2 { 3.0 } else { 2.0 }) as u32;
            weights[i] = f64::from(1 << values[i + 1]);
        }
        let total = f64::from(centre) + sum(&weights);
        let errors = std::array::from_fn(|i| (weights[i] / total - wanted[i] / all).powi(2));
        Some(((f64::from(centre) / total - 1.0 / all).powi(2) + sum(&errors), manual_kernel(&values)?))
    };
    (4..48).filter_map(kernel).min_by(|a, b| a.0.total_cmp(&b.0)).map_or(0, |(_, word)| word)
}

/// Where each shift is, and how many pixels have that weight.
const SHIFTS: [(u32, u32); 11] =
    [(3, 4), (6, 4), (9, 4), (11, 4), (13, 8), (15, 4), (17, 4), (19, 16), (21, 4), (23, 4), (25, 24)];

fn manual_kernel(values: &[u32]) -> Option<u32> {
    let centre = values[0];
    let shift = match centre {
        32.. => 5,
        16.. => 4,
        8.. => 3,
        _ => 2,
    };
    let rest = field(centre.wrapping_sub(1 << shift), 0, 4);
    let exponent = (shift + 2) & 3;
    let mut word = exponent | (rest << 27);
    let mut sum = rest + (4 << exponent);
    for (value, (lsb, weight)) in values[1..].iter().zip(SHIFTS) {
        word |= field(*value, lsb, 2);
        sum += weight << (value & 3);
    }
    (sum <= 256).then_some(word)
}

/// Which of the 12 directions count, from `[manual, smallest size, external ones, flags]`.
fn luma_derivatives(tuning: &[u32]) -> u32 {
    if tuning[0] != 0 {
        return field(tuning[3], 0, 24);
    }
    let flags = [0x93_4f3e, 0x93_4f3f, 0x93_4fff, 0x93_ffff].get(tuning[1] as usize).unwrap_or(&0xff_ffff);
    if tuning[2] != 0 {
        flags & 0x6d_b6db
    } else {
        *flags
    }
}

/// The same from `[manual, smallest size, flags]`.
fn chroma_derivatives(tuning: &[u32]) -> u32 {
    if tuning[0] != 0 {
        return field(tuning[2], 0, 16);
    }
    *[0x4f3e, 0x4f3f, 0x4fff].get(tuning[1] as usize).unwrap_or(&0xffff)
}

/// A scale and an offset that change a threshold, multiplied by a sensitivity in 16ths.
fn change(sensitivity: u32, scale: u32, offset: u32, width: u32) -> u32 {
    let times = |value: u32| ((i64::from(sensitivity as i32) * i64::from(value as i32)) >> 4) as i32;
    if sensitivity == 16 {
        return field(scale, 0, 6) | field(offset, 6, width);
    }
    field(times(scale).min(63) as u32, 0, 6) | field(times(offset).clamp(-256, 255) as u32, 6, width)
}

fn chroma_corners(c: &Words, w: &mut Registers) {
    let [y, u, v] = CHROMA_THRESHOLDS.map(|first| first + CHANGES);
    let (luma, chroma) = (c[MEDIAN_CORNER_LUMA], c[MEDIAN_CORNER_CHROMA]);
    w[238] = (luma as i32).min(63) as u32 & 63;
    w[239] = change(luma, c[y], c[y + 1], 11);
    w[240] = change(chroma, c[u], c[u + 1], 9);
    w[241] = change(chroma, c[v], c[v + 1], 9);
}

#[derive(Clone, Copy)]
struct Grey {
    thresholds: bool,
    round: u32,
}

impl Grey {
    fn of(c: &Words) -> Self {
        let mixed = c[GREY_ROUND_SCALE] != 0 || c[GREY_ROUND_OFFSET] != 0;
        Self {
            thresholds: c[GREY_THRESHOLDS] != 0 && c[GREY_TARGET..][..3] != [0; 3],
            round: if mixed { c[GREY_ROUND] } else { 0 },
        }
    }

    fn any(self) -> bool {
        self.thresholds || self.round != 0
    }
}

fn grey_detection(c: &Words, grey: Grey, w: &mut Registers) {
    let ramp = |first: usize| {
        let (low, high) = (c[first], c[first + 1]);
        let span = high.wrapping_sub(low).max(1 + (low >> 3));
        (4096 / span, low.wrapping_add(span >> 1))
    };
    if grey.any() {
        let (slope, middle) = ramp(GREY_SLOPE);
        let slope = slope.min(0xfff);
        w[220] = slope | field(64u32.wrapping_sub(slope.wrapping_mul(middle) >> 6), 16, 12);
        let (slope, middle) = ramp(GREY_COLOUR);
        w[221] = field(slope.wrapping_neg(), 0, 13) | field((slope.wrapping_mul(middle) >> 6) + 32, 16, 11);
    }
    if grey.round != 0 || c[GREY_BLEND] != 0 {
        let limit = c[GREY_NEIGHBOURS];
        let most = limit.wrapping_mul(0xe600).wrapping_add(0x8000) >> 16;
        w[225] = field(c[GREY_CENTRE], 0, 8) | field(limit, 8, 8) | field(most, 16, 8);
        w[226] = field(limit.wrapping_mul(306).wrapping_add(64) >> 7, 0, 10);
    }
}

fn bypasses(c: &Words, on: On, flatness: [bool; 2], grey: Grey, w: &mut Registers) {
    let no_second = c[SECOND_DERIVATIVE] == 0;
    let left_out = [
        (1, !on.luma),
        (2, !on.chroma),
        (5, c[COLOUR_THRESHOLDS_BY_ALL] == 0),
        (9, !on.chroma || !grey.any() && c[GREY_BLEND] == 0),
        (10, !on.luma),
        (11, !on.chroma),
        (12, flatness == [false; 2]),
        (13, c[ALL_THRESHOLDS_BY_COLOUR] == 0),
        (14, c[LUMA_COLOUR_THRESHOLDS] == 0),
        (16, !flatness[0]),
        (17, !flatness[1]),
        (18, on.luma && (!flatness[0] || no_second)),
        (19, no_second),
    ];
    w[69] = left_out.iter().fold(0, |all, (bit, out)| all | (u32::from(*out) << bit));
    w[217] = c[CHROMA_KERNEL_SIZE].min(3);
    if on.chroma {
        w[217] |= 0x8100 | (u32::from(grey.thresholds) << 17);
        if grey.round == 1 {
            w[217] |= (1 << 18) | field(c[GREY_ROUND_SIZE], 6, 2);
        }
    }
}

const CHANGES: usize = 27;

fn threshold_tables(c: &Words, [y, u, v]: [usize; 3], word: usize, w: &mut Registers) {
    let parts = |first: usize| {
        let table = &c[first..first + CHANGES];
        (&table[..17], &table[17..25], &table[25..])
    };
    let (by_luma, by_colour, limits) = parts(y);
    pack(w, word + 3, by_luma, &[0, 10, 20], 10);
    pack(w, word + 9, by_colour, &[0, 16], 11);
    pack(w, word + 13, limits, &[0, 12], 10);
    for (first, word) in [(u, word + 14), (v, word + 23)] {
        let (by_luma, by_colour, limits) = parts(first);
        pack(w, word, by_luma, &[0, 8, 16, 24], 8);
        pack(w, word + 5, by_colour, &[0, 10, 20], 9);
        pack(w, word + 8, limits, &[0, 8], 8);
    }
}

fn threshold_changes(c: &Words, first: usize, words: &[usize], width: u32, w: &mut Registers) {
    for (pair, word) in c[first + CHANGES..].chunks(2).zip(words) {
        w[*word] = field(pair[0], 0, 6) | field(pair[1], 6, width);
    }
}

fn luma_thresholds(c: &Words, w: &mut Registers) {
    w[127] = field(c[LUMA_THRESHOLD_LIMIT], 0, 7);
    threshold_tables(c, LUMA_THRESHOLDS, 127, w);
    let [y, u, v] = LUMA_THRESHOLDS;
    threshold_changes(c, y, &[199, 200, 201, 204, 205], 11, w);
    threshold_changes(c, u, &[202, 206], 9, w);
    threshold_changes(c, v, &[203, 207], 9, w);
}

fn chroma_thresholds(c: &Words, grey: Grey, w: &mut Registers) {
    w[159] = field(c[CHROMA_THRESHOLD_LIMIT], 0, 7);
    threshold_tables(c, CHROMA_THRESHOLDS, 159, w);
    let [y, u, v] = CHROMA_THRESHOLDS;
    threshold_changes(c, y, &[233], 11, w);
    threshold_changes(c, u, &[234, 236], 9, w);
    threshold_changes(c, v, &[235, 237], 9, w);
    w[218] = field(c[MEDIAN_DETAIL_COLOUR], 0, 8) | field(c[MEDIAN_DETAIL_SLOPE], 8, 8);
    w[219] = field(c[MEDIAN_TRIPLE], 0, 12) | field(c[MEDIAN_TRIPLE + 1], 12, 12);
    w[222] = 64;
    if grey.thresholds {
        w[227] = field(c[GREY_TARGET], 0, 10) | field(c[GREY_TARGET + 1], 12, 8) | field(c[GREY_TARGET + 2], 20, 8);
        w[228] = w[227];
    }
    if grey.round == 1 {
        w[223] = field(c[GREY_ROUND_SCALE], 0, 6);
        w[224] = field(c[GREY_ROUND_OFFSET], 0, 7);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_have_the_nearest_gain() {
        // 1 + 4, 1 + 1, 2 - 1/2 and 4 - 1 of the hardware.
        assert_eq!([80, 32, 24, 48].map(gain_code), [0, 2, 3, 1]);
        assert_eq!([19, 22, 25, 44].map(gain_code), [20, 24, 24, 48].map(gain_code));
    }

    #[test]
    fn kernels_are_gaussians() {
        // Weights of 5, 2 and 1
        assert_eq!(gaussian(0, 1), 0x0800_0008);
        assert_eq!([0, 2, 3].map(|grain| gaussian(grain, 4)), [0xa2b_5490, 0x28_cc90, 0x29_54d9]);
    }
}
