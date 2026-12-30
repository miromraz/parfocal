//! The image processor's settings: it corrects the sensor's response, removes noise and
//! broken pixels, and gives the colours and tones that the next processor expects.

use super::{
    block::Block,
    bps::{shading_gain, Grid},
    colour::{colour_matrix, gamma15},
    maths::{blend, blend_rows, pair_of, require},
    Refused, Result, Shot, Tree,
};
use crate::ShadingMesh;

/// The processor works with 14 bits.
const WHITE: f32 = 16383.0;
/// Colours of the sensor's filter: R, Gr, Gb, B.
const COLOURS: usize = 4;
/// Points of a linearization curve: eight inputs, then nine outputs.
pub(super) const CURVE: usize = 17;

pub const LENS_SHADING: u16 = 0x8004;

/// All blocks but crop and focus windows. Without lens shading, if the tuning has none.
/// `readout` is the size of the sensor's image. Without the second processor, `alone`, its colours and tones go in here.
pub fn ife(tree: &Tree, shot: &Shot, alone: bool, readout: (u32, u32)) -> Result<Vec<Vec<u8>>> {
    let ife = tree.get("ife")?;
    let gain = f64::from(shot.gain as f32);
    let cct = shot.temperature_k;
    require((1.0..=511.875).contains(&gain) && (1.0..=100_000.0).contains(&cct), "gain or colour temperature")?;
    let mut blocks = vec![];

    if let Some(gtm) = ife.member("gtm") {
        let words = match shot.tones {
            Some(words) => words.to_vec(),
            None => global_tone(&by_contrast(gtm, shot.contrast, "lux", shot.lux)?)?,
        };
        blocks.push(Block::new(0x8009).longs(words).finish(520));
    }

    let levels = ife.get("bls")?;
    let by_lux = levels.item(0)?.member("lux").is_some();
    let level = if by_lux { blend_rows(levels, "lux", shot.lux) } else { blend_rows(levels, "gain", gain) }?;
    let (black, black_block) = black_level(&level)?;

    if let Some((grid, gains)) = lens_shading(ife, shot.lux, cct, readout)? {
        let place = [grid.part, grid.start].concat().into_iter().map(|v| v as u16);
        let block = Block::new(LENS_SHADING).words(place).words([grid.level as u16, 0, 0, 0]);
        blocks.push(block.words(gains.into_iter().map(|v| shading_gain(v) as u16)).finish(1792));
    }

    let radii = ife.member("anchors").map_or(Ok(vec![0.0, 0.4, 0.6, 0.8, 1.0]), Tree::numbers)?;
    blocks.push(noise(&by_contrast(ife.get("abf")?, shot.contrast, "gain", gain)?, black, readout, &radii)?);
    blocks.push(broken_pixels(ife.get("bpc")?, gain, shot.white_balance, black)?);

    // Without linearization there is nothing to stretch.
    let mut curves = vec![0.0; COLOURS * CURVE];
    let mut linearization = None;
    if let Some(linear) = ife.member("linear") {
        let coloured = |row: usize| {
            let row = linear.item(row)?.get("cct")?;
            let pair = pair_of(row, "cct", cct)?;
            blend_curves(&row.item(pair.a)?.get("v")?.numbers()?, &row.item(pair.b)?.get("v")?.numbers()?, pair.ratio)
        };
        let pair = pair_of(linear, "gain", gain)?;
        curves = blend_curves(&coloured(pair.a)?, &coloured(pair.b)?, pair.ratio)?;
        linearization = Some(linearize(&curves));
    }
    blocks.push(stretch(shot.digital_gain as f32, &curves, black));
    blocks.extend(linearization);
    blocks.push(black_block);

    // The hardware counts green, blue, red. Its white balance has 7 bits after the point.
    let balance = [1, 2, 0].map(|c| rounded(f64::from(shot.white_balance[c] as f32 * 128.0), 4095) as u16 * 8);
    blocks.push(Block::new(1).words(balance).finish(32));

    let mut matrix = [128, 0, 0, 0, 128, 0, 0, 0, 128];
    let gamma: [Vec<u16>; 3];
    if alone {
        let ccm = colour_matrix(tree, shot)?;
        matrix = std::array::from_fn(|i| ccm[i] as i32);
        // Three curves with four times as many points, green, blue, red.
        let tones = gamma15(tree.get("gamma15")?, cct, shot.lux, gain)?;
        gamma = [0, 1, 2].map(|c| (0..65).map(|i| tones[257 * c + 4 * i].min(1023)).collect());
    } else {
        let regions = ife.get("gamma")?;
        let pair = pair_of(regions, "lux", shot.lux)?;
        let curve = |region: usize| blend_rows(regions.item(region)?.get("cct")?, "cct", cct);
        let knots = blend(&curve(pair.a)?, &curve(pair.b)?, pair.ratio)?;
        require(knots.len() == 195, "tone curve")?;
        let knot = |c: usize, i: usize| rounded(knots[65 * c + i], if i == 64 { 1024 } else { 1023 }) as u16;
        gamma = [1, 2, 0].map(|c| (0..65).map(|i| knot(c, i)).collect());
    }
    // Column by column, inputs and outputs in the hardware's order.
    let coefficients = [1, 2, 0].into_iter().flat_map(|column| [1, 2, 0].map(|row| matrix[3 * row + column]));
    blocks.push(Block::new(3).words(coefficients.map(|c| c as u16 & 0xfff)).finish(40));
    let mut steps = vec![];
    for (from, to) in gamma.iter().flat_map(|curve| curve.iter().zip(&curve[1..])) {
        let (from, step) = (i32::from(*from), i32::from(*to) - i32::from(*from));
        require(from <= 1023 && (-512..=511).contains(&step), "tone curve")?;
        steps.push(from as u32 | ((step as u32 & 0x3ff) << 10));
    }
    blocks.push(Block::new(9).longs(steps).finish(776));
    Ok(blocks)
}

