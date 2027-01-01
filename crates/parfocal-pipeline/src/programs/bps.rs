//! Programs of the processor that makes a picture and its smaller copies from a raw frame (BPS).

use super::{divided, down, quarter, smaller, up, Block, ONE};
use crate::stock::bps::Grid;
use std::iter::successors;

const COLUMN: usize = 376;
const PASS: usize = 204;
/// A header and the two passes, in front of the columns.
const HEAD: usize = 424;
/// Most pixels of a column.
const LINE: i64 = 448;
/// What the filter for noise in colours loses at each side.
const COLOUR_NOISE: i64 = 10;
/// Every column hands on at least these, and the leftmost some more.
const LEAST: [i64; 2] = [128, 156];

/// Where the modules start in a column, for its width, and in a pass, for the lines.
const ACROSS: usize = 28;
const LINES: usize = 24;
/// Behind the cuts.
const CHROMA_SCALER: usize = 60 + 2 * 32;

// Cuts between the modules, from what the one before hands on.
const DEVELOPED: usize = 0;
const COLOUR: usize = 1;
const CLEAN: [usize; 2] = [2, 3];
const REDUCED: [usize; 2] = [4, 5];
const PICTURE: [usize; 2] = [8, 9];
const COPY: [usize; 2] = [10, 11];
const RAW: usize = 14;

struct Pass {
    lines: Block,
    columns: Vec<Block>,
    /// Pixels to calculate. The firmware sets the clock by it.
    work: i64,
}

impl Pass {
    fn of(size: [i64; 2], columns: Vec<Block>, scaled: bool, work: i64) -> Self {
        let [_, height] = size;
        let [fourth, sixteenth] = [quarter(height), quarter(quarter(height))];
        let (copy, picture) = if scaled { (fourth, height) } else { (sixteenth, fourth) };
        let mut lines = Block::new(PASS);
        for (i, end) in [height, copy, picture, 0, 2].into_iter().enumerate() {
            lines.range(4 * i, [0, end]);
        }
        let mut cuts = vec![(DEVELOPED, height), (COLOUR, if scaled { height } else { height / 2 }), (RAW, height)];
        for (pair, end) in [(CLEAN, height), (REDUCED, picture), (PICTURE, picture), (COPY, copy)] {
            cuts.extend([(pair[0], end), (pair[1], end / 2)]);
        }
        for (cut, end) in cuts {
            lines.range(LINES + 4 * cut, [0, end]);
        }
        chroma(&mut lines, LINES, height, scaled);
        if scaled {
            lines.halves(LINES + CHROMA_SCALER + 18, &[2, 1]);
        }
        lines.halves(196, &[columns.len() as i64]);
        Self { lines, columns, work }
    }
}

fn chroma(block: &mut Block, modules: usize, pixels: i64, scaled: bool) {
    let half = i64::from(scaled);
    block.scaler(modules + CHROMA_SCALER, 0, ONE << half, [pixels, pixels >> half]);
}

/// Cuts a module's result, and lets the module in front run.
fn cut(column: &mut Block, which: &[usize], range: [i64; 2]) {
    for module in which {
        column.range(ACROSS + 4 * module, range);
        column.switch(184 + module, true);
    }
}

/// Lens shading is calculated in cells, which have parts. At a cut both need some pixels on either side.
impl Grid {
    fn place(&self, x: i64) -> [i64; 3] {
        let x = x / 2 + self.start[0];
        [x / (self.part[0] << self.level), x / self.part[0] % (1 << self.level), x % self.part[0]]
    }

    fn lengths(&self) -> [(i64, i64); 2] {
        [(self.part[0], 9), (self.part[0] << self.level, 18)]
    }

    fn start_from(&self, x: i64) -> i64 {
        let near = |x: &i64| self.lengths().iter().any(|(all, least)| all - (x / 2 + self.start[0]) % all < *least);
        (0..).map(|i| x + 2 * i).find(|x| !near(x)).expect("a cell is long enough")
    }

