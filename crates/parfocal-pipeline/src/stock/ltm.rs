//! Local tone mapping: brightens the dark parts of the picture and keeps detail in the bright
//! ones. This calculates its curves for the light of the scene.

use super::colour::{exactly, round_i32};
use super::maths::{blend, region_pair, require};
use super::{Result, Tree};
use std::ops::Range;

/// Where the values of a region are.
mod at {
    use std::ops::Range;

    /// A curve over the brightness, which the firmware calls LA.
    pub const ADAPTATION: Range<usize> = 0..65;
    /// How much to brighten or darken for each brightness of the surroundings.
    pub const SCALE: Range<usize> = 65..130;
    /// How much local contrast to add, for detail brighter and darker than its surroundings.
    pub const CONTRAST: [Range<usize>; 2] = [130..147, 147..164];
    pub const CONTRAST_MINIMUM: usize = 164;
    pub const STRENGTH: usize = 165;
    /// The change of light at which the effect starts to fade, and where it is off.
    pub const FADE: [usize; 2] = [166, 167];
    pub const DARK_STRENGTH: usize = 168;
    pub const BRIGHT_STRENGTH: usize = 169;
    pub const CONTRAST_STRENGTH: usize = 170;
    pub const COUNT: usize = 179;
}

pub struct Tables {
    /// For the table selectors 1 to 13.
    pub tables: [Vec<u32>; 13],
    /// What the firmware gets.
    pub iq: [u32; 23],
}

#[derive(Default)]
pub struct Ltm13 {
    /// The last gamma curve and its inverse, which takes long to find.
    inverse: Option<([i32; 64], [u32; 64])>,
}

impl Ltm13 {
    /// `gamma` are the 65 knots of the gamma curve that follows. `previous_lux` is the light
    /// index of the last frame: the effect is weaker while the light changes.
    pub fn calculate(&mut self, entry: &Tree, gamma: &[f64], lux: f64, drc: f64, previous_lux: f64) -> Result<Tables> {
        let reserve = entry.get("reserve")?;
        let on = |switch| Ok(reserve.get(switch)?.number()? == 1.0);
        // The curve that a tuning turns off can be of any kind.
        let given = on("ltm_scale_manual_curve_enable")? && (on("la_manual_curve_enable")? || !on("la_en")?);
        require(given, "LTM: automatic curves are not supported")?;
        require(lux.is_finite() && previous_lux.is_finite(), "LTM: the light is not a number")?;
        let mut region = select_region(entry.get("regions")?.items(), lux, drc)?;
        apply_strength(&mut region, (lux as f32 - previous_lux as f32).abs());

        let rounded = |range: Range<usize>| region[range].iter().map(|v| round_i32(*v)).collect::<Result<Vec<_>>>();
        let curve = |name| {
            let values: Vec<_> = reserve.get(name)?.numbers()?.iter().map(|v| *v as i32).collect();
            exactly::<_, 65>(values, "LTM: a fixed curve has a wrong size")
        };
        let contrast = |range| {
            let values: Vec<_> = rounded(range)?.iter().map(|v| (*v).clamp(-2048, 2047)).collect();
            Ok(pack(&values, 12, Sign::Base))
        };
        let adaptation = pack(&rounded(at::ADAPTATION)?, 12, Sign::Delta);
        let scale: Vec<_> = rounded(at::SCALE)?.iter().map(|v| i32::from(*v as i16)).collect();
        let [brighter, darker] = at::CONTRAST;
        let inverse = self.inverse_gamma(gamma)?.to_vec();
        Ok(Tables {
            tables: [
                weights(reserve)?,
                adaptation.clone(),
                adaptation,
                pack(&curve("ltm_curve")?, 12, Sign::Delta),
                pack(&scale, 12, Sign::Both),
                pack(&curve("mask_rect_curve")?, 12, Sign::Delta),
                contrast(brighter)?,
                contrast(darker)?,
                inverse.clone(),
                inverse.clone(),
                inverse.clone(),
                inverse.clone(),
                inverse,
            ],
            iq: firmware_parameters(reserve, region[at::CONTRAST_MINIMUM])?,
        })
    }

