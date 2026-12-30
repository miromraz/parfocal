//! ASF, the sharpening filter: strengthens edges, less so in skin, noise and the corners.

use super::maths::{blend, region_pair, require};
use super::{Picture, Refused, Result, Tree};

pub struct Asf30 {
    pub regs: [u32; 65],
    /// The switches as the firmware takes them.
    pub iq: [u32; 13],
    /// The lookup tables 1 to 9 of the hardware.
    pub tables: [Vec<u32>; 9],
}

/// Without faces, colour effects or a sharpness chosen by the user.
pub fn asf30(entry: &Tree, gain: f64, lux: f64, drc: f64, picture: Picture) -> Result<Asf30> {
    require(gain > 0.0 && gain <= 65535.0 && (0.0..=65535.0).contains(&lux), "ASF cannot use this light")?;
    let (by_gain, exposure) = match entry.get("aec_exp_control")? {
        Tree::Text(control) if control == "real_gain" => (1, gain),
        Tree::Text(control) if control == "lux_index" => (0, lux),
        _ => return Err(Refused("ASF is controlled by something unknown".into())),
    };
    let hdr = entry.get("hdr_control_raw")?.number()?;
    require([0.0, 1.0, 2.0].contains(&hdr), "ASF has an unknown HDR control")?;
    let selection = Selection {
        regions: entry.get("regions")?,
        levels: [
            // The scale and the HDR ratio are always 1 here.
            Level { trigger: 1.0, interval: None },
            Level { trigger: drc, interval: None },
            Level { trigger: 1.0, interval: Some(hdr as usize) },
            Level { trigger: exposure, interval: Some(by_gain) },
        ],
    };
    let values = Values(selection.visit(entry.get("tree")?, 0)?);

    let tables = tables(&values)?;
    let switches = Switches::new(entry.get("appended_raw")?)?;
    let mix = quantize(values.scalar(1676)? / 100.0, 16.0, 16);
    let mut regs = Vec::with_capacity(65);
    regs.extend(limits(&values)?);
    // No effects: each of eight weights is one.
    regs.push(0x5555);
    regs.extend(filters(&values)?);
    regs.extend(radial(&values, entry.get("radial_anchors")?, picture)?);
    regs.extend(seeds(&values)?);
    regs.extend(skin(&values)?);
    regs.push(switches.presence);
    // No faces.
    regs.resize(65, 0);
    Ok(Asf30 { regs: regs.try_into().expect("resized to this length"), iq: switches.firmware_words(mix), tables })
}

// The values of a region: twelve curves of 64, two pairs of 32 for contrast and chroma, a pair
// of 17 for skin, and the scalars.
const CONTRAST: usize = 768;
const CHROMA: usize = CONTRAST + 64;
const SKIN: usize = CHROMA + 64;
const SCALARS: usize = SKIN + 34;

/// The scalars have the names of their byte offsets in the original's memory: start and count
/// of each run.
const SCALAR_RUNS: [(usize, usize); 7] = [(0, 26), (1640, 10), (1680, 18), (3288, 5), (3308, 8), (3340, 15), (4048, 2)];

/// Coefficients and switches among them. Between two regions, those of the first one count.
const NOT_MIXED: [(usize, usize); 4] = [(0, 26), (1680, 18), (1664, 1), (3304, 1)];

fn scalar_index(offset: usize) -> usize {
    let mut index = SCALARS;
    for (start, count) in SCALAR_RUNS {
        if (start..start + 4 * count).contains(&offset) {
            return index + (offset - start) / 4;
        }
        index += count;
    }
    unreachable!("no scalar {offset}")
}

struct Values(Vec<f64>);

