//! Removes what the main filter leaves: single wrong pixels, ragged edges, and hard transitions
//! between flat areas and edges.

use super::tuning::*;
use super::{field, pack, scale, scale_rounded, On, Registers};

/// Sensitivity: no change, and never.
const NEVER: u32 = 129;

pub fn refine(c: &Words, first: bool, w: &mut Registers) {
    let on = On::of(c);
    let luma = on.luma && c[REFINE_LUMA] != 0;
    let chroma = on.chroma && c[REFINE_CHROMA] != 0;
    let peaks = [
        luma && c[LUMA_PEAKS] != 0 && Peak::of(c, LUMA_PEAK).wanted(),
        chroma && c[CHROMA_PEAKS] != 0 && Peak::of(c, CHROMA_PEAK).wanted(),
    ];
    let smooth = [
        luma && (c[LUMA_EDGES] != 0 && c[LUMA_EDGE] < 5
            || c[LUMA_TRANSITIONS] != 0 && c[LUMA_TRANSITION + 3] < NEVER
            || c[LUMA_FLAT_3X3] < NEVER
            || c[LUMA_FLAT_5X5] < NEVER),
        // The original looks at the switch for luma here.
        chroma
            && (c[LUMA_EDGES] != 0 && c[CHROMA_EDGE] < 6
                || c[CHROMA_TRANSITIONS] != 0 && c[CHROMA_TRANSITION + 3] < NEVER
                || c[CHROMA_FLAT_3X3] < NEVER),
    ];
    let neighbours = [on.luma && c[LUMA_NEIGHBOURS] != 0 && !first, on.chroma && c[CHROMA_NEIGHBOURS] != 0 && !first];

    let steps = [peaks[0], smooth[0], neighbours[0], peaks[1], smooth[1], neighbours[1]];
    pack(w, 2, &steps.map(|on| u32::from(!on)), &[0, 1, 2, 3, 4, 5], 1);
    if peaks[0] {
        luma_peaks(&Peak::of(c, LUMA_PEAK), w);
    }
    if peaks[1] {
        chroma_peaks(&Peak::of(c, CHROMA_PEAK), w);
    }
    w[4] = field(c[LUMA_CENTRE_FLAT], 12, 3);
    w[7] = field(c[CHROMA_CENTRE_FLAT], 11, 3);
    if !steps.contains(&true) {
        w[1] = 3;
        w[4] |= field(c[LUMA_CENTRE_FLAT], 2, 3);
        w[7] |= field(c[CHROMA_CENTRE_FLAT], 1, 3);
        return;
    }
    if neighbours[0] {
        luma_neighbours(c, w);
    }
    if neighbours[1] {
        w[7] |= field(c[CHROMA_NEIGHBOUR_ACROSS], 0, 1) | field(c[CHROMA_NEIGHBOUR_FLAT], 1, 3) | 0x90;
        w[8] = agreement(c[CHROMA_NEIGHBOUR_ACROSS], c[CHROMA_NEIGHBOUR_AGREEMENT]) | 0x380;
        w[9] = w[8];
    }
    if smooth != [false; 2] {
        w[22] = field(c[LUMA_SMOOTHING], 1, 2)
            | field(c[LUMA_SMOOTHING + 1], 3, 1)
            | (u32::from(c[LUMA_TRANSITION_SIZE] != 2) << 5);
        w[23] = field(c[CHROMA_SMOOTHING], 1, 2) | field(c[CHROMA_SMOOTHING + 1], 3, 2);
        w[24] = if smooth[0] && c[LUMA_EDGES] != 0 { luma_edges(c) } else { 5 };
        w[25] = if smooth[1] && c[CHROMA_EDGES] != 0 { chroma_edges(c) } else { 6 };
        luma_transitions(c, smooth[0], w);
        chroma_transitions(c, smooth[1], w);
    }
}

/// When a pixel is an outlier, and what happens to it.
struct Peak {
    /// Certainly one: activity around it, and distance from the average.
    hard: [u32; 2],
    /// Perhaps one: lowest distance from the average, offset and slope.
    soft: [u32; 3],
    extreme: u32,
    sensitivity: u32,
    mode: u32,
    smallest_distance: u32,
    flat_activity: u32,
}