/// The mesh for a readout and its gains, or `None` if the tuning has no lens shading.
fn lens_shading(ife: &Tree, lux: f64, cct: f64, readout: (u32, u32)) -> Result<Option<(Grid, Vec<f32>)>> {
    if ife.member("lsc").is_none() {
        return Ok(None);
    }
    let [width, height] = [readout.0, readout.1].map(i64::from);
    let whole = ife.get("size")?;
    let whole = [whole.item(0)?.number()? as i64, whole.item(1)?.number()? as i64];
    let grid = Grid::of([width, height])?;
    // The sensor can also join pixels in place of reading fewer.
    let gains = grid.mesh(ife, lux, cct, whole, if whole[0] >= 2 * width { 2 } else { 1 })?;
    Ok(Some((grid, gains)))
}

/// The lens shading that `ife` uses for this light.
pub fn shading_mesh(tree: &Tree, lux: f64, cct: f64, readout: (u32, u32)) -> Result<Option<ShadingMesh>> {
    let found = lens_shading(tree.get("ife")?, lux, cct, readout)?;
    // The hardware counts pixels of one colour.
    let pixels = |lengths: [i64; 2]| lengths.map(|v| 2 * v as u32);
    Ok(found.map(|(grid, gains)| ShadingMesh {
        cell: pixels(grid.part),
        cells: 1 << grid.level,
        outside: pixels(grid.start),
        gains,
    }))
}

/// Put other gains in the block of `ife` for lens shading.
pub fn change_shading(block: &mut [u8], gains: &[f32]) {
    const START: usize = 24;
    for (word, gain) in block[START..].chunks_exact_mut(2).zip(gains) {
        word.copy_from_slice(&(shading_gain(*gain) as u16).to_le_bytes());
    }
}

/// Values that depend on how much the shadows are lifted, and on one more number.
fn by_contrast(regions: &Tree, contrast: f64, key: &str, trigger: f64) -> Result<Vec<f64>> {
    let pair = pair_of(regions, "drc", contrast)?;
    let rows = |region: usize| blend_rows(regions.item(region)?.get("rows")?, key, trigger);
    blend(&rows(pair.a)?, &rows(pair.b)?, pair.ratio)
}

pub(super) fn rounded(value: f64, high: i64) -> i64 {
    (value + 0.5).floor().clamp(0.0, high as f64) as i64
}

fn values<const N: usize>(all: &[f64], what: &str) -> Result<[f64; N]> {
    all.try_into().map_err(|_| Refused(format!("{what}: {} values instead of {N}", all.len())))
}

