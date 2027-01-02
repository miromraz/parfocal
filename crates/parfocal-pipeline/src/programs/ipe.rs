//! Programs of the processor for noise, sharpness and tones (IPE). It works from the smallest copy up to the full size.

use super::{corner, divided, down, quarter, smaller, up, Block, ONE, REDUCTION};
use crate::stock::{still::input_filter, tf::refinement_blocks};

const COLUMN: usize = 628;
/// On computed moving pictures with three strengths of noise, 10 to 200 do equally well. 0 leaves 2 % more error.
const SEARCH_THRESHOLD: i64 = 50;
const PASS: usize = 416;
/// A header with four passes, in front of the columns.
const HEAD: usize = 2292;
const PASSES: usize = 24;
/// Most pixels of a column.
const LINE: i64 = 336;
/// What the filters lose at each side: for noise, for noise in colours, for tones and for sharpness.
const NOISE: i64 = 12;
const COLOUR_NOISE: i64 = 4;
const TONES: i64 = 2;
const SHARPNESS: i64 = 11;
/// And the filter over time, at the full size of a video.
const TIME_LOSS: i64 = 2;
/// The seeds of two noise generators, which go up by a factor with the columns. The driver adds its own seed.
const SEED: u32 = 777_138_309;
const GRAIN_SEED: u32 = 169_764_749;
/// The firmware always scales a photo for a display as well. Nobody reads that.
const DISPLAY: [i64; 2] = [1280, 960];

// Ranges of pixels in a column: read, kept for the next picture, and of the next smaller copy of now and of before.
const FETCH: usize = 0;
const KEPT: usize = 4;
const SMALLER: usize = 8;
const SMALLER_BEFORE: usize = 12;
const SHOWN: usize = 16;
const PHOTO: usize = 20;
const KEPT_SMALLER: usize = 24;
const COMPARED: [usize; 2] = [28, 32];
const STRENGTH: usize = 36;
const CLEAN: usize = 40;

/// Where the modules start that a column has for its width, and a pass for the lines.
const ACROSS: usize = 48;
const LINES: usize = 0;
// Places behind that.
const ENLARGER: usize = 0;
const CHROMA: usize = 32;
const COUNT: usize = 44;
const CELL: usize = 84;
const COPY: usize = 96;
const TIME: usize = 112;
const SCALERS: usize = 124;
const CUTS: usize = 252;

/// What a pass reads and writes of the lines.
const READ: usize = 350;

struct Pass {
    lines: Block,
    columns: Vec<Block>,
}

/// What the firmware sets the clock by.
fn work(columns: &[Block]) -> i64 {
    columns.iter().map(|o| i64::from(u32::from_le_bytes(o.0[600..604].try_into().expect("four bytes")))).sum()
}

fn power(base: u32, exponent: i64, bits: u32) -> i64 {
    i64::from(base.wrapping_pow(exponent as u32) & ((1 << bits) - 1))
}

/// Brings the colours, of which there are half as many, to all pixels of the range.
fn chroma(block: &mut Block, at: usize, [start, end]: [i64; 2], lines: bool) {
    block.halves(at + CHROMA, &[1, end - start - 1, if start > 0 { 1 } else { -1 }, 1 + i64::from(lines)]);
    block.word(at + CHROMA + 8, 3 * ONE / 4);
}

/// The tones differ between 12 by 9 cells.
fn cells([width, height]: [i64; 2]) -> [i64; 2] {
    [divided(width, 12), divided(height, 9)]
}

fn cell(block: &mut Block, at: usize, size: i64, start: i64) {
    let inverse = 65536 / size;
    block.halves(at + CELL, &[size, inverse, start / size, start % size, start % size * inverse]);
}

/// Columns of the reduced picture in which the tones are counted.
fn counted(width: i64) -> i64 {
    if width < 288 {
        144
    } else {
        288
    }
}

/// Reduces the range of `all` pixels to the samples `from..to` of `samples`, and says in which cells they count.
fn count(block: &mut Block, at: usize, all: i64, samples: i64, [from, to]: [i64; 2], range: [i64; 2], last: i64) {
    let (size, step) = (samples / 12, all * 32 * 65536 / samples);
    let phase = from * step - range[0] * ONE;
    let (skip, rest) = (phase / ONE, phase % ONE);
    let (low, high) = (|v: i64| v & 0xffff, |v: i64| v >> 16);
    let [next, within, before] = if range[0] == 0 {
        [0; 3]
    } else if from < size / 2 {
        [0, from, 0]
    } else {
        let from = from - size / 2;
        [from / size + 1, from % size, from / size]
    };
    let last = if to == samples { last } else { ((to - size / 2) / size - 1).max(0) };
    let left = range[1] - range[0] - 1 - skip;
    let first = (range[0] == 0).into();
    let scaler = [1, 1, 0, 0, skip, 0, low(rest), high(rest), low(step), high(step), 3];
    block.halves(at + COUNT, &scaler);
    block.halves(at + COUNT + 22, &[left, next, within, first, before, last, 0, to - from - 1]);
}

/// The part of the next smaller copy that a range needs, when `copy` is its length.
fn part([start, end]: [i64; 2], copy: i64) -> [i64; 2] {
    [down(start.div_euclid(4) - 1, 2).max(0), up(divided(end, 4) + 1, 2).min(copy)]
}

/// Brings a part of the next smaller copy, read from `first` on, to the size of this one.
fn enlarge(block: &mut Block, at: usize, range: [i64; 2], part: [i64; 2], first: i64, face: i64) {
    block.halves(at, &[face]);
    block.range(at + 2, part.map(|x| x - first));
    block.range(at + 6, range.map(|x| x - 4 * part[0]));
    block.halves(at + 10, &[range[0]]);
}

