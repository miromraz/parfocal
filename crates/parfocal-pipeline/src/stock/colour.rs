//! The colours of the picture: the colour matrix, the gamma curves, less colour in dark parts
//! and shifts of single hues, each for the light of the scene.

use super::maths::{blend, pair_of, region_pair, require, Pair};
use super::{Refused, Result, Shot, Tree};

/// To the nearest whole number, halves away from zero.
pub(super) fn round_i32(v: f32) -> Result<i32> {
    require(v.is_finite(), "a value is not a number")?;
    Ok(v.round() as i32)
}

pub(super) fn exactly<T, const N: usize>(values: Vec<T>, what: &str) -> Result<[T; N]> {
    values.try_into().map_err(|_| Refused(what.into()))
}

/// The regions of `entry`, in one group for each range of the DRC gain. `led`: only those for
/// pictures without flash (0) or with it (1).
fn drc_groups<'a>(entry: &'a Tree, led: Option<f64>) -> Result<Vec<Vec<&'a Tree>>> {
    let selection = |region: &'a Tree, key| region.get("selection")?.get(key);
    let mut groups: Vec<Vec<&Tree>> = Vec::new();
    for region in entry.get("regions")?.items() {
        if let Some(led) = led {
            if selection(region, "led_index")?.number()? != led {
                continue;
            }
        }
        if let Some(first) = groups.first() {
            let same = selection(first[0], "hdr_triggers")? == selection(region, "hdr_triggers")?;
            require(same, "the tuning has regions for several HDR modes")?;
        }
        match groups.last_mut() {
            Some(group) if selection(group[0], "drc_gain")? == selection(region, "drc_gain")? => group.push(region),
            _ => groups.push(vec![region]),
        }
    }
    require(!groups.is_empty(), "the tuning has no regions")?;
    Ok(groups)
}

/// The regions for pictures without flash (0) or with it (1), of an entry that does not depend on
/// the DRC gain.
fn regions(entry: &Tree, led: f64) -> Result<Vec<&Tree>> {
    let [group] = exactly(drc_groups(entry, Some(led))?, "the tuning has several DRC ranges")?;
    Ok(group)
}

fn pair_for(regions: &[&Tree], key: &str, value: f64) -> Result<Pair> {
    let ranges: Vec<_> = regions.iter().map(|r| r.get("selection")?.get(key)?.numbers()).collect::<Result<_>>()?;
    region_pair(&ranges, value)
}

/// What the brightness of the scene is measured by.
#[derive(Clone, Copy)]
enum Exposure {
    Lux(f64),
    Gain(f64),
}

impl Exposure {
    fn of(entry: &Tree, lux: f64, gain: f64) -> Result<Self> {
        match entry.get("aec_exp_control")? {
            Tree::Text(control) if control == "lux_index" => Ok(Self::Lux(lux)),
            Tree::Text(control) if control == "real_gain" => Ok(Self::Gain(gain)),
            _ => Err(Refused("the tuning depends on an unknown measure of the light".into())),
        }
    }

    fn pair(self, regions: &[&Tree]) -> Result<Pair> {
        match self {
            Self::Lux(lux) => pair_for(regions, "lux_index", lux),
            Self::Gain(gain) => pair_for(regions, "aec_gain", gain),
        }
    }
}

/// `values` of the tables for this light, mixed by its colour first, then by the exposure.
fn by_light(
    regions: &[&Tree],
    exposure: Pair,
    cct: f64,
    values: impl Fn(&Tree) -> Result<Vec<f64>>,
) -> Result<Vec<f64>> {
    let by_colour = |region: usize| {
        let tables = regions[region].get("tables")?;
        let pair = pair_of(tables, "cct", cct)?;
        blend(&values(tables.item(pair.a)?)?, &values(tables.item(pair.b)?)?, pair.ratio)
    };
    blend(&by_colour(exposure.a)?, &by_colour(exposure.b)?, exposure.ratio)
}

/// How far a photo with flash is from the usual tuning (0) to that for the flash (1). `led` is how
/// many times brighter the lamp makes the scene. The tuning has the two ends beside its rows for the
/// flash, if it has those.
pub(super) fn lamp_ratio(tuning: &Tree, led: f64) -> Result<f32> {
    let Some(ends) = tuning.member("led").filter(|_| led > 0.0) else { return Ok(0.0) };
    let [start, end] = exactly::<_, 2>(ends.numbers()?, "the ends for the flash")?.map(|v| v as f32);
    require(end > start, "the ends for the flash")?;
    Ok(((led as f32 - start) / (end - start)).clamp(0.0, 1.0))
}