    fn end_until(&self, x: i64) -> i64 {
        let near =
            |x: &i64| self.lengths().iter().any(|(all, least)| (1..*least).contains(&((x / 2 + self.start[0]) % all)));
        (0..).map(|i| x - 2 * i).find(|x| !near(x)).expect("a cell is long enough")
    }
}

#[derive(Clone, Copy)]
struct Cut {
    fetch: [i64; 2],
    /// First pixel of the lens shading, and the end of it.
    shaded: [i64; 2],
    picture: [i64; 2],
    /// First pixel of the copy with a quarter of the width, and what of it is written.
    copy: i64,
    copies: [i64; 2],
}

/// The raw frame. `margin` is what the modules in front of the filter for noise in colours lose.
fn full(size: [i64; 2], grid: &Grid, margin: i64) -> Pass {
    let [width, height] = size;
    let lead = margin + COLOUR_NOISE;
    let column = |start: i64, fetch_end: i64, shaded_end: i64, picture_end: i64, copies_end: i64| {
        let shaded = if start > 0 { grid.start_from(start + margin - 4) } else { 0 };
        let first = if start > 0 { shaded + 4 + COLOUR_NOISE } else { 0 };
        let copy = if start > 0 { up(divided(first + 2, 4), 2) } else { 0 };
        Cut {
            fetch: [start, fetch_end],
            shaded: [shaded, shaded_end],
            picture: [first, picture_end],
            copy,
            copies: [up(copy, 8), copies_end],
        }
    };
    let last = column(width - LINE + up(lead, 4), width, width, width, quarter(width));
    let cuts: Vec<Cut> = successors(Some(last), |right| {
        if right.fetch[0] == 0 {
            return None;
        }
        // The copy needs two pixels beyond those of its own.
        let needed = right.picture[0].max(4 * right.copies[0] + 2);
        let shaded_end = |end: i64| grid.end_until(end - margin + 4);
        let fits = |end: &i64| shaded_end(*end) - 4 - COLOUR_NOISE >= needed;
        let end = (0..).map(|i| up(needed + lead, 4) + 4 * i).find(fits).expect("a cell is long enough");
        let next = |start| column(start, end, shaded_end(end), right.picture[0], right.copies[0]);
        let left = next((end - LINE).max(0));
        let short = left.fetch[0] > 0 && left.picture[0] < LEAST[0];
        Some(if short { next(up(LEAST[1] - lead, 4)) } else { left })
    })
    .collect();
    let mut work = 0;
    let columns = cuts.iter().enumerate().map(|(i, c)| {
        let [start, end] = c.fetch;
        let [inside, right] = [start > 0, end < width].map(i64::from);
        let mut o = Block::new(COLUMN);
        o.range(0, c.fetch);
        o.range(4, c.copies);
        o.range(8, c.picture);
        o.range(16, [0, 3072]);
        o.switch(24, inside == 0);
        o.switch(25, right == 0);

        // From here on `first` is what the columns count from.
        let first = c.picture[0] - COLOUR_NOISE * inside;
        let developed = c.shaded[1] - 4 * right - first;
        let clean = developed - COLOUR_NOISE * (inside + right);
        let reduced = if right > 0 { down(c.shaded[1] - 16, 8) + 2 } else { width } - c.picture[0];
        let raw = start + (margin - 4) * inside;
        cut(&mut o, &[RAW], c.shaded.map(|x| x - raw));
        cut(&mut o, &[DEVELOPED, COLOUR], [0, developed]);
        cut(&mut o, &CLEAN, [0, clean]);
        cut(&mut o, &REDUCED, [(4 * c.copy - 2) * inside - c.picture[0], reduced]);
        cut(&mut o, &PICTURE, [0, c.picture[1] - c.picture[0]]);
        cut(&mut o, &COPY, c.copies.map(|x| x - c.copy));
        chroma(&mut o, ACROSS, developed, true);
        o.halves(ACROSS + CHROMA_SCALER + 18, if first % 4 == 0 { &[2, 1] } else { &[1, 2] });

        let place = grid.place(c.shaded[0]);
        o.halves(212, &[place, place].concat());
        o.radius(224, size, [start + 6 * inside, 0], 0);
        o.radius(236, size, [start + (margin - 8) * inside, 0], 0);
        o.radius(312, size, [first, 0], 2);
        o.words(252, &[start / 2 % 32, width - start, 1]);
        o.words(324, &[first, inside]);
        // How far this column reaches into the next one on the left.
        o.word(336, cuts.get(i + 1).map_or(0, |left| left.shaded[1] + 14 - c.picture[0]));
        o.word(372, clean * height);
        work += clean * height;
        o
    });
    let columns = columns.collect();
    Pass::of(size, columns, true, work)
}