/// First pixel and number of pixels that a scaler reads for a part of its output.
fn read(width: i64, output: i64, [start, end]: [i64; 2]) -> [i64; 2] {
    let (step, first) = (width * ONE / output, start * (width * ONE / output) / ONE);
    [first, ((start * step % ONE + (end - start) * step + ONE - ONE / 8) / ONE).min(width - first)]
}

/// The pixels that the enlarger reads: one before and two behind those of its output.
fn read_to_enlarge(width: i64, output: i64, [start, end]: [i64; 2]) -> [i64; 2] {
    let step = width * ONE / output;
    [if start > 0 { start * step / ONE - 1 } else { 0 }, ((end - 1) * step / ONE + 3).min(width)]
}

/// The modules that every column has. `inside` is what the filter for noise hands on.
fn column(size: [i64; 2], inside: [i64; 2]) -> Block {
    let [width, height] = size;
    let fetch = [(inside[0] - NOISE).max(0), (inside[1] + NOISE).min(width)];
    let mut o = Block::new(COLUMN);
    o.range(FETCH, fetch);
    o.switch(44, fetch[0] == 0);
    o.switch(45, fetch[1] == width);
    o.range(ACROSS + TIME, [0, inside[1] - inside[0]]);
    o.word(400, if fetch[0] > 0 { power(SEED, fetch[0] / 2 + 3, 30) } else { 1 });
    // The filter over time, without the second search that refines what moves, and without a picture before.
    o.halves(432, &[0, 1, 1, -1]);
    o.word(440, 1);
    o.halves(472, &[0, -1, 0, -1]);
    o.word(496, 1);
    o.halves(550, &[1]);
    let ((shift, sharpness), (_, noise)) = (corner(size, 0), corner(size, 2));
    o.halves(572, &[shift, sharpness]);
    o.halves(592, &[shift, noise]);
    o.word(600, (fetch[1] - fetch[0]) * height);
    o.halves(608, &[inside[0]]);
    o
}

/// The filter for noise of a column takes the smaller copy for what is coarse.
fn with_smaller(o: &mut Block, size: [i64; 2], [start, end]: [i64; 2], lines: [i64; 2]) {
    let [width, height] = smaller(size);
    let fetch = [(start - NOISE).max(0), (end + NOISE).min(size[0])];
    let needed = part(fetch, width);
    let whole = [down(needed[0], 10), up(needed[1], 10)];
    o.range(SMALLER, whole);
    for at in [ACROSS + COPY, 368] {
        enlarge(o, at, fetch, needed, whole[0], if fetch[0] > 0 { fetch[0] + 4 } else { 0 });
    }
    let rows = part(lines, height);
    enlarge(o, 384, lines, rows, rows[0], lines[0]);
    o.word(420, 1);
}

/// Lines of the next smaller copy for the filter over time.
fn copied(height: i64) -> i64 {
    (height + if height % 4 > 0 { 2 } else { height % 8 }) / 4
}

/// How many pixels the smaller copy leads at a cut.
fn lead(x: i64) -> i64 {
    if x % 4 > 0 {
        2
    } else {
        4
    }
}

/// What the filter over time takes from the smaller copy before this picture.
fn with_before(o: &mut Block, width: i64, [start, end]: [i64; 2], rows: i64) {
    let [left, right] = [start > 0, end < width];
    // Too close to the edge of the picture to lose anything there.
    let at_edge = start < 22;
    let first = if at_edge { start / 4 - 1 } else { (start - 18) / 4 };
    let needed = [down(first, 2).max(0), up(divided(end + 18, 4), 2).min(quarter(width))];
    o.range(SMALLER_BEFORE, needed);
    o.switch(46, at_edge);
    o.switch(47, !right);
    let over = [left && -start & 7 < 4, right && end & 7 < 4].map(i64::from);
    o.words(424, &[1, 1]);
    o.words(464, &over);
    o.halves(472, &[if left { lead(start) } else { 0 }, if right { lead(end) } else { 0 }, 0, 0]);
    o.word(484, over[0] ^ over[1]);
    o.range(488, [0, rows]);
    o.range(492, [0, rows]);
}

/// The smaller copy for the next picture, `wanted` of it. Its scaler starts and ends 2 pixels off a multiple of 8.
fn keep_smaller(o: &mut Block, width: i64, [start, end]: [i64; 2], loss: i64, wanted: [i64; 2]) {
    let [left, right] = [start > 0, end < width];
    let [a, b] = [if left { start + loss } else { 0 }, if right { end - loss } else { end }];
    let from = if left { a + (6 - a).rem_euclid(8) } else { 0 };
    let to = if right { b - (b - 2) % 8 } else { b };
    let first = if left { (from + 2) / 4 } else { 0 };
    for i in 0..2 {
        o.range(ACROSS + CUTS + 8 + 4 * i, [from - a, to - a]);
        o.range(ACROSS + CUTS + 16 + 4 * i, wanted.map(|x| x - first));
    }
    o.range(KEPT_SMALLER, wanted);
}

/// The filter for noise in colours and the tones, for what of a column is left: behind the filter over time, the
/// colours and the tones.
fn colours(o: &mut Block, [width, height]: [i64; 2], clean: [i64; 2], inside: [i64; 2], top: i64) {
    chroma(o, ACROSS, inside, false);
    o.range(ACROSS + CUTS + 24, inside.map(|x| x - clean[0]));
    o.range(ACROSS + CUTS + 28, [0, clean[1] - clean[0]]);
    o.halves(544, &[clean[0], top]);
    o.halves(596, &[clean[0], top]);
    let [x, y] = [clean[0] - width / 2 + 2, top - height / 2 + 2];
    o.halves(584, &[x, y]);
    o.word(588, x * x + y * y);
}