impl Values {
    /// Values of a region that is not mixed with another.
    fn load(row: &Tree) -> Result<Vec<f64>> {
        let tail = row.get("tail")?;
        let lists = [
            (row.get("curves")?, 4, 64),
            (row.get("activity")?, 2, 64),
            (row.get("soft_threshold")?, 2, 64),
            (row.get("gain_weight")?, 2, 64),
            (row.get("weight_modulation")?, 2, 64),
            (tail.get("contrast")?, 2, 32),
            (tail.get("chroma")?, 2, 32),
            (tail.get("skin")?, 2, 17),
        ];
        let mut values = Vec::new();
        for (list, count, length) in lists {
            require(list.items().len() == count, "ASF lacks curves")?;
            for curve in list.items() {
                require(curve.items().len() == length, "ASF has a curve of a wrong length")?;
                values.extend(curve.numbers()?);
            }
        }
        let scalars = row.get("scalars")?;
        for (start, count) in SCALAR_RUNS {
            for i in 0..count {
                values.push(scalars.get(&(start + 4 * i).to_string())?.number()?);
            }
        }
        require(values.iter().all(|v| v.is_finite()), "ASF has values that are not finite")?;
        Ok(values)
    }

    fn scalar(&self, offset: usize) -> Result<f32> {
        self.scalar_in(offset, -1e6, 1e6)
    }

    fn scalar_in(&self, offset: usize, low: f64, high: f64) -> Result<f32> {
        bounded(self.0[scalar_index(offset)], low, high)
    }

    fn scalars_in<const N: usize>(&self, offset: usize, low: f64, high: f64) -> Result<[f32; N]> {
        let mut out = [0.0; N];
        for (i, value) in out.iter_mut().enumerate() {
            *value = self.scalar_in(offset + 4 * i, low, high)?;
        }
        Ok(out)
    }

    fn curve(&self, number: usize) -> &[f64] {
        &self.0[64 * number..][..64]
    }
}

fn bounded(value: f64, low: f64, high: f64) -> Result<f32> {
    require((low..=high).contains(&value), "ASF has a value outside its range")?;
    Ok(value as f32)
}

/// To a whole number from 0 to `max`.
fn quantize(value: f32, scale: f32, max: i32) -> u32 {
    ((value * scale).round() as i32).clamp(0, max) as u32
}

struct Level {
    trigger: f64,
    /// Which of several intervals counts, if the nodes have more than one.
    interval: Option<usize>,
}

/// The regions form a tree: by scale, then DRC, HDR and light.
struct Selection<'a> {
    regions: &'a Tree,
    levels: [Level; 4],
}

impl Selection<'_> {
    fn visit(&self, nodes: &Tree, depth: usize) -> Result<Vec<f64>> {
        let level = &self.levels[depth];
        require((1..=20).contains(&nodes.items().len()), "ASF has too few or too many regions")?;
        let mut intervals: Vec<Vec<f64>> = Vec::new();
        for node in nodes.items() {
            let interval = match level.interval {
                Some(i) => node.get("intervals")?.item(i)?,
                None => node.get("interval")?,
            };
            let interval = interval.numbers()?;
            let valid = interval.len() == 2 && interval.iter().all(|v| v.is_finite()) && interval[0] <= interval[1];
            require(valid && intervals.last().is_none_or(|last| last[1] <= interval[0]), "ASF has a wrong interval")?;
            intervals.push(interval);
        }
        let pair = region_pair(&intervals, level.trigger)?;
        let a = self.descend(nodes.item(pair.a)?, depth)?;
        if pair.a == pair.b {
            return Ok(a);
        }
        let mut mixed = blend(&a, &self.descend(nodes.item(pair.b)?, depth)?, pair.ratio)?;
        if pair.ratio < 1.0 {
            for (offset, count) in NOT_MIXED {
                let range = scalar_index(offset)..scalar_index(offset) + count;
                mixed[range.clone()].copy_from_slice(&a[range]);
            }
        }
        Ok(mixed)
    }

    fn descend(&self, node: &Tree, depth: usize) -> Result<Vec<f64>> {
        if depth + 1 < self.levels.len() {
            return self.visit(node.get("children")?, depth + 1);
        }
        let leaf = node.get("leaf")?.number()?;
        require(leaf >= 0.0, "ASF refers to a region that does not exist")?;
        Values::load(self.regions.item(leaf as usize)?)
    }
}

