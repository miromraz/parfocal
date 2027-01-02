//! The files that the driver of Titan 170's picture processors (BPS and IPE) loads, one for each size and kind of job.
//!
//! The processors take a picture in upright columns from right to left, because their line memories are short. A file
//! says what every module reads, drops and hands on in each column, and which modules run. All of that follows from the
//! size. The driver puts the settings for noise, sharpness, tones and colours over it, so here they are neutral.

mod bps;
mod ipe;

/// The sensors' sizes, and whether the first line starts with red.
const PHOTOS: [([i64; 2], bool); 6] = [
    ([4624, 3468], false),
    ([4000, 3000], false),
    ([3264, 2448], true),
    ([2576, 1932], false),
    ([9248, 6936], false),
    ([6528, 4896], true),
];
/// In little light, photos with 64 and 32 megapixels are made from these.
const ENLARGED: [[i64; 2]; 2] = [[4624, 3468], [3264, 2448]];
/// The driver has room for this many columns, and for some sizes a third table.
const VIDEOS: [(&str, [i64; 2], usize, bool); 9] = [
    ("", [1440, 1080], 9, false),
    ("-fhd", [1920, 1088], 11, false),
    ("-uhd", [3840, 2176], 20, true),
    ("-1536x864", [1536, 864], 9, false),
    ("-1728x1728", [1728, 1728], 10, false),
    ("-2304x1296", [2304, 1296], 12, false),
    ("-2400x1352", [2400, 1352], 13, true),
    ("-2880x1296", [2880, 1296], 15, true),
    ("-3264x1840", [3264, 1840], 16, false),
];

/// Name and content of each file.
pub fn programs() -> Vec<(String, Vec<u8>)> {
    let mut files = vec![];
    for (size, red_first) in PHOTOS {
        let name = if size[0] == 4624 { String::new() } else { format!("-{}x{}", size[0], size[1]) };
        files.push((format!("bps-still{name}"), bps::photo(size, red_first, true)));
        // The driver has no name for the other two.
        if ![3264, 2576].contains(&size[0]) {
            files.push((format!("bps-still{name}-nopnr"), bps::photo(size, red_first, false)));
        }
        files.push((format!("ipe-still{name}"), ipe::photo(size, size, true)));
    }
    files.push(("ipe-still-6528x4896-notf".into(), ipe::photo([6528, 4896], [6528, 4896], false)));
    for size @ [width, height] in ENLARGED {
        let output = size.map(|v| 2 * v);
        let name = format!("ipe-still-{width}x{height}-{}x{}", output[0], output[1]);
        files.push((name, ipe::photo(size, output, true)));
    }
    files.extend(VIDEOS.map(|(name, size, room, finer)| {
        (format!("ipe-video{name}"), ipe::video(size, size, room, 8, finer.then_some(10)))
    }));
    files.push(("ipe-video-uhd-front".into(), ipe::video([3264, 2160], [3840, 2176], 18, 10, None)));
    files.into_iter().map(|(name, data)| (format!("a52q-{name}.bin"), data)).collect()
}

/// Scalers count in 1/2^21 of a pixel.
const ONE: i64 = 1 << 21;

/// Weights of the filter in front of every reduction to a quarter.
const REDUCTION: [i64; 3] = [125, 91, 144];

fn down(value: i64, step: i64) -> i64 {
    value.div_euclid(step) * step
}

fn up(value: i64, step: i64) -> i64 {
    -down(-value, step)
}

fn divided(value: i64, by: i64) -> i64 {
    -(-value).div_euclid(by)
}

/// The side of the next smaller copy: a quarter, even.
fn quarter(side: i64) -> i64 {
    (side + 7) / 8 * 2
}

fn smaller(size: [i64; 2]) -> [i64; 2] {
    size.map(quarter)
}

/// Part of a file. All numbers are little endian.
struct Block(Vec<u8>);

impl Block {
    fn new(bytes: usize) -> Self {
        Self(vec![0; bytes])
    }