/// Inner part of a range that loses pixels at cuts.
fn without([start, end]: [i64; 2], loss: i64, width: i64) -> [i64; 2] {
    [if start > 0 { start + loss } else { 0 }, if end < width { end - loss } else { width }]
}

/// The lines of a pass over a smaller copy. `level` 0 is the full size.
fn pass_lines(size: [i64; 2], level: usize, smallest: bool, counts: bool) -> Block {
    let [width, height] = size;
    let mut v = Block::new(PASS);
    for zoom in 0..if level > 0 { 3 } else { 2 } {
        v.halves(320 + 10 * zoom + 4, &[width, height]);
    }
    if level == 1 {
        v.halves(344, &[2, 2]);
    }
    let size = cells(size)[1];
    cell(&mut v, LINES, if level > 0 { size.max(27) } else { size }, 0);
    v.range(LINES + TIME, [0, height]);
    v.range(READ, [0, height]);
    if level > 0 {
        v.range(READ + 40, [0, height]);
    } else {
        v.halves(396, &[1]);
    }
    if !smallest {
        enlarge(&mut v, LINES + COPY, [0, height], [0, quarter(height)], 0, 0);
        v.range(READ + 8, [0, quarter(height)]);
    }
    if counts {
        let samples = counted(width) * 3 / 4;
        chroma(&mut v, LINES, [0, height], true);
        count(&mut v, LINES, height, samples, [0, samples], [0, height], 7);
        v.halves(394, &[1]);
        v.range(LINES + CUTS + 24, [0, height]);
        v.range(LINES + CUTS + 28, [0, height / 2]);
    }
    v
}

/// The tones are counted on the largest copy below 960 columns.
fn counting_level(size: [i64; 2]) -> usize {
    if quarter(size[0]) < 960 {
        1
    } else {
        2
    }
}

/// The module that counts the tones, for the samples `from..to` of a column.
fn count_tones(o: &mut Block, size: [i64; 2], clean: [i64; 2], inside: [i64; 2], samples: [i64; 2]) {
    let width = size[0];
    colours(o, size, clean, inside, 0);
    count(o, ACROSS, width, counted(width), samples, inside, 12);
    cell(o, ACROSS, cells(size)[0].max(27), inside[0]);
    o.word(604, (counted(width) < 288).into());
    o.switch(616, true);
    o.switch(617, true);
}

/// The first sample that is not before `x`.
fn sample_from(width: i64, x: i64) -> i64 {
    divided(x * ONE, width * ONE / counted(width))
}

/// The end of the pixels that the samples up to `sample` need.
fn sample_end(width: i64, sample: i64) -> i64 {
    (sample * (width * ONE / counted(width)) + ONE - ONE / 8) / ONE
}

fn photo_copy(size: [i64; 2], level: usize, smallest: bool, counts: bool) -> Pass {
    let [width, height] = size;
    let n = divided(width, LINE - 2 * NOISE);
    // Where a column starts to count, where the one before has its last pixel for that, and the sample.
    let cut = |i: i64| {
        if i == 0 || i == n {
            return [i / n * width, i / n * width, i / n * counted(width)];
        }
        let (x, step) = (width * i / n, width * ONE / counted(width));
        let from = (0..).map(|k| down(down(x, 10), 4) + COLOUR_NOISE - 4 * k);
        let from = from.into_iter().find(|from| sample_from(width, *from) * step <= x * ONE).expect("0 fits");
        let sample = sample_from(width, from);
        [from, up(sample_end(width, sample), 4).min(width), sample]
    };
    let columns = (0..n).map(|i| {
        let clean = [down(width * i / n, 10), if i < n - 1 { down(width * (i + 1) / n, 10) } else { width }];
        let (from, to) = (cut(i), cut(i + 1));
        let inside = if counts {
            [(from[0] - COLOUR_NOISE).max(0), (to[1] + COLOUR_NOISE).min(width)]
        } else {
            [down(clean[0], 4), up(clean[1], 4).min(width)]
        };
        let mut o = column(size, inside);
        o.range(CLEAN, clean);
        o.range(414, clean.map(|x| x - inside[0]));
        cell(&mut o, ACROSS, cells(size)[0].max(27), 0);
        o.word(564, 1);
        if counts {
            count_tones(&mut o, size, inside, [from[0], to[1]], [from[2], to[2]]);
        }
        if !smallest {
            with_smaller(&mut o, size, inside, [0, height]);
        }
        o
    });
    Pass { columns: columns.collect(), lines: pass_lines(size, level, smallest, counts) }
}

/// One part of the output, and the input that it needs behind the filter for noise.
struct Cut {
    outputs: Vec<[i64; 2]>,
    inside: [i64; 2],
}

/// As few columns as possible for outputs with these widths. They start at the right.
fn cuts(width: i64, outputs: &[i64], margin: i64) -> Vec<Cut> {
    let least = divided(width, LINE - 2 * (NOISE + margin));
    let with = |n: i64| {
        let mut ends = outputs.to_vec();
        let mut cuts = vec![];
        for i in (0..n).rev() {
            let mut starts: Vec<i64> = outputs.iter().map(|all| down(width * i / n * all / width, 2)).collect();
            let reads = |starts: &[i64], k: usize| read(width, outputs[k], [starts[k], ends[k]]);
            let all = 0..outputs.len();
            let end = all.clone().map(|k| reads(&starts, k).iter().sum::<i64>()).max()? + margin;
            let end = up(end, 2).min(width);
            let start = all.clone().map(|k| reads(&starts, k)[0]).min()? - margin;
            let mut start = if i > 0 { down(start, 2).max(0) } else { 0 };
            let fetched = (end + NOISE).min(width);
            let lowest = fetched - LINE + NOISE;
            if start < lowest && fetched > LINE {
                if i == 0 {
                    return None;
                }
                start = lowest;
                for k in all {
                    while reads(&starts, k)[0] - margin < lowest {
                        starts[k] += 2;
                    }
                }
            }
            let parts = starts.iter().zip(&ends).map(|(a, b)| [*a, *b]).collect();
            cuts.push(Cut { outputs: parts, inside: [start, end] });
            ends = starts;
        }
        cuts.reverse();
        Some(cuts)
    };
    (least..).find_map(with).expect("narrow columns fit")
}