impl Peak {
    fn of(c: &Words, first: usize) -> Self {
        Self {
            hard: [c[first], c[first + 1]],
            soft: [c[first + 2], c[first + 3], c[first + 4]],
            extreme: c[first + 5],
            sensitivity: c[first + 6],
            mode: c[first + 7],
            smallest_distance: c[first + 8],
            flat_activity: c[first + 9],
        }
    }

    /// Whether any pixel can be one.
    fn wanted(&self) -> bool {
        self.extreme != 255
            || self.hard[0] != 0 && self.hard[1] != 255
            || self.soft[1] != 255
            || self.sensitivity != NEVER
    }

    fn detection(&self) -> [u32; 2] {
        [
            field(self.extreme, 0, 8) | field(self.hard[0], 8, 8) | field(self.hard[1], 16, 8),
            field(self.soft[0], 0, 8) | field(self.soft[1], 8, 8) | field(self.soft[2], 16, 10),
        ]
    }

    /// How many of `all` neighbours have to be flat. One more than there are switches it off.
    fn flat_neighbours(&self, all: u32, width: u32) -> u32 {
        match self.sensitivity {
            NEVER => all + 1,
            sensitivity => field(sensitivity.wrapping_mul(all) >> 7, 0, width),
        }
    }

    fn correction(&self) -> u32 {
        if self.mode == 1 {
            8
        } else {
            field(self.smallest_distance, 4, 2)
        }
    }
}

fn luma_peaks(peak: &Peak, w: &mut Registers) {
    w[10] = peak.correction();
    w[12..14].copy_from_slice(&peak.detection());
    let (near, far) = (peak.flat_neighbours(8, 4), peak.flat_neighbours(24, 5));
    let counts = (far << 19) | (near << 15) | (far << 7) | (near << 3);
    w[16] = 0x3002 | counts;
    w[17] = 0x4004 | counts;
    w[20] = field(peak.flat_activity, 0, 8);
}

fn chroma_peaks(peak: &Peak, w: &mut Registers) {
    w[11] = peak.correction();
    w[14..16].copy_from_slice(&peak.detection());
    let near = peak.flat_neighbours(8, 4);
    let counts = (near << 10) | (near << 3);
    w[18] = 0x182 | counts;
    w[19] = 0x284 | counts;
    w[21] = field(peak.flat_activity, 0, 8) | field(peak.flat_activity, 8, 8);
}

/// Flat neighbours in the next smaller size make a pixel flat too.
fn luma_neighbours(c: &Words, w: &mut Registers) {
    let (along, across) = (c[LUMA_NEIGHBOUR_ALONG], c[LUMA_NEIGHBOUR_ACROSS]);
    w[4] |= field(!along, 0, 1) | field(across, 1, 1) | field(c[LUMA_NEIGHBOUR_FLAT], 2, 3) | 0x120;
    let shape = along.wrapping_mul(2).wrapping_sub(2) | across;
    let share = c[LUMA_NEIGHBOUR_AGREEMENT];
    for (word, all) in [(5, 16), (6, 20)] {
        w[word] = agreement(shape, share) | field(scale_rounded(share, all), 7, 5) | 0x2_f000;
    }
}

/// How many neighbours have to agree, for a horizontal or vertical and for a diagonal line.
fn agreement(shape: u32, share: u32) -> u32 {
    let (few, many) = [(4, 12), (4, 10), (6, 12), (6, 12)][shape.min(3) as usize];
    field(scale_rounded(share, few), 0, 3) | field(scale_rounded(share, many), 3, 4)
}

fn luma_edges(c: &Words) -> u32 {
    let [flat, edge, agree] = [c[LUMA_EDGE], c[LUMA_EDGE + 1], c[LUMA_EDGE + 2]];
    let (few, many) = [(0, 0), (1, 2), (2, 2), (2, 3), (2, 4), (3, 5)][agree.min(5) as usize];
    let most = edge.min(4);
    let further = edge.wrapping_add(1).min(4);
    let near = field(flat, 0, 3) | field(flat, 3, 3) | (few << 6) | (many << 8) | (most << 11);
    near | (most << 14) | (few << 17) | (many << 19) | (further << 22)
}