/// A curve as a table of 256, with mixed values between its knots.
fn expand(curve: &[f64], quantize: impl Fn(f32) -> u32) -> Result<Vec<u32>> {
    let steps = 256 / curve.len();
    let last = curve.len() - 1;
    let between: Vec<_> =
        (0..steps).map(|step| blend(&curve[..last], &curve[1..], step as f32 / steps as f32)).collect::<Result<_>>()?;
    Ok((0..256).map(|i| quantize(*between[i % steps].get(i / steps).unwrap_or(&curve[last]) as f32)).collect())
}

fn tables(values: &Values) -> Result<[Vec<u32>; 9]> {
    // Gains and activity, soft threshold and gain weight, weight modulation, and the rest. Samsung's
    // tuning has shares above 1, which count as 1 below.
    let ranges = [(0..384, 64.0), (384..640, 1024.0), (640..CONTRAST, 64.0), (CONTRAST..SCALARS, 1.0)];
    for (range, max) in ranges {
        values.0[range].iter().try_for_each(|v| bounded(*v, 0.0, max).map(drop))?;
    }

    let share = |v| quantize(v, 256.0, 255);
    let rest = |v| 255 - share(v);
    // Differs from `rest` by one, and in what is cut off.
    let tail = |v| 256 - quantize(v, 256.0, 256).max(1);
    let mut out: [Vec<u32>; 9] = Default::default();
    // The filter works in two layers.
    for layer in 0..2 {
        let gain = |v| quantize(v, 32.0, 255);
        let positive = expand(values.curve(2 * layer), gain)?;
        let negative = expand(values.curve(2 * layer + 1), gain)?;
        let activity = expand(values.curve(4 + layer), rest)?;
        let threshold = expand(values.curve(6 + layer), |v| quantize(v, 1.0, 255))?;
        out[3 * layer] = (0..256)
            .map(|i| u32::from_le_bytes([threshold[i], negative[i], positive[i], activity[i]].map(|v| v as u8)))
            .collect();
        out[3 * layer + 1] = expand(values.curve(8 + layer), rest)?;
        out[3 * layer + 2] = expand(values.curve(10 + layer), share)?;
    }
    let pairs =
        |low: Vec<u32>, high: Vec<u32>| low.into_iter().zip(high).map(|(low, high)| low | (high << 8)).collect();
    for (table, start) in [(6, CHROMA), (7, CONTRAST)] {
        let half = |start: usize| expand(&values.0[start..start + 32], tail);
        out[table] = pairs(half(start)?, half(start + 32)?);
    }
    let half = |start: usize| values.0[start..start + 17].iter().map(|v| tail(*v as f32)).collect();
    out[8] = pairs(half(SKIN), half(SKIN + 17));
    Ok(out)
}

/// The first four registers: how far a pixel may change, and how the two layers are added up.
fn limits(values: &Values) -> Result<[u32; 4]> {
    let limit = |offset| Ok::<_, Refused>((values.scalar(offset)?.round() as i32).clamp(-256, 255) as u32 & 511);
    let switch = |offset| Ok::<_, Refused>((values.scalar(offset)? as i32).clamp(0, 1) as u32);
    let number = |offset, scale, max| Ok::<_, Refused>(quantize(values.scalar(offset)?, scale, max));
    Ok([
        limit(1652)? | (limit(1648)? << 12) | (number(1660, 1.0, 255)? << 23),
        limit(3292)? | (limit(3288)? << 12) | (number(3300, 1.0, 255)? << 23),
        switch(1664)? | (number(1656, 64.0, 255)? << 2) | (switch(3304)? << 16) | (number(3296, 64.0, 255)? << 18),
        number(1640, 1.0, 255)?
            | (number(1644, 32.0, 255)? << 10)
            | (number(1672, 16.0, 15)? << 20)
            | (number(1668, 16.0, 15)? << 26),
    ])
}