/// The same for an output that is wider than the input.
fn cuts_to_enlarge(width: i64, output: i64, margin: i64) -> Vec<Cut> {
    let least = divided(width, LINE - 2 * (NOISE + margin));
    let with = |n: i64| {
        let start = |i: i64| if i < n { down(width * i / n * output / width, 2) } else { output };
        let cut = |i: i64| {
            let part = [start(i), start(i + 1)];
            let [from, to] = read_to_enlarge(width, output, part);
            let smaller = down(quarter(width) * i / n, 8);
            let from = if i > 0 { down(from - margin, 2).min(4 * smaller - 4).max(0) } else { 0 };
            Cut { outputs: vec![part], inside: [from, up(to + margin, 2).min(width)] }
        };
        let all: Vec<Cut> = (0..n).map(cut).collect();
        let fits = |c: &Cut| (c.inside[1] + NOISE).min(width) - (c.inside[0] - NOISE).max(0) <= LINE;
        all.iter().all(fits).then_some(all)
    };
    (least..).find_map(with).expect("narrow columns fit")
}

/// An output of the two last scalers, for brightness and colours. `first` is the first pixel that they get.
fn scale(o: &mut Block, scaler: usize, width: i64, output: i64, wanted: [i64; 2], first: i64) {
    let [from, pixels] = read(width, output, wanted);
    for half in 0..2 {
        let at = scaler + half;
        let step = ((width * ONE) << half) / output;
        let made = (wanted[1] - wanted[0]) >> half;
        o.scaler(ACROSS + SCALERS + 32 * at, (wanted[0] >> half) * step - from * ONE, step, [pixels, made]);
        o.range(ACROSS + CUTS + 32 + 4 * at, [from - first, from - first + pixels]);
        o.range(ACROSS + CUTS + 48 + 4 * at, [0, made]);
    }
}

/// The same for a photo that is wider than the input. The scalers work on the enlarged picture, so it is cut where
/// the small one for the display is.
fn cuts_to_enlarge_photo(width: i64, output: i64, margin: i64) -> Vec<Cut> {
    let with = |n: i64| {
        let cut = |i: i64| {
            let shown = [i, i + 1].map(|i| down(DISPLAY[0] * i / n, 2));
            let shown = [shown[0], if i < n - 1 { shown[1] } else { DISPLAY[0] }];
            let end = if i < n - 1 { down(read(output, DISPLAY[0], [shown[1], DISPLAY[0]])[0], 2) } else { output };
            let part = [down(read(output, DISPLAY[0], shown)[0], 2), end];
            let [from, to] = read_to_enlarge(width, output, enlarged(output, &[shown, part]));
            let inside = [down(from - margin, 2).max(0), up(to + margin, 2).min(width)];
            Cut { outputs: vec![shown, part], inside }
        };
        let all: Vec<Cut> = (0..n).map(cut).collect();
        let pixels = |c: &Cut| enlarged(output, &c.outputs).into_iter().rev().reduce(|a, b| a - b);
        all.iter().all(|c| pixels(c) <= Some(LINE)).then_some(all)
    };
    (divided(output, LINE)..).find_map(with).expect("narrow columns fit")
}

/// What the scalers read of the enlarged photo, for the display and for the photo itself.
fn enlarged(output: i64, parts: &[[i64; 2]]) -> [i64; 2] {
    let [from, pixels] = read(output, DISPLAY[0], parts[0]);
    [from.min(parts[1][0]), (from + pixels).max(parts[1][1])]
}

/// The enlarger of a column, for `wanted` of its output. `first` is the first pixel that it gets.
fn enlarger(o: &mut Block, width: i64, output: i64, wanted: [i64; 2], first: i64) {
    let (from, step) = (read_to_enlarge(width, output, wanted), width * ONE / output);
    let sizes = ((wanted[1] - wanted[0]) << 16) | (from[1] - from[0]);
    let phases = [sizes, (wanted[0] > 0).into(), 1 + from[0] % 2, 1, 1, 0, wanted[0] * step % ONE, step];
    o.words(ACROSS + ENLARGER, &phases);
    o.range(ACROSS + CUTS + 64, from.map(|x| x - first));
    o.switch(626, true);
}

/// A column of the full size up to the sharpening. Returns what that hands on. `loss` is that of the filter over time.
fn finish(o: &mut Block, size: [i64; 2], inside: [i64; 2], loss: i64, lines: [i64; 2]) -> [i64; 2] {
    let width = size[0];
    let clean = without(inside, loss, width);
    let coloured = without(clean, COLOUR_NOISE, width);
    let toned = without(coloured, TONES, width);
    let sharp = without(toned, SHARPNESS, width);
    with_smaller(o, size, inside, lines);
    colours(o, size, clean, coloured, lines[0]);
    cell(o, ACROSS, cells(size)[0], coloured[0]);
    o.range(ACROSS + CUTS + 64, [0, sharp[1] - sharp[0]]);
    o.halves(548, &[if inside[0] > 0 { 16 } else { 0 }]);
    let [x, y] = [toned[0] - width / 2, lines[0] - size[1] / 2];
    o.halves(568, &[toned[0], lines[0]]);
    o.word(576, x * x + y * y);
    o.halves(580, &[x, y]);
    sharp
}