/// The copy of a quarter of the width, which becomes those of a 16th and a 64th.
fn copies(size: [i64; 2]) -> Pass {
    let [width, height] = size;
    let next = quarter(width);
    let last = quarter(next);
    // Start and end of what is read, then of the two copies, each with the first pixel that the scaler makes.
    let column = |[start, end]: [i64; 2], ends: [i64; 2]| {
        let inside = i64::from(start > 0);
        let first = [up(divided(start + 2, 4), 4), (up(divided(start + 2, 4), 4) + 4) / 4].map(|v| v * inside);
        ([start, end], first, [[up(first[0] + inside, 8), ends[0]], [up(first[1], 8), ends[1]]])
    };
    let right = column([(16 * last + 8 - LINE).max(0), width], [next, last]);
    let cuts: Vec<_> = successors(Some(right), |([start, _], _, [a, b])| {
        let end = 16 * b[0] + 12;
        (*start > 0).then(|| column([(end - LINE).max(0), end], [a[0], b[0]]))
    })
    .collect();
    let mut work = 0;
    let columns = cuts.iter().enumerate().map(|(i, &([start, end], first, written))| {
        let inside = i64::from(start > 0);
        let right = end < width;
        let pixels = end - start;
        let mut o = Block::new(COLUMN);
        o.range(0, [start, end]);
        o.range(4, written[1]);
        o.range(8, written[0]);
        o.range(16, [0, 3072]);
        o.switch(24, inside == 0);
        o.switch(25, !right);
        cut(&mut o, &[DEVELOPED], [0, pixels]);
        cut(&mut o, &[COLOUR], [0, pixels / 2]);
        cut(&mut o, &CLEAN, [(4 * first[0] - 2 - start) * inside, pixels - 2 * i64::from(right)]);
        let reduced = if right { 4 * written[1][1] + 2 } else { next };
        cut(&mut o, &REDUCED, [(4 * first[1] - 2) * inside - first[0] * inside, reduced - first[0]]);
        cut(&mut o, &PICTURE, written[0].map(|x| x - first[0]));
        cut(&mut o, &COPY, written[1].map(|x| x - first[1]));
        chroma(&mut o, ACROSS, pixels, false);
        o.radius(224, size, [start, 0], 0);
        o.radius(236, size, [start, 0], 0);
        o.radius(312, size, [start, 0], 2);
        o.word(252, start / 2 % 32);
        o.word(324, start);
        o.word(336, cuts.get(i + 1).map_or(0, |(left, ..)| left[1] - start));
        o.word(372, pixels * height);
        work += pixels * height;
        o
    });
    let columns = columns.collect();
    Pass::of(size, columns, false, work)
}