    fn word(&mut self, at: usize, value: i64) {
        self.0[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
    }

    fn words(&mut self, at: usize, values: &[i64]) {
        values.iter().enumerate().for_each(|(i, v)| self.word(at + 4 * i, *v));
    }

    fn halves(&mut self, at: usize, values: &[i64]) {
        for (i, v) in values.iter().enumerate() {
            self.0[at + 2 * i..][..2].copy_from_slice(&(*v as u16).to_le_bytes());
        }
    }

    /// From `start` up to `end`. The hardware counts the last one in.
    fn range(&mut self, at: usize, [start, end]: [i64; 2]) {
        self.halves(at, &[start, end - 1]);
    }

    fn switch(&mut self, at: usize, on: bool) {
        self.0[at] = on.into();
    }

    /// Phase and step in `ONE`, pixels in and out, and the kind of filter.
    fn scaler(&mut self, at: usize, phase: i64, step: i64, [input, output]: [i64; 2]) {
        self.words(at, &[phase, step]);
        self.halves(at + 8, &[(step != ONE).into(), input, output, 0, 3]);
    }

    /// Where the column starts against the middle of the picture, for settings that change towards the corners.
    fn radius(&mut self, at: usize, size: [i64; 2], start: [i64; 2], inset: i64) {
        let [x, y] = [0, 1].map(|i| start[i] + inset - size[i] / 2);
        self.halves(at, &[x, y]);
        self.word(at + 4, x * x + y * y);
        let (shift, factor) = corner(size, inset);
        self.halves(at + 8, &[shift, factor]);
    }
}

/// Shift and factor that bring the square of the distance from the middle to 2^18 in the corner.
fn corner([width, height]: [i64; 2], inset: i64) -> (i64, i64) {
    let far = |inset: i64| (width / 2 - inset).pow(2) + (height / 2 - inset).pow(2);
    let shift = (0..).find(|shift| (1 << 18 << shift) / far(0) >= 32).expect("a picture has corners");
    (shift, ((1 << 18 << shift) / far(inset)).min(127))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn halves(data: &[u8], at: usize) -> [i64; 2] {
        [at, at + 2].map(|at| i16::from_le_bytes([data[at], data[at + 1]]).into())
    }

    /// The first pixels that the columns read and the ranges that they write, from left to right.
    fn columns(data: &[u8], bytes: usize, count: usize, written: usize) -> Vec<([i64; 2], [i64; 2])> {
        let columns = data.chunks(bytes).take(count).rev();
        columns.map(|c| (halves(c, 0), halves(c, written))).collect()
    }

    fn check(name: &str, columns: &[([i64; 2], [i64; 2])], width: i64, output: i64, line: i64) {
        let mut next = 0;
        for (read, written) in columns {
            assert_eq!(written[0], next, "{name}: a gap or an overlap");
            next = written[1] + 1;
            assert!(read[0] >= 0 && read[1] < width && read[1] - read[0] < line, "{name}: {read:?}");
            // At the edges of the picture nothing more can be read.
            let needed = written.map(|x| x * width / output);
            assert!(read[0] <= (needed[0] - 12).max(0) && read[1] >= (needed[1] + 12).min(width - 1), "{name}");
        }
        assert_eq!(next, output, "{name}");
    }

    /// The second search in the smaller copy of a video, which is the second pass.
    fn blocks_are_whole(name: &str, table: &[u8]) {
        let word = |at: usize| i64::from(i32::from_le_bytes(table[at..at + 4].try_into().unwrap()));
        let [left, count, size] = [2125, 2129, 2133].map(word);
        let passes = [24, 24 + 416].map(|at| halves(table, at + 408)[0] as usize);
        let mut next = 0;
        for column in table[2292 + 628 * passes[0]..].chunks(628).take(passes[1]).rev() {
            let ([read, _], [start, end]) = (halves(column, 0), halves(column, 4));
            let ([on, x], [blocks, first]) = (halves(column, 432), halves(column, 436));
            assert!(end - read < 336, "{name}");
            assert_eq!((on, first, start + x), (1, next, left + size * first), "{name}");
            assert!((1..=4).contains(&blocks) && x > 0 && start + x + size * blocks <= end, "{name}");
            next += blocks;
        }
        assert_eq!(next, count, "{name}");
    }

    #[test]
    fn columns_cover_the_pictures() {
        for (size, red_first) in PHOTOS {
            for balanced in [true, false] {
                let file = bps::photo(size, red_first, balanced);
                let layout = [&file[1436..][..9824], &file[1436 + 9824 + 4728..]].concat();
                let count = halves(&layout, 8 + 196)[0] as usize;
                check("BPS", &columns(&layout[424..], 376, count, 8), size[0], size[0], 448);
            }
        }
        let full_size = |table: &[u8], port: usize| {
            let passes = table[20] as usize;
            let count = |pass: usize| halves(table, 24 + 416 * pass + 408)[0] as usize;
            let before: usize = (0..passes - 1).map(count).sum();
            columns(&table[2292 + 628 * before..], 628, count(passes - 1), port)
        };
        let enlarged = ENLARGED.map(|size| (size, size.map(|v| 2 * v)));
        for (size, output) in PHOTOS.map(|(size, _)| (size, size)).into_iter().chain(enlarged) {
            check("IPE", &full_size(&ipe::photo(size, output, true)[2596..], 20), size[0], output[0], 336);
        }
        let front = ("", [3264, 2160], [3840, 2176], 18, 10);
        for (name, size, output, room, blocks) in
            VIDEOS.map(|(name, size, room, _)| (name, size, size, room, 8)).iter().chain([&front])
        {
            let file = ipe::video(*size, *output, *room, *blocks, None);
            for table in file[2592..].chunks_exact(2292 + 628 * room).take(2) {
                check(name, &full_size(table, 16), size[0], output[0], 336);
            }
            blocks_are_whole(name, &file[2592..][..2292 + 628 * room]);
        }
    }
}