/// A photo has no picture before it, but the module for that mixes the filtered copies, unless `mixes` is off.
fn photo_full(size: [i64; 2], output: [i64; 2], mixes: bool) -> Pass {
    let [width, height] = size;
    let enlarges = output != size;
    let loss = if mixes { 6 } else { 0 };
    let outputs = [DISPLAY[0], output[0]];
    let margin = loss + COLOUR_NOISE + TONES + SHARPNESS;
    let cuts = if enlarges { cuts_to_enlarge_photo(width, output[0], margin) } else { cuts(width, &outputs, margin) };
    let columns = cuts.into_iter().map(|cut| {
        let mut o = column(size, cut.inside);
        let mut sharp = finish(&mut o, size, cut.inside, loss, [0, height]);
        let grain = if cut.inside[0] > NOISE { power(GRAIN_SEED, sharp[0], 28) } else { 1 };
        if enlarges {
            let wanted = enlarged(output[0], &cut.outputs);
            enlarger(&mut o, width, output[0], wanted, sharp[0]);
            o.word(600, (wanted[1] - wanted[0]) * output[1]);
            sharp = wanted;
        }
        for (port, scaler, i) in [(SHOWN, 2, 0), (PHOTO, 0, 1)] {
            o.range(port, cut.outputs[i]);
            scale(&mut o, scaler, output[0], outputs[i], cut.outputs[i], sharp[0]);
        }
        o.word(564, grain);
        (6..16).for_each(|i| o.switch(610 + i, true));
        o
    });
    let mut v = pass_lines(size, 0, false, false);
    chroma(&mut v, LINES, [0, height], true);
    v.range(LINES + CUTS + 24, [0, height]);
    v.range(LINES + CUTS + 28, [0, height / 2]);
    v.range(LINES + CUTS + 64, [0, height]);
    let rows = output[1];
    for (i, made) in [rows, rows / 2, DISPLAY[1], DISPLAY[1] / 2].into_iter().enumerate() {
        v.scaler(LINES + SCALERS + 32 * i, 0, rows * ONE / made, [rows, made]);
        v.range(LINES + CUTS + 32 + 4 * i, [0, rows]);
        v.range(LINES + CUTS + 48 + 4 * i, [0, made]);
    }
    v.range(READ + 16, [0, DISPLAY[1]]);
    v.range(READ + 20, [0, rows]);
    if enlarges {
        v.words(LINES + ENLARGER, &[(rows << 16) | height, 0, 1, 1, 1, 0, 0, height * ONE / rows]);
        v.word(400, 1);
    }
    Pass { columns: columns.collect(), lines: v }
}

/// `lines` are those that the full size needs, in lines of this copy. `blocks` is the grid of the second search for what
/// has moved. A block must not be cut.
fn video_copy(size: [i64; 2], level: usize, counts: bool, lines: [i64; 2], blocks: Option<[i64; 6]>) -> Pass {
    let [width, height] = size;
    let cut_off = lines != [0, height];
    let n = divided(width, 288);
    let even = |i: i64| down(up(width * i / n, 4), 32);
    // Where a column starts, the one before ends, and where the results of two filters change over.
    let edge = |cut: i64| {
        if !counts {
            return [cut - 8, cut + 8, cut - 2, down(cut, 10)];
        }
        let end = sample_end(width, sample_from(width, cut - 2));
        [cut - 12, up(end - 2, 4) + 12, cut - 6, down(cut - 4, 10)]
    };
    let margin = -edge(0)[0];
    let [left, count, block, ..] = blocks.unwrap_or_default();
    let before = |first: i64| down(left + block * first - 4, 4);
    // From right to left, each with the cut of the smaller copy and the first block of the search.
    let mut edges = vec![([width; 4], width, count)];
    for i in (0..n).rev().chain(std::iter::repeat(0)) {
        let ([_, end, ..], _, next) = edges[edges.len() - 1];
        let least = (end + NOISE).min(width) - LINE + NOISE;
        if i == 0 && least <= 0 {
            break;
        }
        let mut small = even(i);
        let cut = match i {
            0 => margin,
            _ if counts => down(width * i / n, 4).min(small + 4),
            _ => small,
        };
        if blocks.is_none() {
            edges.push((edge(cut), small, 0));
            continue;
        }
        let wanted = cut - margin;
        let mut first = (0..count).rev().find(|k| left + block * k < wanted + 6).unwrap_or(0);
        // The hardware searches in 4 blocks of a column.
        first = first.max(next - 4);
        let mut start = wanted.min(before(first));
        while start < least {
            first += 1;
            start = wanted.max(least).min(before(first));
        }
        small = small.max(up(start, 32));
        let mut ends = edge(start + margin);
        ends[1] = ends[1].max(up(left + block * first + 4, 4)).max(small + 8);
        edges.push((ends, small, first));
    }
    edges.push(([0; 4], 0, 0));
    edges.reverse();
    let columns = edges.windows(2).map(|pair| {
        let [(from, small, first), (to, next_small, next)] = [pair[0], pair[1]];
        let inside = [from[0], to[1]];
        let mut o = column(size, inside);
        if blocks.is_some() {
            o.halves(432, &[1, left + block * first - inside[0], next - first, first]);
        }
        o.range(KEPT, inside);
        o.range(STRENGTH, [from[2], to[2]]);
        o.range(CLEAN, [from[3], to[3]]);
        o.range(ACROSS + TIME + 4, [0, inside[1] - inside[0]]);
        o.range(ACROSS + TIME + 8, [from[2] - inside[0], to[2] - inside[0]]);
        o.range(414, [from[3] - inside[0], to[3] - inside[0]]);
        o.halves(ACROSS + CELL, &[cells(size)[0].max(27), 65536 / cells(size)[0].max(27)]);
        o.word(460, 1);
        if level == 1 {
            (2..6).for_each(|i| o.switch(610 + i, true));
            with_smaller(&mut o, size, inside, [0, height]);
            with_before(&mut o, width, inside, copied(height));
            o.halves(476, &[0, if height % 4 > 0 { 2 } else { height % 8 }]);
            let end = if to[0] < width { next_small / 4 } else { quarter(width) };
            keep_smaller(&mut o, width, inside, 6, [small / 4, end]);
        }
        if level == 1 && cut_off {
            let rows = (lines[1] - lines[0]) / 4;
            o.words(452, &[1, 1]);
            o.halves(476, &lines.map(lead));
            o.halves(488, &[2, rows + 4, 2, rows + 2]);
        }
        if counts {
            let clean = without(inside, 6, width);
            let end = if to[0] < width { sample_from(width, to[0] + 10) } else { counted(width) };
            let inner = without(clean, COLOUR_NOISE, width);
            count_tones(&mut o, size, clean, inner, [sample_from(width, inner[0]), end]);
        }
        o
    });
    let columns = columns.collect();
    let mut v = pass_lines(size, level, level == 2, counts);
    v.range(LINES + TIME + 4, [0, height]);
    v.range(LINES + TIME + 8, [0, height]);
    v.range(READ + 4, [0, height]);
    v.range(READ + 36, [0, height]);
    if level == 1 {
        let next = quarter(height);
        v.range(READ + 12, [0, copied(height)]);
        v.range(READ + 24, [0, next]);
        for (i, end) in [height, height / 2, next, next / 2].into_iter().enumerate() {
            v.range(LINES + CUTS + 8 + 4 * i, [0, end]);
        }
    }
    if level == 1 && cut_off {
        let rows = lines[1] - lines[0];
        v.range(LINES + TIME, lines);
        v.range(LINES + TIME + 4, lines);
        v.range(LINES + TIME + 8, [0, rows]);
        v.range(READ + 36, [0, rows]);
        v.range(READ + 12, [(lines[0] - 18).div_euclid(4), divided(lines[1] + 18, 4)]);
        v.halves(328, &[1]);
        [1, 2].map(|zoom| v.halves(320 + 10 * zoom, &[0, lines[0], width, rows, 1]));
        v.halves(398, &[lines[0]]);
    }
    Pass { columns, lines: v }
}