fn chroma_edges(c: &Words) -> u32 {
    let [flat, edge, agree] = [c[CHROMA_EDGE], c[CHROMA_EDGE + 1], c[CHROMA_EDGE + 2]];
    let most = edge.min(5);
    let further = edge.wrapping_add(1).min(5);
    let near = field(flat, 0, 3) | field(flat, 3, 3) | field(agree, 6, 2) | (most << 8) | (most << 11);
    near | field(agree, 14, 2) | (further << 17)
}

/// What a pixel needs to become flat: this many neighbours that are edges, and that are flat.
#[derive(Clone, Copy)]
struct Votes {
    edges: u32,
    others: u32,
    /// From which value on a neighbour is flat.
    flat: u32,
    flats: u32,
}

/// For each flatness that the pixel can have, from 0 (an edge) up. `rule` has the smallest flat
/// value, from and to which flatness the rule is for, the share of the neighbours that have to
/// agree, and the share of those that have to be flat. A count of one more than there are
/// neighbours switches a level off.
fn votes<const LEVELS: usize>(all: u32, rule: &[u32], wanted: bool) -> [Votes; LEVELS] {
    let never = all + 1;
    if !wanted {
        return [Votes { edges: never, others: all, flat: LEVELS as u32, flats: never }; LEVELS];
    }
    let agree = scale(rule[3], all);
    let flats = scale(agree, rule[4]);
    let others = agree.wrapping_sub(flats);
    std::array::from_fn(|i| {
        let level = i as u32;
        let (edges, others) = match level {
            0 => (if rule[1] > 0 { never } else { others }, 0),
            _ if level > rule[2] => (never, all),
            _ => (if rule[1] > level { never } else { 0 }, others),
        };
        Votes { edges, others, flat: rule[0].max(level + 1), flats }
    })
}

impl Votes {
    fn packed(self) -> u32 {
        field(self.edges, 0, 5) | field(self.others, 5, 5) | field(self.flat, 10, 3) | field(self.flats, 13, 5)
    }

    /// Both of the two lowest levels in one register. The lowest has no `others`.
    fn packed_with(self, next: Self) -> u32 {
        field(self.edges, 0, 5) | field(self.flat, 5, 3) | field(self.flats, 8, 5) | (next.packed() << 13)
    }
}

fn luma_transitions(c: &Words, smooth: bool, w: &mut Registers) {
    let all = if c[LUMA_TRANSITION_SIZE] == 2 { 25 } else { 9 };
    let rule = &c[LUMA_TRANSITION..][..5];
    let [edge, low, middle, high] = votes(all, rule, smooth && c[LUMA_TRANSITIONS] != 0);
    let (near, far) = (c[LUMA_FLAT_3X3], c[LUMA_FLAT_5X5]);
    // The two conditions differ in the original as well.
    let near = if near > 128 && !smooth { all + 1 } else { scale(near, all) };
    let far = if far > 128 || !smooth { all + 1 } else { scale(far, all) };
    w[26] = edge.packed_with(low);
    w[27] = middle.packed();
    w[28] = high.packed() | field(far, 18, 5) | field(c[LUMA_FLAT_MINIMUM], 23, 3) | field(near, 26, 5);
}

fn chroma_transitions(c: &Words, smooth: bool, w: &mut Registers) {
    const ALL: u32 = 9;
    let rule = &c[CHROMA_TRANSITION..][..5];
    let [edge, low, middle, high, flat] = votes(ALL, rule, smooth && c[CHROMA_TRANSITIONS] != 0);
    let near = c[CHROMA_FLAT_3X3];
    let near = if near > 128 || !smooth { ALL + 1 } else { scale(near, ALL) };
    w[29] = edge.packed_with(low);
    w[30] = middle.packed();
    w[31] = high.packed() | field(high.flats, 18, 5) | field(c[CHROMA_FLAT_MINIMUM], 23, 3) | field(near, 26, 5);
    w[32] = Votes { flats: ALL + 1, ..flat }.packed();
}