    /// The curve that undoes `gamma`, because the tone mapping works on linear light.
    fn inverse_gamma(&mut self, gamma: &[f64]) -> Result<[u32; 64]> {
        require(gamma.len() == 65, "LTM: the gamma curve needs 65 knots")?;
        require(gamma.iter().all(|v| (0.0..=1024.0).contains(v)), "LTM: a gamma knot is outside 0 to 1024")?;
        let mut knots = [0; 64];
        for (knot, v) in knots.iter_mut().zip(gamma) {
            *knot = round_i32(*v as f32)?;
        }
        // The original starts with zeros for both, so an empty curve gives an empty inverse.
        let (last, inverse) = self.inverse.get_or_insert(([0; 64], [0; 64]));
        if *last != knots {
            *inverse = exactly(invert(&knots), "LTM: the inverse gamma curve has a wrong size")?;
            *last = knots;
        }
        Ok(*inverse)
    }
}

/// The values for this light. The regions are sorted by the DRC gain. Those with the same gain
/// follow each other, one for each range of the light index, equally many for each gain.
fn select_region(regions: &[Tree], lux: f64, drc: f64) -> Result<[f32; at::COUNT]> {
    let interval = |region: &Tree, key| region.get("selection")?.get(key)?.numbers();
    let gains: Vec<_> = regions.iter().map(|r| interval(r, "drc_gain")).collect::<Result<_>>()?;
    let size = gains.iter().take_while(|gain| **gain == gains[0]).count();
    let equal = size > 0 && regions.len() % size == 0 && gains.chunks(size).all(|g| g.iter().all(|gain| *gain == g[0]));
    require(equal, "LTM: the regions do not form equal groups")?;

    let values = |region: &Tree| {
        let values = region.get("values")?.numbers()?;
        require(values.len() == at::COUNT, "LTM: a region is incomplete")?;
        Ok(values)
    };
    let by_light = |group: usize| {
        let group = &regions[group * size..][..size];
        let ranges: Vec<_> = group.iter().map(|r| interval(r, "lux_index")).collect::<Result<_>>()?;
        let pair = region_pair(&ranges, lux)?;
        blend(&values(&group[pair.a])?, &values(&group[pair.b])?, pair.ratio)
    };
    let gains: Vec<_> = gains.into_iter().step_by(size).collect();
    let pair = region_pair(&gains, drc)?;
    let values = blend(&by_light(pair.a)?, &by_light(pair.b)?, pair.ratio)?;
    require(values.iter().all(|v| v.is_finite()), "LTM: a value is not a number")?;
    exactly(values.iter().map(|v| *v as f32).collect(), "LTM: a region is incomplete")
}

/// Scales the curves by how strong the effect has to be. `change` is how much the light
/// changed since the last frame.
fn apply_strength(region: &mut [f32; at::COUNT], change: f32) {
    let [start, end] = at::FADE.map(|i| region[i]);
    let change = change.min(end).max(start);
    let fade = if start == end { 1.0 } else { ((end - change) / (end - start)).clamp(0.0, 1.0) };
    let [all, dark, bright, contrast] =
        [at::STRENGTH, at::DARK_STRENGTH, at::BRIGHT_STRENGTH, at::CONTRAST_STRENGTH].map(|i| region[i]);

    // The curve is zero in the middle. It brightens before that and darkens after it.
    let scale = &mut region[at::SCALE];
    let without = if scale[0] >= 0.0 { scale.len() } else { 0 };
    let zero = scale.iter().position(|v| *v == 0.0);
    let dark_end = zero.unwrap_or(without);
    let bright_start =
        zero.and_then(|zero| Some(zero + scale[zero..].iter().position(|v| *v != 0.0)?)).unwrap_or(without);
    for (i, v) in scale.iter_mut().enumerate() {
        if i < dark_end {
            *v *= dark;
        } else if i >= bright_start {
            *v *= bright;
        }
        *v = *v * all * fade;
    }
    for v in at::CONTRAST.into_iter().flatten() {
        region[v] = region[v] * contrast * fade;
    }
}

/// The table of weights, two in each word.
fn weights(reserve: &Tree) -> Result<Vec<u32>> {
    let weights: [f64; 24] = exactly(reserve.get("wt")?.numbers()?, "LTM: the weight table has a wrong size")?;
    let word = |high: f64, low: f64| ((high as i32 as u32 & 0xffff) << 8) | (low as i32 as u32 & 0xffff);
    Ok(weights.chunks(4).flat_map(|w| [word(w[3], w[1]), word(w[2], w[0])]).collect())
}

/// Where a packed curve sets the sign bit by itself. Without it, values that do not fit lose
/// their sign.
#[derive(Clone, Copy, PartialEq)]
enum Sign {
    Base,
    Delta,
    Both,
}