/// How a picture becomes an output: the lines that are shown, and those that are filtered for it.
struct Frame {
    size: [i64; 2],
    output: [i64; 2],
    shown: [i64; 2],
    lines: [i64; 2],
}

impl Frame {
    fn new(size: [i64; 2], output: [i64; 2]) -> Self {
        // Half the lines, rounded.
        let half = (output[1] * size[0] + output[0]) / (2 * output[0]);
        let first = (size[1] - 2 * half) / 2;
        let shown = [first, first + 2 * half];
        Self { size, output, shown, lines: [down(shown[0], 8), up(shown[1], 8).min(size[1])] }
    }

    fn enlarges(&self) -> bool {
        self.output[0] > self.size[0]
    }
}

/// The full size. `before`: with the picture before this one.
fn video_full(frame: &Frame, before: bool) -> Pass {
    let Frame { size, output, lines, .. } = *frame;
    let [width, height] = size;
    let enlarges = frame.enlarges();
    let margin = TIME_LOSS + COLOUR_NOISE + TONES + SHARPNESS;
    let mut cuts = if enlarges { cuts_to_enlarge(width, output[0], margin) } else { cuts(width, &[output[0]], margin) };
    let n = cuts.len();
    let next = quarter(width);
    let mut kept: Vec<i64> = (0..=n as i64).map(|i| down(next * i / n as i64, 8)).collect();
    kept[n] = next;
    for (cut, kept) in cuts.iter_mut().zip(&mut kept).skip(1) {
        let lowest = (cut.inside[1] + NOISE).min(width) - LINE + NOISE;
        cut.inside[0] = cut.inside[0].min(4 * *kept - 4);
        if cut.inside[0] < lowest {
            cut.inside[0] = lowest;
            *kept += 8;
        }
    }
    let rows = lines[1] - lines[0];
    let step = (frame.shown[1] - frame.shown[0]) * ONE / output[1];
    let made = if enlarges { rows * ONE / step } else { rows };
    let compared = |i: usize| if i < n { down(width * i as i64 / n as i64, 6) } else { width };
    let columns = cuts.iter().enumerate().map(|(i, cut)| {
        let (inside, wanted) = (cut.inside, cut.outputs[0]);
        let mut o = column(size, inside);
        let sharp = finish(&mut o, size, inside, TIME_LOSS, lines);
        o.range(KEPT, inside);
        o.range(SHOWN, wanted);
        o.range(ACROSS + TIME + 4, [0, inside[1] - inside[0]]);
        if before {
            with_before(&mut o, width, inside, copied(rows));
        }
        keep_smaller(&mut o, width, inside, TIME_LOSS, [kept[i], kept[i + 1]]);
        let part = [compared(i), compared(i + 1)];
        let clean = without(inside, TIME_LOSS, width);
        COMPARED.map(|port| o.range(port, part));
        [0, 4].map(|at| o.range(ACROSS + CUTS + at, part.map(|x| x - clean[0])));
        if enlarges {
            let pixels = wanted[1] - wanted[0];
            enlarger(&mut o, width, output[0], wanted, sharp[0]);
            same_size(&mut o, ACROSS, pixels);
            shrink_colours(&mut o, ACROSS, [0, pixels]);
            o.word(600, pixels * made);
            let start = u32::from_le_bytes(o.0[400..404].try_into().expect("four bytes"));
            o.word(400, i64::from(start.wrapping_mul(power(SEED, 8000 * lines[0], 30) as u32) & ((1 << 30) - 1)));
        } else {
            same_size(&mut o, ACROSS, sharp[1] - sharp[0]);
            scale(&mut o, 2, width, output[0], wanted, sharp[0]);
        }
        (0..16).for_each(|i| o.switch(610 + i, true));
        o
    });
    let columns = columns.collect();

    let mut v = pass_lines(size, 0, false, false);
    (0..if enlarges { 3 } else { 2 })
        .for_each(|zoom| v.halves(320 + 10 * zoom, &[0, lines[0], width, rows, enlarges.into()]));
    let needed = part(lines, quarter(height));
    chroma(&mut v, LINES, [0, rows], true);
    cell(&mut v, LINES, cells(size)[1], lines[0]);
    enlarge(&mut v, LINES + COPY, lines, needed, needed[0], lines[0]);
    let quarters = quarter(rows);
    [0, 4].map(|at| v.range(LINES + TIME + at, [0, rows]));
    let before = if before { quarters } else { 1 };
    let read = [lines, lines, needed, [0, before], [0, output[1]], [0, 1], [0, quarters], [0, rows], [0, rows]];
    read.into_iter().enumerate().for_each(|(i, range)| v.range(READ + 4 * i, range));
    for (i, end) in [rows, rows / 2, rows, rows / 2, quarters, quarters / 2, rows, rows / 2].into_iter().enumerate() {
        v.range(LINES + CUTS + 4 * i, [0, end]);
    }
    v.range(LINES + CUTS + 64, [0, rows]);
    same_size(&mut v, LINES, made);
    let first = (frame.shown[0] - lines[0]) * ONE / step;
    shrink_colours(&mut v, LINES, [first, first + output[1]]);
    v.halves(398, &[lines[0]]);
    if enlarges {
        v.words(LINES + ENLARGER, &[(made << 16) | rows, 0, 1, 1, 1, 0, 0, step]);
        v.word(400, 1);
    }
    Pass { columns, lines: v }
}