/// What to take off for black, and how much to stretch the rest.
pub(super) fn black_offset(level: f64) -> (u16, u32) {
    let offset = (level + 0.5).floor() as i64;
    let scale = match offset {
        _ if level == 16384.0 => 2048,
        16384 => 65535,
        _ => {
            let stretch = (16384.0 / f64::from((16384 - offset) as f32)) as f32;
            (f64::from((f64::from(stretch) * 2048.0) as f32) as i64).min(131_071) & 0xffff
        }
    };
    (offset.min(16383) as u16, scale as u32)
}

fn black_level(region: &[f64]) -> Result<(u16, Vec<u8>)> {
    let [level, red, blue, green_red, green_blue, ..] = *region else {
        return Err(Refused("black level".into()));
    };
    let (offset, scale) = black_offset(level);
    let limit = |v: f64| (v as i64).min(16383) as u16;
    let thresholds = [red, green_blue, blue, green_red].map(limit);
    Ok((offset, Block::new(0x8002).words([offset, 0]).longs([scale]).words(thresholds).finish(32)))
}

/// Brightness ratios for 64 fixed levels, then the slopes between them.
pub(super) fn global_tone(region: &[f64]) -> Result<Vec<u32>> {
    const LEVELS: [i64; 65] = [
        0, 2, 4, 7, 13, 21, 31, 45, 62, 83, 107, 137, 169, 201, 233, 265, 297, 329, 361, 428, 463, 499, 538, 578, 621,
        665, 712, 760, 811, 863, 919, 976, 1037, 1098, 1164, 1230, 1300, 1371, 1447, 1524, 1605, 1687, 1774, 1861,
        1954, 2047, 2146, 2245, 2456, 2679, 2915, 3429, 3999, 4630, 5323, 6083, 6911, 7812, 8787, 9840, 10975, 12193,
        13499, 14894, 16383,
    ];
    let region: [f64; 66] = values(region, "global tone")?;
    let strength = region[65] as f32;
    let ratios: [i64; 65] = std::array::from_fn(|i| {
        let ratio = 4096.0 + strength * (region[i] as f32 - 4096.0);
        (f64::from(ratio) + 0.5).floor() as i64
    });
    let slopes = (0..64).map(|i| {
        let (rise, width) = ((ratios[i + 1] - ratios[i]) * 256, LEVELS[i + 1] - LEVELS[i]);
        let half = if rise >= 0 { width / 2 } else { -(width / 2) };
        ((rise + half) / width).clamp(-(1 << 25), (1 << 25) - 1) as u32
    });
    Ok(ratios[..64].iter().map(|r| *r as u32 & 0x3_ffff).chain(slopes).collect())
}

/// The output of a linearization curve.
fn evaluate(curve: &[f64], x: f32) -> f32 {
    let (knee, base) = curve.split_at(8);
    let [knee, base] = [knee, base].map(|v| v.iter().map(|v| *v as f32).collect::<Vec<_>>());
    let i = knee.iter().take_while(|k| x >= **k).count();
    let (from, to, low, high) = match i {
        0 => (0.0, knee[0], base[0], base[1]),
        8 => (knee[7], WHITE, base[8], WHITE),
        _ => (knee[i - 1], knee[i], base[i], base[i + 1]),
    };
    if from == to {
        return WHITE;
    }
    low + (x - from) * (high - low) / (to - from)
}

pub(super) fn blend_curves(a: &[f64], b: &[f64], ratio: f32) -> Result<Vec<f64>> {
    require(a.len() == COLOURS * CURVE && b.len() == a.len(), "linearization")?;
    if ratio == 0.0 {
        return Ok(a.to_vec());
    }
    if ratio == 1.0 {
        return Ok(b.to_vec());
    }
    let mut mixed = vec![];
    for (a, b) in a.chunks(CURVE).zip(b.chunks(CURVE)) {
        let knee = blend(&a[..8], &b[..8], ratio)?;
        let [low, high] =
            [a, b].map(|curve| knee.iter().map(|x| evaluate(curve, *x as f32).into()).collect::<Vec<_>>());
        let mut base = vec![0.0];
        base.extend(blend(&low, &high, ratio)?.iter().map(|y| y.clamp(0.0, WHITE.into())));
        if knee[0] != base[1] {
            base[1] = 0.0;
        }
        mixed.extend(knee.into_iter().chain(base));
    }
    Ok(mixed)
}