/// One word for each value but the last: the value and the step to the next one.
fn pack(values: &[i32], bits: u32, sign: Sign) -> Vec<u32> {
    let mask = (1 << bits) - 1;
    let sign_bit = 1 << (bits - 1);
    let limit = if sign == Sign::Delta { mask } else { sign_bit - 1 } as i32;
    let word = |pair: &[i32]| {
        let (value, next) = (pair[0].min(limit), pair[1].min(limit));
        let mut base = value as u32;
        if sign != Sign::Delta && value < 0 {
            base |= sign_bit;
        }
        let mut delta = next.wrapping_sub(value) as u32;
        if sign != Sign::Base && delta >> 15 != 0 {
            delta |= sign_bit;
        }
        (base & mask) | ((delta & mask) << bits)
    };
    values.windows(2).map(word).collect()
}

/// Looks for the first place where the curve comes closest to each of 65 levels, on the curve
/// as the hardware interpolates it.
fn invert(knots: &[i32; 64]) -> Vec<u32> {
    let curve: Vec<_> = knots.iter().map(|v| (v * 16).min(16380)).chain([16383]).collect();
    let samples: Vec<_> = pack(&curve, 14, Sign::Delta)
        .into_iter()
        .flat_map(|word| {
            let base = (word & 0x3fff) as i32 * 2;
            let delta = (word << 4) as i32 >> 18;
            (0..64).map(move |i| base + ((((delta * i) >> 4) + 1) >> 1))
        })
        .collect();
    let closest = |level: i32| {
        let level = (level * 512).min(32760);
        (0..samples.len()).min_by_key(|i| samples[*i].abs_diff(level)).unwrap_or(0) as i32
    };
    let inverse: Vec<_> = (0..65).map(|level| closest(level) * 4).collect();
    pack(&inverse, 14, Sign::Delta)
}

fn firmware_parameters(reserve: &Tree, contrast_minimum: f32) -> Result<[u32; 23]> {
    let number = |name| reserve.get(name)?.number();
    let switch = |name| Ok((number(name)? as i32).clamp(0, 1) as u32);
    let mut iq = [0; 23];
    iq[0] = 1;
    iq[1] = switch("igamma_en")?;
    iq[2] = switch("la_en")?;
    iq[3] = switch("mask_filter_en")?;
    for (i, (name, limit)) in [("c1", 63), ("c2", 63), ("c3", 63), ("c4", 64)].into_iter().enumerate() {
        iq[5 + i] = round_i32(number(name)? as f32 * 64.0)?.clamp(0, limit) as u32;
    }
    iq[9] = (number("lce_thd")? as i32).clamp(0, 1023) as u32;
    iq[10] = (contrast_minimum as u32).min(1023);

    // The filter weights are powers of two. It divides by their sum: multiply, then shift.
    let kernel: [f64; 6] =
        exactly(reserve.get("mask_filter_kernel")?.numbers()?, "LTM: the mask filter has a wrong size")?;
    let mut sum = 4;
    for (i, (v, places)) in kernel.into_iter().zip([1, 4, 4, 4, 8, 0]).enumerate() {
        let v = (v as i32).clamp(i32::from(i == 0), 6 - i as i32) as u32;
        iq[11 + i] = v;
        if v > 0 {
            sum += places << (v - 1);
        }
    }
    let mut shift = 16;
    while (1 << shift) / sum >= 4095 {
        shift -= 1;
    }
    iq[17] = shift;
    iq[18] = (1 << shift) / sum;
    iq[21] = 1;
    iq[22] = switch("img_process_en")?;
    Ok(iq)
}

#[cfg(test)]
mod tests {
    use super::super::recorded;
    use super::*;

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn as_recorded() {
        recorded::check("ltm", || {
            let mut ltm = Ltm13::default();
            move |tree, input| {
                let gamma = tree.get("ltm_gamma")?.numbers()?;
                let result = ltm.calculate(tree.get("ltm13")?, &gamma, input[0], input[1], input[2])?;
                Ok(result.tables.into_iter().flatten().chain(result.iq).collect())
            }
        });
    }

    #[test]
    fn packs_values_and_steps() {
        assert_eq!(pack(&[1, 3, 2, 5000], 12, Sign::Delta), [0x2001, 0xfff003, 0xffd002]);
        assert_eq!(pack(&[-1, 1], 12, Sign::Both), [0x2fff]);
    }

    #[test]
    fn inverts_a_straight_gamma() {
        let knots: [i32; 64] = std::array::from_fn(|i| 16 * i as i32);
        let inverse = invert(&knots);
        assert_eq!(inverse.len(), 64);
        for (i, word) in inverse.iter().enumerate() {
            assert!((word & 0x3fff).abs_diff(256 * i as u32) <= 4, "{i}: {word:#x}");
        }
    }
}