/// The values `key` of the tables for this light, and for as much of the lamp's light.
fn with_lamp(entry: &Tree, led: f64, exposure: Exposure, cct: f64, key: &str) -> Result<Vec<f64>> {
    let values = |index| {
        let regions = regions(entry, index)?;
        by_light(&regions, exposure.pair(&regions)?, cct, |table| table.get(key)?.numbers())
    };
    match lamp_ratio(entry, led)? {
        0.0 => values(0.0),
        ratio => blend(&values(0.0)?, &values(1.0)?, ratio),
    }
}

/// The colour matrix: 9 coefficients in 1/128, row by row for red, green and blue, then 3
/// offsets.
pub fn cc13(entry: &Tree, cct: f64, lux: f64, gain: f64, led: f64) -> Result<[u32; 12]> {
    let exposure = Exposure::of(entry, lux, gain)?;
    let values = |key| with_lamp(entry, led, exposure, cct, key);
    let matrix: [f64; 9] = exactly(values("rgb_row_major")?, "CC: the matrix has a wrong size")?;
    let offsets: [f64; 3] = exactly(values("offsets_rgb")?, "CC: a wrong number of offsets")?;
    // The control that takes the result has no place for another scale.
    require(entry.get("reserve_q_factor")?.number()? as i32 == 0, "CC: the scale is not supported")?;
    coefficients(matrix.map(|v| v as f32), offsets)
}

fn coefficients(matrix: [f32; 9], offsets: [f64; 3]) -> Result<[u32; 12]> {
    let signed = |v: f32, bits: u32| Ok((round_i32(v)? << (32 - bits) >> (32 - bits)) as u32);
    let mut out = [0; 12];
    for (out, v) in out.iter_mut().zip(matrix) {
        *out = signed(v * 128.0, 12)?;
    }
    for (out, v) in out[9..].iter_mut().zip(offsets) {
        *out = signed(v as f32, 11)?;
    }
    Ok(out)
}

/// The same with the matrix that came with the light, if there is one.
pub fn colour_matrix(tree: &Tree, shot: &Shot) -> Result<[u32; 12]> {
    match shot.matrix {
        Some(matrix) => coefficients(matrix, [0.0; 3]),
        None => cc13(tree.get("cc13")?, shot.temperature_k, shot.lux, shot.gain, shot.led),
    }
}

/// The conversion to brightness and colour: 3 weights of brightness in 1/256 and its offset, 8
/// weights of colour in 1/256, and the middle of both colours.
pub fn cv12(entry: &Tree, cct: f64, lux: f64, gain: f64) -> Result<[u32; 14]> {
    let regions = regions(entry, 0.0)?;
    let exposure = Exposure::of(entry, lux, gain)?.pair(&regions)?;
    let values = by_light(&regions, exposure, cct, |table| table.get("values")?.numbers())?;
    let mut out = [0; 14];
    for (i, v) in exactly::<_, 14>(values, "CV: a wrong number of values")?.into_iter().enumerate() {
        out[i] = if matches!(i, 3 | 12 | 13) { v as i32 } else { round_i32(v as f32 * 256.0)? } as u32;
    }
    Ok(out)
}

/// The gamma curves for green, blue and red, 257 knots each.
pub fn gamma15(entry: &Tree, cct: f64, lux: f64, gain: f64) -> Result<[u16; 3 * 257]> {
    let regions = regions(entry, 0.0)?;
    let exposure = Exposure::of(entry, lux, gain)?.pair(&regions)?;
    let mut out = [0; 3 * 257];
    for (out, name) in out.chunks_exact_mut(257).zip(["g", "b", "r"]) {
        let curve: [f64; 257] = exactly(
            by_light(&regions, exposure, cct, |table| channel(table, name)?.get("table_257")?.numbers())?,
            "gamma: a curve has a wrong size",
        )?;
        require(curve.iter().all(|v| (0.0..=1024.0).contains(v)), "gamma: a knot is outside 0 to 1024")?;
        for (out, v) in out.iter_mut().zip(curve) {
            *out = round_i32(v as f32)?.min(1023) as u16;
        }
        // The hardware stores the end as the step from the knot before, in 10 bits.
        let before = i32::from(out[255]);
        out[256] = (before + (round_i32(curve[256] as f32)? - before).clamp(-512, 511)) as u16;
    }
    Ok(out)
}