fn linearize(curves: &[f64]) -> Vec<u8> {
    let (mut knees, mut bases, mut slopes) = (vec![], vec![], vec![]);
    for curve in curves.chunks(CURVE) {
        let (knee, base) = curve.split_at(8);
        let rise = |i: usize| (base[i + 1] - base[i]) as f32;
        slopes.push(if knee[0].abs() < 1e-9 { 1.0 } else { rise(0) / knee[0] as f32 });
        for i in 1..8 {
            let width = (knee[i] - knee[i - 1]) as f32;
            slopes.push(if f64::from(width.abs()) < 1e-9 { 0.0 } else { rise(i) / width });
        }
        let white = f64::from(WHITE);
        slopes.push(if knee[7] < white { (white - base[8]) as f32 / (white - knee[7]) as f32 } else { 0.0 });
        knees.extend(knee.iter().map(|v| rounded(*v, 16383) as u16));
        bases.extend(base.iter().map(|v| rounded(*v, 16383) as u16));
    }
    let slopes = slopes.iter().map(|s: &f32| rounded((s * 2048.0).into(), 16383) as u32);
    Block::new(0x8003).words(knees).words(bases).longs(slopes).finish(288)
}

/// Digital gain, more of it for colours whose curve starts higher.
fn stretch(digital_gain: f32, curves: &[f64], black: u16) -> Vec<u8> {
    const LIMIT: f32 = 31.999;
    let start = |c: usize| (f64::from(WHITE) - curves[CURVE * c]) as f32;
    let gains: [f32; COLOURS] = std::array::from_fn(|c| digital_gain * (WHITE / start(c)));
    let highest = gains.into_iter().fold(0.0, f32::max);
    let limited = |gain: f32| if highest > LIMIT { gain * (LIMIT / highest) } else { gain };
    let gains = gains.map(|gain| rounded((limited(gain) * 1024.0).into(), 32767) as u16);
    Block::new(0x8006).words(gains).words([black.min(4095)]).finish(24)
}

/// Finds pixels that are far brighter or darker than their neighbours.
fn broken_pixels(rows: &Tree, gain: f64, white_balance: [f64; 3], black: u16) -> Result<Vec<u8>> {
    let pair = pair_of(rows, "gain", gain)?;
    let low = rows.item(pair.a)?.get("v")?.numbers()?;
    let mut region: [f64; 8] =
        values(&blend(&low, &rows.item(pair.b)?.get("v")?.numbers()?, pair.ratio)?, "broken pixels")?;
    // The switches do not mix.
    if pair.ratio != 1.0 {
        region[..3].copy_from_slice(&low[..3]);
    }
    let [hot_off, cold_off, same_colour, most, least, offset, single_offset, threshold] = region;

    let [r, g, b] = white_balance.map(|v| v as f32);
    require(r >= 1e-6 && g >= 1e-6 && b >= 1e-6, "white balance")?;
    let ratio = |x: f32, y: f32| rounded((x / y * 4096.0).into(), 131_071).max(128) as u32;
    let switch = |v: f64| v.min(1.0) as u8;
    let word = |v: f64, high: i64| rounded(v, high) as u16;
    Ok(Block::new(0x8007)
        .longs([ratio(r, g), ratio(b, g), ratio(g, r), ratio(g, b)])
        .words([black.min(4095), word(offset, 16383), word(single_offset, 16383), word(threshold, 8191)])
        .bytes([switch(hot_off), switch(cold_off), switch(same_colour)])
        .bytes([rounded(most, 127).max(64) as u8, rounded(least, 64) as u8])
        .finish(40))
}