/// `balanced`: with the noise filter of the green balance, which needs two more columns on each side.
pub fn photo(size: [i64; 2], red_first: bool, balanced: bool) -> Vec<u8> {
    let width = size[0];
    let grid = Grid::of(size).expect("the sizes are ours");
    let passes = [full(size, &grid, if balanced { 18 } else { 16 }), copies(smaller(size))];
    // The driver knows by the size how many columns there is room for.
    let room = match width {
        9248 => 48,
        6528 => 34,
        _ => 25,
    };
    let mut layout = Block::new(HEAD + COLUMN * room);
    let count = passes.iter().map(|p| p.columns.len() as i64).sum();
    layout.halves(0, &[count, divided(width, 320) + divided(quarter(width), 128), 2]);
    layout.words(416, &[passes.iter().map(|p| p.work).sum(), 1]);
    let mut at = HEAD;
    for (i, mut pass) in passes.into_iter().enumerate() {
        let start = 8 + PASS * i;
        pass.lines.word(200, (at - start) as i64);
        layout.0[start..start + PASS].copy_from_slice(&pass.lines.0);
        for column in pass.columns {
            layout.0[at..at + COLUMN].copy_from_slice(&column.0);
            at += COLUMN;
        }
    }
    let (first, more) = layout.0.split_at(HEAD + COLUMN * 25);
    let tables = [0; 4728];
    [&registers(size, &grid, red_first).0, &modules(size, &grid, balanced).0, first, &tables, more].concat()
}

/// Mark and version of the file, then the registers. The driver replaces all but these.
fn registers([width, height]: [i64; 2], grid: &Grid, red_first: bool) -> Block {
    let mut out = Block::new(8 + 4 * 186);
    out.0[..4].copy_from_slice(b"BPST");
    out.word(4, 1);
    let mut set = |register: usize, values: &[i64]| out.words(8 + 4 * register, values);
    set(71, &[(height << 16) | width]);
    // Two bits each: which pixel of four is Gr, Gb, R and B, then the colours of the pixels 0, 3, 1 and 2.
    set(80, if red_first { &[0b11_00_10_01, 0b10_10_11_00] } else { &[0b10_01_11_00, 0b11_00_10_10] });
    // The noise filter of the green balance is equally strong everywhere.
    set(84, &[256; 6]);
    set(99, &[64; 4]);
    let inverse = |v: i64| (1 << 20) / v;
    let [part, start] = [grid.part, [0, 1].map(|i| grid.start[i] % grid.part[i])];
    let [across, down] = part.map(|v| (v << grid.level) - 1);
    let count = |v: i64| (inverse(v) << 12) | (v - 1);
    let places = [(start[1] << 16) | start[0], 0, start[1] * inverse(part[1])];
    set(104, &[16 * 12 - 1, (down << 16) | across, count(part[0]), count(part[1])]);
    set(108, &places);
    out
}

/// What the firmware has to know about the modules: which run, and with what size.
fn modules([width, height]: [i64; 2], grid: &Grid, balanced: bool) -> Block {
    const ON: [usize; 31] = [
        44, 48, 56, 68, 76, 84, 88, 160, 168, 172, 176, 200, 204, 220, 264, 280, 416, 420, 424, 428, 432, 440, 444,
        448, 452, 456, 460, 464, 468, 472, 476,
    ];
    let mut out = Block::new(684);
    ON.map(|at| out.word(at, 1));
    out.words(480, &[1, 2]);
    out.word(436, 2);
    out.words(108, &[width, height]);
    out.word(164, balanced.into());
    let axis = |i: usize| {
        let [start, part] = [grid.start[i], grid.part[i]];
        [start / part, start % part]
    };
    let [x, y] = [axis(0), axis(1)];
    let cell = (grid.part[0] << grid.level) - 1;
    out.words(224, &[grid.level.into(), grid.part[0] - 1, cell, 0, x[0], x[1], 15, 0, y[0], y[1]]);
    out.words(304, &[0xffff_ffff, 0xffff_ffff, 0xffff_ffff, 0xffff_ffff, 0xffff]);
    // The filter in front of every reduction to a quarter.
    (0..3).for_each(|i| out.words(504 + 12 * i, &super::REDUCTION));
    // Highest values, of 8 bits for the picture and 10 for the copies.
    [544, 552, 640, 648, 664, 672].map(|at| out.word(at, 255));
    [568, 576, 592, 600, 616, 624].map(|at| out.word(at, 1023));
    out
}