/// The curve of one colour. There can be a single one for all.
fn channel<'a>(table: &'a Tree, name: &str) -> Result<&'a Tree> {
    let channels = table.get("channels")?.items();
    match channels {
        [all] => Ok(all),
        [_, _, _] => channels
            .iter()
            .find(|channel| matches!(channel.member("channel"), Some(Tree::Text(text)) if text == name))
            .ok_or_else(|| Refused(format!("gamma: the tuning has no curve for {name}"))),
        _ => Err(Refused("gamma: a wrong number of curves".into())),
    }
}

/// Chroma suppression: takes colour away where the picture is dark or has little colour, since
/// it is mostly noise there. Five tables of 16 values, two in each word, and two scales.
pub fn cs20(entry: &Tree, lux: f64, gain: f64, drc: f64) -> Result<[u32; 42]> {
    let groups = drc_groups(entry, None)?;
    let firsts: Vec<_> = groups.iter().map(|group| group[0]).collect();
    let by_drc = pair_for(&firsts, "drc_gain", drc)?;
    let exposure = Exposure::of(entry, lux, gain)?;
    let table = |key| -> Result<[f64; 16]> {
        let values = |region: &Tree| region.get("tables")?.get(key)?.numbers();
        for region in entry.get("regions")?.items() {
            let fits = |v: &f64| *v == 0.0 || (f64::from(f32::MIN_POSITIVE)..2f64.powi(31)).contains(&v.abs());
            require(values(region)?.iter().all(fits), "CS: a value is out of range")?;
        }
        let by_exposure = |group: &[&Tree]| {
            let pair = exposure.pair(group)?;
            blend(&values(group[pair.a])?, &values(group[pair.b])?, pair.ratio)
        };
        let mixed = blend(&by_exposure(&groups[by_drc.a])?, &by_exposure(&groups[by_drc.b])?, by_drc.ratio)?;
        exactly(mixed, "CS: a table has a wrong size")
    };
    let scale = |key| {
        let scale = entry.get(key)?.number()? as i32;
        require(scale >= 0, "CS: a scale is negative")?;
        Ok(scale.min(3) as u32)
    };
    let mut knees = table("y_knee")?.map(|v| v as f32);
    knees[0] = 0.0;
    let (luma_scale, chroma_scale) = (scale("luma_q")?, scale("chroma_q")?);

    let mut starts = knees.map(|v| ((v * 4.0) as u32).min(1023));
    starts[15] = 1023;
    let mut steps = [0; 16];
    for (step, knee) in steps.iter_mut().zip(knees.windows(2)) {
        let inverse = if knee[1] == knee[0] { 0.0 } else { 1.0 / (knee[1] - knee[0]) };
        *step = ((inverse * (4096 << luma_scale) as f32).ceil() as u32).min(4095);
    }
    // The field has 11 bits, so the highest weight, 2048, becomes 0.
    let weights = table("y_weight")?.map(|v| ((v as f32 * 1024.0) as u32 & 0xffff).min(2048) & 0x7ff);
    let low = table("c_thr_lo")?.map(|v| ((v as f32 * 4.0) as u32).min(511));
    let mut slopes = table("c_thr_hi")?.map(|v| (v as f32 * 4.0) as u32);
    for (slope, low) in slopes.iter_mut().zip(low) {
        let distance = f64::from(slope.wrapping_sub(low) as i32);
        *slope = ((1.0 / distance * f64::from(4096 << chroma_scale)) as u32).min(4095);
    }

    let mut out = [0; 42];
    let tables = [starts, weights, low, slopes, steps];
    for (out, pair) in out.iter_mut().zip(tables.as_flattened().chunks_exact(2)) {
        *out = pair[0] | (pair[1] << 16);
    }
    out[40..].copy_from_slice(&[luma_scale, chroma_scale]);
    Ok(out)
}

/// The number of hues and of saturations in the tables of [`tdl10`]. The last hue is the first
/// one again.
const HUES: usize = 25;
const SATURATIONS: usize = 16;