/// The coefficients of six symmetric filters, two in each register.
fn filters(values: &Values) -> Result<Vec<u32>> {
    let mut coefficients = Vec::new();
    for (start, count) in [(0, 10), (40, 10), (80, 6), (1680, 6), (1704, 6), (1728, 6)] {
        // The two in the middle of the filter get one and two bits more.
        let narrow = count - 2;
        for i in 0..count {
            let bits = if count == 10 { 10 } else { 8 } + (i + 1usize).saturating_sub(narrow);
            let value = values.scalar(start + 4 * i)? as i32;
            // The original wraps to 16 bits first, except where it does not use vector code.
            let scalar_code = matches!(start, 40 | 1728) && i >= narrow;
            let value = if scalar_code { value } else { i32::from(value as i16) };
            let limit = 1 << (bits - 1);
            coefficients.push(value.clamp(-limit, limit - 1) as u32 & ((1 << bits) - 1));
        }
    }
    Ok(coefficients.chunks_exact(2).map(|two| two[0] | (two[1] << 16)).collect())
}

/// How the strength changes from the centre to the corners: for each layer three straight
/// pieces with start, slope and the shift of the slope.
fn radial(values: &Values, anchors: &Tree, picture: Picture) -> Result<Vec<u32>> {
    let square = |v: u32| u64::from(v / 2).pow(2);
    let area = square(picture.width) + square(picture.height);
    let shift = (u64::BITS - area.leading_zeros()).saturating_sub(12);
    require(anchors.items().len() == 4, "ASF needs four distances")?;
    let mut knots = Vec::new();
    for anchor in anchors.items() {
        let share = bounded(anchor.number()?, 0.0, 1.0)?;
        knots.push((share * area as f32 / (1u64 << shift) as f32).floor() as i32);
    }
    require(knots.windows(2).all(|two| two[0] < two[1]), "ASF has distances that are too close")?;

    let mut regs: Vec<u32> = knots[..3].iter().map(|v| *v as u32).collect();
    regs.push((64 << 8) | shift);
    for start in [3308, 3324] {
        let curve = values.scalars_in::<4>(start, 0.0, 64.0)?.map(|v| v.min(2047.0 / 256.0));
        let mut slopes = [(0, 0); 3];
        for (i, slope) in slopes.iter_mut().enumerate() {
            *slope = slope_register((curve[i + 1] - curve[i]) / (knots[i + 1] - knots[i]) as f32)?;
        }
        regs.extend(curve[..3].iter().map(|v| quantize(*v, 256.0, i32::MAX)));
        regs.extend(slopes.map(|slope| slope.0));
        regs.extend(slopes.map(|slope| slope.1));
    }
    Ok(regs)
}

/// A slope as 12 bits with sign and a shift.
fn slope_register(slope: f32) -> Result<(u32, u32)> {
    require(slope.abs() < 4.0, "ASF changes too fast towards the corners")?;
    let (fraction, mut exponent) = split(slope.abs().into());
    let mut coefficient = (fraction * 2048.0).ceil() as i32;
    if coefficient == 2048 {
        coefficient = 1024;
        exponent += 1;
    }
    let shift = (2 - exponent).max(0) as u32;
    require(shift <= 31, "ASF changes too slowly towards the corners")?;
    Ok((if slope < 0.0 { -coefficient } else { coefficient } as u32 & 0xfff, shift))
}

/// C's `frexp`: a value from 0.5 to 1 and a power of two. Not for negative or subnormal input.
fn split(value: f64) -> (f64, i32) {
    if value == 0.0 {
        return (0.0, 0);
    }
    let exponent = (value.to_bits() >> 52) as i32 - 1022;
    (f64::from_bits((value.to_bits() & ((1 << 52) - 1)) | (1022 << 52)), exponent)
}

fn seeds(values: &Values) -> Result<[u32; 2]> {
    let [a, b, c, d] = values.scalars_in(3384, 0.0, 1e6)?;
    Ok([
        quantize(a, 25.0, 8191) | (quantize(b, 1.0, 255) << 16),
        quantize(c, 1024.0, 65535) | (quantize(d, 1024.0, 1023) << 18),
    ])
}

