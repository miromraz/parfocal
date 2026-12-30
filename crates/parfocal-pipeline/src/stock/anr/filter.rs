//! The main filter. It compares each pixel with its neighbours, tells flat areas from edges, and
//! averages along what it finds. How different a neighbour may be depends on brightness and colour.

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

/// The gains on derivatives when the flatness for the next size is judged: a code of 6 bits for
/// each kernel size. The second and third register have 3/4 and 1/2 of the first one's gains.
fn flatness_gains(scale: u32, gains: &[[u32; 4]]) -> [u32; 3] {
    /// The scales 16 to 80 in the steps that the original has.
    const STEPS: [u32; 65] = [
        16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 32, 32, 33, 34, 35,
        36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55,
        56, 64, 64, 64, 64, 64, 64, 64, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75,
        76, 77, 78, 79, 80,
    ];
    /// What the hardware calls a gain of 0 to 80 16ths.
    const CODES: [u32; 81] = [
        32, 32, 32, 35, 35, 35, 35, 35, 35, 35, 36, 36, 36, 37, 37, 38, 42, 6, 5, 4,
        4, 4, 3, 3, 3, 3, 44, 44, 44, 45, 45, 46, 2, 14, 13, 12, 12, 12, 11, 11,
        11, 11, 11, 11, 1, 1, 1, 1, 1, 1, 1, 1, 51, 51, 51, 51, 51, 51, 52, 52,
        52, 53, 53, 54, 9, 22, 21, 20, 20, 20, 19, 19, 19, 19, 19, 19, 0, 0, 0, 0,
        0,
    ];
    let step = STEPS[scale.clamp(16, 80) as usize - 16];
    let mut words = [0; 3];
    for (i, row) in gains.iter().enumerate() {
        let (low, high, part) = match step {
            0..=30 => (row[0], row[1], step - 16),
            31..=56 => (row[1], row[2], (step - 32) >> 1),
            _ => (row[2], row[3], step - 64),
        };
        let gain = (((high - low) * part + (low << 4)) >> 4).min(80);
        for (word, gain) in words.iter_mut().zip([gain, ((gain * 3) >> 2).max(16), (gain >> 1).max(16)]) {
            *word |= CODES[gain as usize] << (6 * i);
        }
    }
    words
}

/// The weights for the average, on edges and in flat areas: from the tuning, unless they add up
/// to more than 256, or ready ones.
fn luma_kernels(c: &Words, w: &mut Registers) {
    /// Finished registers by grain and by the size of the edge kernel (other, 1, 2, 3).
    const READY: [[u32; 4]; 4] = [
        [0xa2b5490, 0x8000008, 0x18004cd9, 0x1008cc90],
        [0xa2b5490, 0x8000008, 0x18004cd9, 0x1008cc90],
        [0x28cc90, 0x2800005a, 0x10002290, 0x954d9],
        [0x2954d9, 0x5800005b, 0x18000299, 0x1000ccd9],
    ];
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
                w[192] = READY[c[KERNEL_GRAIN].min(3) as usize][if size <= 3 { size as usize } else { 0 }];
            }
            [READY_MODE; 2]
        }
    };
    w[191] = field(size, 0, 3) | field(modes[0], 3, 2) | field(flat_size, 12, 3) | field(modes[1], 15, 2);
    w[194] = luma_derivatives(&c[LUMA_DERIVATIVES[1]..]);
    w[195] = luma_derivatives(&c[LUMA_DERIVATIVES[0]..]);
}

/// Packs the centre and the shifts of the other weights. None if the sum is too large.
fn manual_kernel(values: &[u32]) -> Option<u32> {
    /// Where each shift is, and how many pixels times 1/4 have that weight.
    const SHIFTS: [(u32, u32); 11] =
        [(3, 4), (6, 4), (9, 4), (11, 4), (13, 8), (15, 4), (17, 4), (19, 16), (21, 4), (23, 4), (25, 24)];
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

/// Thresholds for the median's search for corners.
fn chroma_corners(c: &Words, w: &mut Registers) {
    let [y, u, v] = CHROMA_THRESHOLDS.map(|first| first + CHANGES);
    let (luma, chroma) = (c[MEDIAN_CORNER_LUMA], c[MEDIAN_CORNER_CHROMA]);
    w[238] = (luma as i32).min(63) as u32 & 63;
    w[239] = change(luma, c[y], c[y + 1], 11);
    w[240] = change(chroma, c[u], c[u + 1], 9);
    w[241] = change(chroma, c[v], c[v + 1], 9);
}

/// What happens to grey areas, where remaining colour noise is most visible.
#[derive(Clone, Copy)]
struct Grey {
    /// They have thresholds of their own.
    thresholds: bool,
    /// They are mixed with an average over all directions.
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
    // A ramp from grey at the low limit to coloured at the high one.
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

/// Which steps are left out.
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

/// Where the changes for other distances follow the tables and limits of a threshold.
const CHANGES: usize = 27;

/// The thresholds of y, u and v, with their limits, from the register `word` on.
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

/// The changes of one threshold, a register for each pair of scale and offset.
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