/// Shifts of hue and saturation, each by a table over both: the settings, the two tables in 8
/// banks of 112, and their grid.
pub fn tdl10(entry: &Tree, cct: f64, lux: f64, gain: f64, led: f64) -> Result<[u32; 987]> {
    let root = Root::new(entry)?;
    let exposure = if root.by_lux { Exposure::Lux(lux) } else { Exposure::Gain(gain) };
    let values = |key| with_lamp(entry, led, exposure, cct, key);
    let q11 = |v: f32, limit| Ok(round_i32(v * 2048.0)?.clamp(0, limit));

    let hue_grid = (0..HUES).map(|i| q11(root.float(120 + 4 * i) / 60.0, 12288)).collect::<Result<Vec<_>>>()?;
    let saturation_grid = (0..SATURATIONS).map(|i| q11(root.float(224 + 4 * i), 2048)).collect::<Result<Vec<_>>>()?;

    let mut banks = [[0; 112]; 8];
    let (hue_banks, saturation_banks) = banks.split_at_mut(4);
    // Hues are in degrees, 60 for each corner of the colour hexagon.
    for (banks, key, unit, shift) in
        [(hue_banks, "table0_384", 60.0, root.hue_shift), (saturation_banks, "table1_384", 1.0, root.saturation_shift)]
    {
        let table: [f64; (HUES - 1) * SATURATIONS] = exactly(values(key)?, "TDL: a table has a wrong size")?;
        for (i, v) in table.iter().chain(&table[..SATURATIONS]).enumerate() {
            let v = *v as f32 / unit * 2048.0 / (1 << shift) as f32;
            let (hue, saturation) = (i / SATURATIONS, i % SATURATIONS);
            // Neighbours are in different banks, so the hardware can read four at once.
            banks[2 * (hue % 2) + saturation % 2][8 * (hue / 2) + saturation / 2] =
                round_i32(v)?.clamp(-511, 511) as u32;
        }
    }

    let scalars: [f64; 5] = exactly(values("scalars5")?, "TDL: a wrong number of settings")?;
    let mut limits = [0; 4];
    for (limit, v) in limits.iter_mut().zip(scalars) {
        *limit = q11(v as f32, 2047)?;
    }
    let ramp = |from, to| if to > from { reciprocal(2048, to - from, 2047) } else { 1 };

    let mut out = vec![root.hue_shift, root.saturation_shift];
    out.extend(limits.map(|v| v as u32));
    out.extend([ramp(limits[0], limits[1]), ramp(limits[2], limits[3])]);
    out.push(round_i32(scalars[4] as f32 * 16.0)?.clamp(0, 16) as u32);
    for at in [288, 296] {
        out.push(round_i32(root.float(at) * 512.0)?.clamp(0, 255) as u32);
    }
    out.extend(banks.as_flattened());
    for (grid, one, limit) in [(&hue_grid, 16384, 16383), (&saturation_grid, 2048, 2047)] {
        require(grid.windows(2).all(|w| w[0] < w[1]), "TDL: the grid is not sorted")?;
        out.extend(grid.windows(2).map(|w| reciprocal(one, w[1] - w[0], limit)));
    }
    out.extend(hue_grid.iter().chain(&saturation_grid).map(|v| *v as u32));
    exactly(out, "TDL: a wrong number of results")
}

/// Limits for brightness and colour between which coloured edges are found, or `None` when the
/// gain is too high for that.
pub fn cac22(rows: &Tree, gain: f64) -> Result<Option<[u32; 4]>> {
    let pair = pair_of(rows, "gain", gain)?;
    let values = |row: usize| rows.item(row)?.get("v")?.numbers();
    let (low, high) = (values(pair.a)?, values(pair.b)?);
    let mixed: [f64; 5] = exactly(blend(&low, &high, pair.ratio)?, "coloured edges")?;
    // The switch does not mix.
    let on = if pair.ratio == 1.0 { high[0] } else { low[0] };
    let [_, limits @ ..] = mixed.map(|v| (v + 0.5) as u32);
    Ok((on != 0.0).then_some(limits))
}

/// `one / span`, rounded up.
fn reciprocal(one: i32, span: i32, limit: u32) -> u32 {
    ((one as f32 / span as f32).ceil() as u32).min(limit)
}

/// The part of the TDL tuning that does not depend on the light. The tuning has it as the 40
/// `u64` of the original file, with pairs of `f32` in some of them.
struct Root {
    slots: [u64; 40],
    by_lux: bool,
    hue_shift: u32,
    saturation_shift: u32,
}

impl Root {
    fn new(entry: &Tree) -> Result<Self> {
        let slots: [f64; 40] = exactly(entry.get("root_slots_raw")?.numbers()?, "TDL: wrong number of slots")?;
        require(slots[11] == 0.0 || slots[11] == 1.0, "TDL: unknown measure of the light")?;
        let slots = slots.map(|v| v as i64 as u64);
        Ok(Self {
            slots,
            by_lux: slots[11] == 0,
            hue_shift: slots[38].min(5) as u32,
            saturation_shift: slots[39].min(3) as u32,
        })
    }