/// The noise filter for the sensor's raw pixels. It is stronger towards the corners, where
/// lens shading makes noise brighter.
fn noise(region: &[f64], black: u16, readout: (u32, u32), radii: &[f64]) -> Result<Vec<u8>> {
    let region: [f64; 99] = values(region, "raw noise filter")?;
    let radii: [f64; 5] = values(radii, "raw noise filter radii")?;
    let word = |v: f64, high: i64| rounded(v, high) as u16;
    let byte = |v: f64, high: i64| rounded(v, high) as u8;

    let levels: [i64; 65] = std::array::from_fn(|i| {
        let product = region[7 + i].min(511.0) * region[98];
        rounded(if product == 0.0 { 8192.0 } else { 8192.0 / product }, 511)
    });
    let changes = levels.windows(2).map(|w| (w[1] - w[0]).abs().min(511) as u16);

    // Distance from the middle, squared.
    let x = (-i64::from(readout.0) / 2).clamp(-3120, 3110);
    let y = (-i64::from(readout.1) / 2).clamp(-8192, -5);
    let corner = (x * x + y * y).min(0x494_8900);
    let corner_shift = (0..15).find(|s| corner >> s < 8192).unwrap_or(15);
    let anchors = radii.map(|r| {
        let r = r as f32;
        (r * r * 4095.0) as i64
    });
    let (mut bases, mut slopes, mut shifts) = (vec![], vec![], vec![]);
    for strengths in [&region[88..93], &region[93..98]] {
        let base = |i: usize| rounded(((strengths[i] * 256.0) as f32).into(), 255);
        for i in 0..4 {
            let gap = (anchors[i + 1] - anchors[i]).clamp(1, 4095);
            let fall = (base(i) - base(i + 1)).clamp(1, 255);
            let log = |v: i64| (v as f64).ln() as f32;
            let shift = ((log(gap) + log(255) - log(fall)) / log(2)) as i64;
            bases.push(base(i) as u8);
            slopes.push(((fall << shift) / gap).min(255) as u8);
            shifts.push(shift.min(15) as u8);
        }
    }

    // How much of a small difference stays, by brightness.
    let (dark, bright) = (region[82], region[83]);
    let high = if bright == dark { (dark + 1.0) as f32 } else { bright as f32 };
    let gap = rounded(((f64::from(high) - dark) as f32).into(), 1023);
    let share = |v: f64| rounded(((v * 256.0) as f32).into(), 256);
    let (kept, change) = (share(region[84]), share(region[86]) - share(region[84]));
    // A gap of 0 has no slope, and the driver refuses it.
    require(gap != 0, "raw noise filter anchors")?;
    let shift = (1..=10).rev().find(|s| ((change << s) / gap).abs() <= 256).unwrap_or(0);
    let slope = f64::from(((change << shift) as f64 / gap as f64) as f32).round().clamp(-256.0, 256.0);

    const DISTANCE_LIMITS: [f64; 3] = [4.0, 2.0, 1.0];
    let distances = (0..6).map(|i| {
        let least = if i % 3 == 0 { 1.0 } else { 0.0 };
        region[72 + i].clamp(least, DISTANCE_LIMITS[i % 3]) as u8
    });
    Ok(Block::new(0x8008)
        .words(levels[..64].iter().map(|v| *v as u16).chain(changes))
        .longs([corner as u32])
        .words(anchors[..4].iter().map(|v| *v as u16))
        .words([x as u16, y as u16, black.min(4095), word(region[4], 4095)])
        .words([word(dark, 1023), gap as u16, kept as u16, kept as u16])
        .words([slope as i16 as u16; 2])
        .bytes(bases.into_iter().chain(slopes).chain(shifts))
        .bytes((78..82).map(|i| byte(region[i], 64)))
        .bytes([shift as u8, shift as u8, corner_shift as u8, byte(region[6], 4), byte(region[5], 4)])
        .bytes(distances)
        .bytes([byte(region[0], 63), byte(region[1], 63), byte(region[3], 14), byte(region[2], 14), 1, 0])
        .finish(344))
}

#[cfg(test)]
mod tests {
    use super::super::{
        recorded::{check, stock},
        Result, Shot, Tree,
    };

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_recordings() {
        check("ife", || {
            |tree, input| {
                let blocks = run(tree, input)?;
                let size = blocks.iter().map(Vec::len).sum::<usize>() as u32;
                let words = blocks.concat().chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
                Ok([vec![1, size], words].concat())
            }
        });
    }

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_original() {
        let kind = |block: &[u8]| u16::from_le_bytes([block[0], block[1]]).into();
        stock("ife", || move |tree, input| Ok(run(tree, input)?.into_iter().map(|b| (kind(&b), b)).collect()));
    }

    fn run(tree: &Tree, input: &[f64]) -> Result<Vec<Vec<u8>>> {
        let shot = Shot {
            gain: input[0],
            lux: input[1],
            temperature_k: input[2],
            contrast: input[3],
            digital_gain: input[4],
            white_balance: [input[6], input[7], input[8]],
            matrix: None,
            tones: None,
        };
        super::ife(tree, &shot, input[9] == 1.0, (input[10] as u32, input[11] as u32))
    }
}
