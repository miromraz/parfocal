//! How much of the next smaller size, which is already clean, is mixed into flat areas.

use super::tuning::*;
use super::{byte, field, scale_rounded, On, Registers};

/// No change, in 128ths.
const SAME: u32 = 128;
/// Bits of the configuration for luma: the strength, or the flat weight, is the same everywhere.
const EVEN: u32 = 0x40;
const EVEN_FLAT: u32 = 0x20;
/// The same for chroma.
const EVEN_CHROMA: u32 = 0x800;

pub fn with_smaller(c: &Words, next: On, w: &mut Registers) {
    let on = On::of(c);
    let replace = on.chroma && next.chroma && c[REPLACE_CHROMA] == 1;
    w[0] = if replace {
        0
    } else if next.any() {
        2
    } else {
        1
    };
    w[33] = (!next.any()).into();

    let some = |first: usize, count: usize| c[first..first + count].iter().any(|strength| *strength != 0);
    let luma = on.luma && next.luma && (c[FLAT_WEIGHT] != 0 || c[BLEND_LUMA] != 0 && some(LUMA_BLEND, 5));
    let chroma = on.chroma && next.chroma && c[BLEND_CHROMA] != 0 && some(CHROMA_BLEND, 6);
    let bypass = !(luma || chroma) || wide_chroma(c);
    w[46] = (!luma && bypass).into();
    w[47] = (!chroma && bypass).into();
    if !(luma || chroma) {
        return;
    }
    if luma {
        blend_luma(c, w);
    } else {
        w[50] = 0x70;
    }
    let even = if chroma { blend_chroma(c, w) } else { c[BLEND_CHROMA] == 0 };
    w[51] = if even { EVEN_CHROMA } else { 0 } | (9 << 3) | if c[GREY_BLEND] != 0 { 7 } else { 0 };
}

/// Whether the filter for wide coloured blotches runs.
pub fn wide_chroma(c: &Words) -> bool {
    c[ANY_CHROMA] != 0 && c[CHROMA] != 0 && c[WIDE_CHROMA] != 0
}

/// The largest of five scales, limited so that `strength` times it stays in range.
fn largest(scales: &[u32], strength: u32) -> u32 {
    scales.iter().copied().fold(0, u32::max).min(16384 / strength.max(1)).max(256)
}

fn blend_luma(c: &Words, w: &mut Registers) {
    let scales = &c[COLOUR_LUMA_BLEND..][..5];
    let flat_scales = &c[COLOUR_FLAT_WEIGHT..][..5];
    let differ = |scales: &[u32]| c[BY_COLOUR] != 0 && scales.iter().any(|scale| *scale != SAME);
    let (lens, lens_flat) = (c[LENS_LUMA_BLEND], c[LENS_FLAT_WEIGHT]);
    let by_lens = |target: u32| c[LENS] != 0 && target != SAME;
    let flat = if c[MANUAL_KERNEL] != 0 { c[FLAT_WEIGHT] } else { 0 };

    let mut strengths = [0; 5];
    let (mut most, mut most_flat) = (SAME, SAME);
    let mut config = 0x10 | EVEN;
    if c[BLEND_LUMA] != 0 {
        strengths.copy_from_slice(&c[LUMA_BLEND..][..5]);
        let peak = strengths.into_iter().fold(0, u32::max);
        most = largest(scales, peak);
        config = if peak == 0 { 0x10 } else { 0 };
    }
    if flat != 0 {
        most_flat = largest(flat_scales, flat);
    }
    if lens == SAME && most == SAME || !(by_lens(lens) || differ(scales)) {
        config |= EVEN;
    }
    if flat == 0 || lens_flat == SAME && most_flat == SAME || !(differ(flat_scales) || by_lens(lens_flat)) {
        config |= EVEN_FLAT;
    }

    // Each strength four times: with colour and lens, with colour, with lens, alone.
    for (out, s) in w[52..57].iter_mut().zip(strengths) {
        *out = if config & EVEN != 0 {
            repeated(s.min(SAME))
        } else {
            let both = s.wrapping_mul(most.wrapping_mul(lens)).wrapping_add(8192) >> 14;
            u32::from_le_bytes([both, scale_rounded(s, most), scale_rounded(s, lens), s].map(byte))
        };
    }
    colour_factors(w, 304, most, scales);
    if flat != 0 {
        let with_lens = lens_flat.wrapping_mul(flat);
        let with_colour = most_flat.wrapping_mul(flat);
        let both = most_flat.wrapping_mul(with_lens);
        for (word, factor, shift) in [(61, 1, 0), (59, 1, 1), (60, 102, 7), (58, 26, 7)] {
            let part = |weight: u32, scales: u32| weight.wrapping_mul(factor) >> (shift + 7 * scales);
            w[word] = if config & EVEN_FLAT != 0 {
                repeated(part(flat, 0).min(255))
            } else {
                u32::from_le_bytes([part(both, 2), part(with_colour, 1), part(with_lens, 1), part(flat, 0)].map(byte))
            };
        }
    }
    colour_factors(w, 306, most_flat, flat_scales);
    w[50] = config;
}

/// Returns whether the strength is the same everywhere.
fn blend_chroma(c: &Words, w: &mut Registers) -> bool {
    let even = c[LENS_CHROMA_BLEND] == SAME || c[LENS] == 0 && c[BY_COLOUR] == 0;
    let target = if even { SAME } else { c[LENS_CHROMA_BLEND] };
    let [mut s @ .., last]: [u32; 6] = std::array::from_fn(|i| c[CHROMA_BLEND + i]);
    if c[WIDE_CHROMA] == 0 {
        // Without the sizes above 5x5 their strengths count for the smaller ones.
        let third = |a: u32, b: u32| b.wrapping_sub(a).wrapping_mul(43).wrapping_add(a << 7) >> 7;
        s = [s[0], third(s[2], s[1]), third(s[3], s[4]), last, last];
    }
    for (out, s) in w[62..68].iter_mut().zip(s.into_iter().chain([last])) {
        // The original does not divide by 128 here.
        let restricted = if even { s } else { s.wrapping_mul(target) };
        *out = u32::from_le_bytes([byte(restricted), byte(s), 0, 0]);
    }
    colour_factors(w, 308, target, &c[COLOUR_CHROMA_BLEND..][..5]);
    even
}

fn repeated(byte: u32) -> u32 {
    byte * 0x0101_0101
}

/// How far each of the five colours is from the largest scale to none.
fn colour_factors(w: &mut Registers, word: usize, most: u32, scales: &[u32]) {
    for (i, scale) in scales.iter().enumerate() {
        let factor = (most.saturating_sub(*scale) << 7).checked_div(most.wrapping_sub(SAME)).unwrap_or(SAME);
        w[word + i / 4] |= field(factor.min(255), 8 * (i as u32 % 4), 8);
    }
}