    /// The `f32` at an offset in bytes.
    fn float(&self, at: usize) -> f32 {
        f32::from_bits((self.slots[at / 8] >> (8 * (at % 8))) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::super::recorded;
    use super::*;

    #[test]
    fn conversion_between_two_colours_of_light() {
        let list = |values: &[f64]| Tree::List(values.iter().map(|v| Tree::Number(*v)).collect());
        let members =
            |members: Vec<(&str, Tree)>| Tree::Members(members.into_iter().map(|(k, v)| (k.into(), v)).collect());
        let table = |cct: [f64; 2], v: f64| {
            let values = [0.299, 0.587, 0.114, 0.0, v, 0.5, -v, -0.338, 0.5, 0.5, -0.162, -0.162, 512.0, 512.0];
            members(vec![("cct", list(&cct)), ("values", list(&values))])
        };
        let selection = members(vec![
            ("led_index", Tree::Number(0.0)),
            ("drc_gain", list(&[1.0, 12.0])),
            ("hdr_triggers", list(&[])),
            ("lux_index", list(&[1.0, 999.0])),
        ]);
        let tables = Tree::List(vec![table([1.0, 2000.0], 0.25), table([3000.0, 9999.0], 0.75)]);
        let region = members(vec![("selection", selection), ("tables", tables)]);
        let entry =
            members(vec![("aec_exp_control", Tree::Text("lux_index".into())), ("regions", Tree::List(vec![region]))]);
        let words = cv12(&entry, 2500.0, 300.0, 1.0).unwrap().map(|v| v as i32);
        assert_eq!(words, [77, 150, 29, 0, 128, 128, -128, -87, 128, 128, -41, -41, 512, 512]);
    }

    #[test]
    fn coloured_edges_until_the_gain_is_too_high() {
        let list = |values: &[f64]| Tree::List(values.iter().map(|v| Tree::Number(*v)).collect());
        let row =
            |gain: [f64; 2], v: [f64; 5]| Tree::Members(vec![("gain".into(), list(&gain)), ("v".into(), list(&v))]);
        let rows = Tree::List(vec![
            row([1.0, 2.0], [1.0, 10.0, 480.0, 10.0, 5.0]),
            row([4.0, 8.0], [1.0, 10.0, 960.0, 10.0, 5.0]),
            row([16.0, 32.0], [0.0, 10.0, 960.0, 10.0, 5.0]),
        ]);
        assert_eq!(cac22(&rows, 1.0), Ok(Some([10, 480, 10, 5])));
        assert_eq!(cac22(&rows, 3.0), Ok(Some([10, 720, 10, 5])));
        assert_eq!(cac22(&rows, 15.0), Ok(Some([10, 960, 10, 5])));
        assert_eq!(cac22(&rows, 16.0), Ok(None));
    }

    #[test]
    fn the_flash_counts_between_its_two_ends() {
        let tuning = |ends: &[f64]| {
            Tree::Members(vec![("led".into(), Tree::List(ends.iter().map(|v| Tree::Number(*v)).collect()))])
        };
        let ratio = |led| lamp_ratio(&tuning(&[1.0, 2.0]), led).unwrap();
        assert_eq!([0.0, 0.5, 1.0, 1.25, 2.0, 300.0].map(ratio), [0.0, 0.0, 0.0, 0.25, 1.0, 1.0]);
        // Without rows for the flash, or without numbers that make sense.
        assert_eq!(lamp_ratio(&Tree::Members(vec![]), 50.0), Ok(0.0));
        assert!([&[1.0, 1.0][..], &[1.0], &[f64::NAN, 2.0]]
            .iter()
            .all(|ends| lamp_ratio(&tuning(ends), 50.0).is_err()));
    }

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn as_recorded() {
        recorded::check("colour", || {
            |tree, input| {
                let [which, cct, lux, gain, drc] = input.try_into().unwrap();
                match which as u32 {
                    0 => cc13(tree.get("cc13")?, cct, lux, gain, 0.0).map(Vec::from),
                    1 => Ok(gamma15(tree.get("gamma15")?, cct, lux, gain)?.map(u32::from).to_vec()),
                    2 => cs20(tree.get("cs20")?, lux, gain, drc).map(Vec::from),
                    _ => tdl10(tree.get("tdl10")?, cct, lux, gain, 0.0).map(Vec::from),
                }
            }
        });
    }
}