/// The first two scalers of a video hand on what they get.
fn same_size(block: &mut Block, at: usize, pixels: i64) {
    for half in 0..2 {
        block.scaler(at + SCALERS + 32 * half, 0, ONE, [pixels, pixels]);
        block.range(at + CUTS + 32 + 4 * half, [0, pixels]);
        block.range(at + CUTS + 48 + 4 * half, [0, (pixels / 2 * 2) >> half]);
    }
}

/// The last two only halve the colours.
fn shrink_colours(block: &mut Block, at: usize, range: [i64; 2]) {
    let pixels = range[1] - range[0];
    for half in 0..2 {
        block.scaler(at + SCALERS + 64 + 32 * half, 0, ONE << half, [pixels, pixels >> half]);
        block.range(at + CUTS + 40 + 4 * half, range);
        block.range(at + CUTS + 56 + 4 * half, [0, pixels >> half]);
    }
}

/// The header, and behind it the passes with their columns from right to left. `chain` is the number of sizes.
fn layout(frame: &Frame, head: [i64; 8], chain: usize, passes: Vec<Pass>) -> Block {
    let Frame { size, output, shown, lines } = *frame;
    let count = passes.iter().map(|p| p.columns.len()).sum::<usize>();
    let mut out = Block::new(HEAD + COLUMN * count);
    let copies = std::iter::successors(Some(quarter(size[0])), |w| Some(quarter(*w))).take(chain - 1);
    let parts: i64 = copies.chain([output[0].max(size[0])]).map(|w| divided(w, 200) + 2).sum();
    out.halves(0, &head);
    out.halves(16, &[count as i64, if chain == 3 { parts + 2 } else { parts }]);
    out.word(20, passes.len() as i64);
    out.word(1688, passes.iter().map(|p| work(&p.columns)).sum());
    out.words(1696, &[8, 8]);

    // Each size as a whole and the part that is used, then the same in 1/65536 for every copy.
    let rows = lines[1] - lines[0];
    [1720, 1744].map(|at| out.words(at, &[size[0], size[1], 0, lines[0], size[0], rows]));
    let (mut all, mut used) = (size, rows);
    for level in 0..4 {
        let exact = |v: i64| (v << 16) >> (2 * level);
        let height = if lines != [0, size[1]] { exact(size[1]) } else { all[1] << 16 };
        let part = if level == 0 { shown[1] - shown[0] } else { used };
        let width = all[0] << 16;
        for at in [1768, 1864] {
            out.words(at + 24 * level, &[width, height, 0, exact(shown[0]), width, part << 16]);
        }
        (all, used) = (smaller(all), quarter(used));
    }
    let whole = [size[0], size[1], 0, shown[0], size[0], shown[1] - shown[0]];
    (if chain == 3 { vec![1984, 2032] } else { vec![1960, 1984, 2008, 2032] })
        .into_iter()
        .for_each(|at| out.words(at, &whole));

    let mut at = HEAD;
    for (i, mut pass) in passes.into_iter().enumerate() {
        let start = PASSES + PASS * i;
        pass.lines.word(404, start as i64 - 2);
        pass.lines.halves(408, &[pass.columns.len() as i64]);
        pass.lines.word(412, (at - start) as i64);
        out.0[start..start + PASS].copy_from_slice(&pass.lines.0);
        for column in pass.columns.iter().rev() {
            out.0[at..at + COLUMN].copy_from_slice(&column.0);
            at += COLUMN;
        }
    }
    out
}