/// Which colours count as skin, and how much less they are sharpened.
fn skin(values: &Values) -> Result<[u32; 3]> {
    let centre = values.scalars_in::<2>(3340, -100.0, 100.0)?;
    let [low_x, high_x, low_y, high_y, end_x, end_y, core, floor, share] = values.scalars_in(3348, 0.0, 100.0)?;
    require(core < 16.0, "ASF has no edge around the skin colours")?;
    // Limits for faces. There are none, but the original refuses the tuning.
    values.scalars_in::<2>(4048, 0.0, 64.0)?;

    let [hue, saturation] = centre.map(|v| (v * 256.0).round().abs() as u32);
    let [q0, q1, q2, q3] = [low_x, high_x, low_y, high_y].map(|v| quantize(v, 256.0, 255));
    let slope = |from: f32, to: f32| {
        // A falling slope wraps, so it ends up as the steepest one.
        let slope = ((to - from) / (q1 - q0) as f32 * 256.0).round() as i32;
        (slope as u32).min(255)
    };
    let slopes = if q1 > q0 { [slope(low_y, end_x), slope(high_y, end_y)] } else { [0; 2] };
    let factor = (100.0 - floor) / ((16.0 - core) * 200.0) * 256.0;
    Ok([
        saturation.min(255) | (hue.min(1023) << 9) | (q0 << 20),
        q1 | (quantize(factor, 1.0, 128) << 9)
            | (quantize(share, factor, 128) << 18)
            | ((core.round() as u32).clamp(1, 15) << 27),
        slopes[1] | (slopes[0] << 8) | (q3 << 16) | (q2 << 24),
    ])
}

/// Settings that do not depend on the light.
struct Switches {
    /// The firmware's words, but for `mix`.
    words: [u32; 13],
    presence: u32,
}

impl Switches {
    fn new(appended: &Tree) -> Result<Self> {
        let get = |offset: &str| {
            let value = appended.get(offset)?.number()?;
            require((0.0..=f64::from(u32::MAX)).contains(&value), "ASF has a switch outside its range")?;
            Ok::<_, Refused>(value as u32)
        };
        let byte = |offset| get(offset).map(|v| v & 255);
        let any = |offset| get(offset).map(|v| u32::from(v != 0));
        let positive = |offset| get(offset).map(|v| (v as i32).clamp(0, 1) as u32);
        let mut words = [0; 13];
        words[0] = byte("4060")?;
        words[3] = any("4096")?;
        words[4] = any("4100")?;
        words[5] = any("4108")?;
        words[6] = byte("4068")?;
        words[7] = positive("4092")?;
        words[8] = byte("4064")?;
        words[9] = any("4104")?;
        Ok(Self { words, presence: positive("4088")? })
    }

    fn firmware_words(mut self, mix: u32) -> [u32; 13] {
        self.words[11] = mix;
        self.words
    }
}

#[cfg(test)]
mod tests {
    use super::super::recorded;
    use super::*;

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_recordings() {
        recorded::check("asf", || {
            |tree, input| {
                let asf = asf30(tree.get("asf30")?, input[0], input[1], input[2], recorded::picture(&input[3..]))?;
                Ok([&asf.regs[..], &asf.iq, &asf.tables.concat()].concat())
            }
        });
    }

    #[test]
    fn slopes_keep_eleven_bits() {
        assert_eq!(slope_register(0.0), Ok((0, 2)));
        assert_eq!(slope_register(1.0), Ok((1024, 1)));
        assert_eq!(slope_register(-0.75), Ok((0x1000 - 1536, 2)));
        // Rounded up to the next power of two.
        assert_eq!(slope_register(0.99999), Ok((1024, 1)));
        assert!(slope_register(4.0).is_err() && slope_register(1e-12).is_err());
    }

    #[test]
    fn curves_grow_to_256() {
        let knots: Vec<f64> = (0..32).map(f64::from).collect();
        let table = expand(&knots, |v| quantize(v, 8.0, 255)).unwrap();
        assert_eq!((table.len(), table[9], table[247], table[255]), (256, 9, 247, 248));
    }
}
