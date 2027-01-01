//! Measures the tables of the module `stock` that describe Titan 170 itself, see docs/titan170-tables.md.
//! Uses only pictures that it makes. Needs the drivers qcom-icp-bps and qcom-icp-ipe, and no open camera.

use parfocal_v4l2::{Converter, DmaBuf, FourCc, PixelFormat, Planes};
use std::{
    error::Error,
    fs,
    os::fd::{AsFd, AsRawFd},
    path::Path,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Controls = Vec<(u32, Vec<u8>)>;

fn main() -> Result<()> {
    levels()?;
    let mut ipe = Processor::open("qcom-icp-ipe", (SIZE.0 as u32, SIZE.1 as u32), [b"NV12"; 2])?;
    shifts(&mut ipe)?;
    gains(&mut ipe)
}

struct Processor {
    converter: Converter,
    memory: [Vec<DmaBuf>; 2],
    planes: [Planes; 2],
}

impl Processor {
    fn open(name: &str, (width, height): (u32, u32), formats: [&[u8; 4]; 2]) -> Result<Self> {
        let entry = fs::read_dir("/sys/class/video4linux")?
            .flatten()
            .find(|e| fs::read_to_string(e.path().join("name")).is_ok_and(|n| n.trim_end() == name))
            .ok_or_else(|| format!("no {name}"))?;
        let [input, output] = formats
            .map(|f| Some(PixelFormat { width, height, fourcc: FourCc(u32::from_le_bytes(*f)), stride: 0, size: 0 }));
        let (mut converter, planes) = Converter::open(&Path::new("/dev").join(entry.file_name()), input, output)?;
        let allocate = |p: &Planes| p.sizes.iter().map(|s| DmaBuf::allocate(*s as usize)).collect();
        let memory: [parfocal_v4l2::Result<Vec<_>>; 2] = [allocate(&planes[0]), allocate(&planes[1])];
        let [from, to] = memory;
        converter.start(1, 1)?;
        Ok(Self { converter, memory: [from?, to?], planes })
    }

    /// The bytes at `places` of the result's first plane.
    fn run(&mut self, controls: &Controls, places: &[usize]) -> Result<Vec<u8>> {
        let list: Vec<_> = controls.iter().map(|(id, data)| (*id, &data[..])).collect();
        self.converter.set_controls(&list)?;
        let [from, to] =
            [0, 1].map(|i| self.memory[i].iter().zip(self.planes[i].sizes.iter().copied()).collect::<Vec<_>>());
        self.converter.run((0, &from), (0, &to), 0)?;
        loop {
            let mut ready = libc::pollfd { fd: self.converter.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one pollfd.
            if unsafe { libc::poll(&mut ready, 1, 3000) } < 1 {
                return Err("the processor does not answer".into());
            }
            match self.converter.finish()? {
                Some(true) => break,
                Some(false) => return Err("the job failed".into()),
                None => {}
            }
        }
        // SAFETY: the job is done, nothing writes.
        let map = unsafe { self.memory[1][0].map()? };
        Ok(places.iter().map(|at| map[*at]).collect())
    }
}

fn words(values: impl IntoIterator<Item = u16>) -> Vec<u8> {
    values.into_iter().flat_map(u16::to_le_bytes).collect()
}

fn longs(values: impl IntoIterator<Item = u32>) -> Vec<u8> {
    values.into_iter().flat_map(u32::to_le_bytes).collect()
}

/// Where the global tone curve has its 64 points. Patches with all 1024 raw values and a black level
/// of 0 to 15 give each level of 14 bits once. Six curves, whose ratios are the bits of their
/// index, tell which point the hardware takes.
fn levels() -> Result<()> {
    const BLOCKS: u32 = 0x0098_0900 + 0x1340;
    const PATCH: usize = 96;
    const WIDTH: usize = 4624;
    const HEIGHT: usize = 3468;
    let mut bps = Processor::open("qcom-icp-bps", (WIDTH as u32, HEIGHT as u32), [b"pgAA", b"QBPY"])?;
    let columns = WIDTH / PATCH;
    let stride = bps.planes[0].stride as usize;
    let mut picture = vec![0; bps.planes[0].sizes[0] as usize];
    for (y, line) in picture.chunks_exact_mut(stride).take(HEIGHT).enumerate() {
        for (i, group) in line[..WIDTH / 4 * 5].chunks_exact_mut(5).enumerate() {
            let patch = y / PATCH * columns + (4 * i / PATCH).min(columns - 1);
            let value = patch % 1024;
            group[..4].fill((value >> 2) as u8);
            group[4] = (value & 3) as u8 * 0x55;
        }
    }
    // SAFETY: as large as the buffer, and no job runs.
    unsafe { bps.memory[0][0].write(&picture)? };
    let middle = |i: usize| (i / columns * PATCH + PATCH / 2) * WIDTH + i % columns * PATCH + PATCH / 2;
    let places: Vec<usize> = (0..1024).map(middle).collect();

    let mut knees = [0; 9];
    (1..9).for_each(|i| knees[i] = 2000 * i as u16);
    let mut plain: Controls = vec![
        (BLOCKS + 1, words([1024, 1024, 1024, 0])),
        (BLOCKS + 2, words([0, 1024, 1024, 1024, 1024, 0])),
        (BLOCKS + 4, words([128, 0, 0, 0, 128, 0, 0, 0, 128, 0, 0, 0, 0, 0])),
        (BLOCKS + 5, words([0, 1024, 0, 0, 0, 0, 0, 0, 0, 0, 512, 512, 0, 0, 0, 0, 0, 0, 1023, 1023, 1023, 0])),
        (
            BLOCKS + 6,
            words(
                [[1, 2, 3, 4, 5, 6, 7, 8].map(|i| 2000 * i); 4]
                    .concat()
                    .into_iter()
                    .chain([knees; 4].concat())
                    .chain([4096; 36]),
            ),
        ),
        // Everything above black becomes white.
        (BLOCKS + 7, words((0..195).map(|i| (i % 65 * 511).min(1023)).chain([0]))),
        (BLOCKS + 8, words([1024; 884])),
        (BLOCKS, 0x3fbu32.to_le_bytes().to_vec()),
    ];
    let mut sweep = |ratio: &dyn Fn(u32) -> u32, slope: u32| -> Result<Vec<bool>> {
        let mut bright = vec![false; 1024 * 16];
        for black in 0..16 {
            let offset = [words([black, 0]), longs([2048]), words([0; 4])].concat();
            plain.extend([(BLOCKS + 9, offset), (BLOCKS + 10, longs((0..64).map(ratio).chain([slope; 64])))]);
            for (raw, out) in bps.run(&plain, &places)?.into_iter().enumerate() {
                if let Some(level) = (16 * raw).checked_sub(black.into()) {
                    bright[level] = out > 0;
                }
            }
            plain.truncate(plain.len() - 2);
        }
        Ok(bright)
    };
    let mut points = vec![0; 1024 * 16];
    for bit in 0..6 {
        for (point, bright) in points.iter_mut().zip(sweep(&|i| ((i >> bit) & 1) * 0x3_ffff, 0)?) {
            *point |= u32::from(bright) << bit;
        }
    }
    let seen = &points[1..=16 * 1023];
    if !seen.windows(2).all(|p| p[1] == p[0] || p[1] == p[0] + 1) || seen.last() != Some(&63) {
        return Err("the points of the tone curve are not in order".into());
    }
    let first: Vec<_> = (1..64).map(|point| 1 + seen.partition_point(|p| *p < point)).collect();
    // With a slope alone a point is dark, and the level after it is not.
    let bright = sweep(&|_| 0, 1 << 24)?;
    if first.iter().any(|level| bright[*level] || !bright[*level + 1]) {
        return Err(format!("the slopes start elsewhere than {first:?}").into());
    }
    println!("LEVELS: [0, {}, 16383]", first.iter().map(|l| l.to_string()).collect::<Vec<_>>().join(", "));
    Ok(())
}

const IPE: u32 = 0x0098_0900 + 0x1300;
const SIZE: (usize, usize) = (1440, 1080);
/// What `luma_derivatives` leaves out when the smallest size is 0.
const DIRECTIONS: u32 = 0x93_4f3e;
/// Distance of the patches for the filter, which looks at 4 pixels on each side.
const STEP: usize = 40;

/// The filter for noise alone. All thresholds are the same.
/// `directions`: which comparisons with neighbours it leaves out.
fn filter(kernel: u32, directions: u32, threshold: u32, gains: Option<u32>) -> Controls {
    let mut w = [0u32; 327];
    let size = 4 | (2 << 3);
    let left_out = [2, 5, 8, 9, 11, 13, 14, 17, 18, 19]
        .into_iter()
        .chain(gains.is_none().then_some([12, 16]).into_iter().flatten());
    for word in [0, 33, 34, 46, 47, 71, 252] {
        w[word] = 1;
    }
    (w[1], w[2], w[72], w[127], w[140]) = (3, 0x3f, 9, 127, 1023);
    w[69] = left_out.fold(0, |all, bit| all | (1 << bit));
    w[130..136].fill(threshold * 0x10_0401);
    w[135] &= 0xf_ffff;
    w[136..140].fill(0x80_0080);
    for first in [141, 150] {
        w[first..first + 4].fill(!0);
        w[first + 4] = 0xff;
        w[first + 5..first + 7].fill(128 * 0x10_0401);
        w[first + 7] = 128 * 0x401;
        w[first + 8] = 0xffff;
    }
    (w[191], w[192], w[193]) = (size | (size << 12), kernel, kernel);
    w[194..196].fill(directions);
    for first in [197, 231] {
        (w[first], w[first + 1]) = (0xffff_0000, 0xff00);
    }
    w[199..208].fill(16);
    w[208..217].fill(gains.unwrap_or(0));
    let parameters = [1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 23];
    vec![(IPE + 8, longs(parameters)), (IPE + 9, longs(w)), (IPE, longs([0x21]))]
}

/// `luma` in every patch: where the patch starts, then the pixel in it.
fn filter_picture(ipe: &mut Processor, luma: impl Fn(usize, usize, usize) -> u8) -> Result<()> {
    let stride = ipe.planes[0].stride as usize;
    let mut picture = vec![128; ipe.planes[0].sizes[0] as usize];
    for (y, line) in picture.chunks_exact_mut(stride).take(SIZE.1).enumerate() {
        for (x, pixel) in line.iter_mut().enumerate() {
            *pixel = luma(y / STEP * (SIZE.0 / STEP) + (x / STEP).min(SIZE.0 / STEP - 1), x % STEP, y % STEP);
        }
    }
    // SAFETY: as large as the buffer, and no job runs.
    unsafe { ipe.memory[0][0].write(&picture)? };
    Ok(())
}

/// Which pixels each shift of a kernel register belongs to, and the weights of its values 0 to 3.
/// The centre has the weight 4, the other pixels 1.
fn shifts(ipe: &mut Processor) -> Result<()> {
    filter_picture(ipe, |_, x, y| if (x, y) == (STEP / 2, STEP / 2) { 255 } else { 0 })?;
    let stride = ipe.planes[1].stride as usize;
    let pixels: Vec<(usize, usize)> = (0..5).flat_map(|y| (y..5).map(move |x| (x, y))).collect();
    let middle = (STEP * 13 + STEP / 2) * stride + STEP * 18 + STEP / 2;
    let places: Vec<usize> = pixels.iter().map(|(x, y)| middle + y * stride + x).collect();
    for bit in [3, 6, 9, 11, 13, 15, 17, 19, 21, 23, 25] {
        let mut weights = vec![];
        let mut squares = vec![];
        for value in 0..4 {
            let out = ipe.run(&filter(value << bit, 0xff_ffff, 1023, None), &places)?;
            let weight = |i: usize| (f32::from(out[i]) * 4.0 / f32::from(out[0])).round() as u32;
            if value == 1 {
                let changed = (1..pixels.len()).filter(|i| weight(*i) != 1);
                squares = changed.map(|i| (i, pixels[i].0.pow(2) + pixels[i].1.pow(2))).collect();
            }
            weights.push((1..pixels.len()).map(weight).collect::<Vec<_>>());
        }
        let first = squares.first().ok_or("a shift without an effect")?.0 - 1;
        let weights: Vec<_> = weights.iter().map(|w| w[first]).collect();
        let squares: Vec<_> = squares.iter().map(|s| s.1).collect();
        println!("shift at bit {bit}: squared distances {squares:?}, weights {weights:?}");
    }
    Ok(())
}

/// The gain of all 64 codes, in 16ths: with the threshold 16 and a gain the filter does the same
/// as with another threshold and none. The pictures are compared at edges of 1 to 255 steps.
fn gains(ipe: &mut Processor) -> Result<()> {
    filter_picture(ipe, |patch, x, _| if x >= STEP / 2 && patch < 255 { patch as u8 + 1 } else { 0 })?;
    let (stride, columns) = (ipe.planes[1].stride as usize, SIZE.0 / STEP);
    let edge = |patch: usize| (patch / columns * STEP + STEP / 2) * stride + patch % columns * STEP + STEP / 2;
    let places: Vec<usize> = (0..255).flat_map(|patch| edge(patch) - 5..edge(patch) + 5).collect();
    let without: Vec<_> =
        (0..=128).map(|threshold| ipe.run(&filter(0, DIRECTIONS, threshold, None), &places)).collect::<Result<_>>()?;
    for code in 0..64 {
        let gains = (0..5).fold(0, |all, size| all | (code << (6 * size)));
        let out = ipe.run(&filter(0, DIRECTIONS, 16, Some(gains)), &places)?;
        let same: Vec<_> = (0..without.len()).filter(|threshold| without[*threshold] == out).collect();
        let gain = match same[..] {
            [] => "-".into(),
            [gain] => gain.to_string(),
            [first, .., last] => format!("{first}..{last}"),
        };
        print!("{gain:>3}{}", if code % 8 == 7 { "\n" } else { " " });
    }
    Ok(())
}