/// What the firmware has to know about the modules, where the driver does not replace it.
fn modules([width, height]: [i64; 2], video: bool) -> Block {
    const LAST_FILTER: usize = 3;
    let mut out = Block::new(4 * 646);
    let size = [width, height];
    [0, 4].map(|at| out.words(4 * at, &size));
    let filter: Vec<i64> = input_filter().into_iter().map(i64::from).collect();
    out.words(4 * 60, &filter);
    if video {
        out.words(4 * 12, &filter);
        [48, 52].map(|at| out.words(4 * at, &size));
        out.words(4 * 93, &[1, 1, 1]);
    }
    // The filter over time of the copies mixes nothing in.
    for level in if video { LAST_FILTER } else { 1 }..=LAST_FILTER {
        let at = 152 + 86 * level;
        [(3, 1), (27, 1), (43, 256)].map(|(i, v)| out.word(4 * (at + i), v));
    }
    (0..4).for_each(|i| out.words(4 * (498 + 5 * i), &REDUCTION));
    out.words(4 * 590, &[0x10001, 0, 0x10001, 0x10000, 0x10001]);
    [611, 613, 615, 617].map(|at| out.word(4 * at, 255));
    out
}

/// What the firmware has to know to enlarge a picture.
fn enlarger_head(out: &mut Block, size: [i64; 2], output: [i64; 2]) {
    let phase = ((size[0] + output[0]) * 32 / output[0]) << 15;
    let step = size[0] * ONE / output[0];
    out.words(2224, &[1, 3, 2, phase, phase, step, step]);
}

/// `mixes`: with the module that mixes the full size with its filtered copies.
pub fn photo(size: [i64; 2], output: [i64; 2], mixes: bool) -> Vec<u8> {
    let sizes: Vec<_> = std::iter::successors(Some(size), |size| Some(smaller(*size))).take(4).collect();
    let mut passes: Vec<Pass> =
        (1..4).rev().map(|level| photo_copy(sizes[level], level, level == 3, level == counting_level(size))).collect();
    passes.push(photo_full(size, output, mixes));
    let frame = Frame::new(size, output);
    let mut out = layout(&frame, [1, 20, 20, 0, 0, 0, 0, 0], 4, passes);
    if mixes {
        out.words(2056, &[1, 2]);
    }
    if frame.enlarges() {
        enlarger_head(&mut out, size, output);
    }
    let [across, down] = [0, 1].map(|i| output[i] * ONE / DISPLAY[i]);
    out.words(2252, &[0, ONE, ONE, 3, 3, 1, across, down, 3, 3]);
    // The driver knows by the size how many columns there is room for.
    let room = match (size[0], output[0]) {
        (9248, _) => 47,
        (6528, _) => 35,
        (4624, 9248) => 34,
        (3264, 6528) => 26,
        _ => 24,
    };
    out.0.resize(HEAD + COLUMN * room, 0);
    let mut head = Block::new(12);
    head.words(4, &[1, 1]);
    head.0[..4].copy_from_slice(if mixes { b"IPE1" } else { b"IPE0" });
    [head.0, modules(size, false).0, out.0].concat()
}

/// `room` is the number of columns that the driver expects in each table. The first table is for the second search with
/// up to `steady` columns of blocks, the next for a picture without one before, the last for the search with `finer`.
pub fn video(size: [i64; 2], output: [i64; 2], room: usize, steady: i32, finer: Option<i32>) -> Vec<u8> {
    let frame = Frame::new(size, output);
    let [half, last] = [smaller(size), smaller(smaller(size))];
    let table = |search: Option<i32>| {
        let counts = counting_level(size);
        let rows = if frame.enlarges() { frame.lines.map(|y| y / 4) } else { [0, half[1]] };
        let blocks = |size: [i64; 2], most: [i32; 2]| {
            refinement_blocks(size.map(|v| v as i32), most).map(|blocks| blocks.map(i64::from))
        };
        let fine = search.and_then(|columns| blocks([half[0], rows[1] - rows[0]], [columns, 8]));
        let coarse = search.and_then(|_| blocks(size.map(|v| divided(v, 16)), [4; 2]));
        let passes = vec![
            video_copy(last, 2, counts == 2, [0, last[1]], coarse),
            video_copy(half, 1, counts == 1, rows, fine),
            video_full(&frame, search.is_some()),
        ];
        let mut out = layout(&frame, [1, 0, 20, 14, 10, 10, 0, 14], 3, passes);
        out.words(2056, &[1, 1, 2, 2]);
        out.words(2276, &[ONE, ONE, 3, 3]);
        for (at, blocks) in [(2113, fine), (2149, coarse)] {
            if let Some(blocks) = blocks {
                out.word(2076, 1);
                out.words(at, &[1, SEARCH_THRESHOLD]);
                out.words(at + 12, &blocks);
            }
        }
        if frame.enlarges() {
            out.word(1692, 0x101);
            enlarger_head(&mut out, size, output);
        }
        out.0.resize(HEAD + COLUMN * room, 0);
        out.0
    };
    let mut head = Block::new(8);
    head.0[..4].copy_from_slice(b"IPV1");
    head.word(4, 1);
    let mut file = [head.0, modules(size, true).0, table(Some(steady)), table(None)].concat();
    if finer.is_some() {
        file.extend(table(finer));
    }
    // Room for two more sets of registers, which the driver has from parfocal.
    file.resize(file.len() + 2 * 4 * 832, 0);
    file
}
