//! All settings of the noise and sharpening processor (IPE) for a photo of a single frame.

use super::{
    ltm::Ltm13,
    maths::{blend_rows, require},
    tf::{tf10, TfJob, ON},
    video::{bytes, coloured_edges, common, Controls, INPUT_ICA, STAGES, TF_PARAMS, TF_REFINEMENT, TF_REGS},
    Picture, Refused, Result, Shot, Tree,
};

/// The original varies the noise that it adds with the number of the request. The photos of
/// Samsung's app always have the same.
const REQUEST: u32 = 1;
/// In `STAGES`.
const TF_STAGE: u32 = 1 << 7;

/// `picture` is the processor's input: all four sizes, or only the full one for the Pixel 4a.
pub fn still(tree: &Tree, shot: &Shot, picture: Picture) -> Result<Controls> {
    still_of(tree, shot, picture, REQUEST)
}

fn still_of(tree: &Tree, shot: &Shot, picture: Picture, request: u32) -> Result<Controls> {
    require(matches!(picture.passes, 1 | 4), "a photo needs one size or four")?;
    let tree = tree.get("still")?;
    let Shot { gain, lux, contrast, .. } = *shot;

    // There is no frame to compare with, so this filter only mixes the full size with its
    // denoised copy.
    let job = TfJob { photo: true, ..TfJob::default() };
    let full_size = Picture { passes: 1, ..picture };
    let time = tf10(tree.get("tf10")?, gain, lux, contrast, 256, false, full_size, job)?;
    let gamma = blend_rows(tree.get("ltm_gamma")?, "lux", lux)?;
    let tones = Ltm13::default().calculate(tree.get("ltm13")?, &gamma, lux, contrast, lux)?;

    let mut controls = common(tree, shot, picture, request, grain(tree.get("gra")?, gain, request)?, &time, &tones)?;
    controls.push((INPUT_ICA, bytes(&input_filter())));
    let mut stages = tree.get("stages")?.number()? as u32;
    coloured_edges(tree, gain, &mut controls, &mut stages)?;
    // Without any strength the filter turns itself off, and then the driver wants no settings.
    if time.iq[ON] == 0 {
        controls.retain(|(id, _)| ![TF_PARAMS, TF_REGS, TF_REFINEMENT].contains(id));
        stages &= !TF_STAGE;
    }
    // The switches come last, when everything that they turn on is there.
    controls.push((STAGES, bytes(&[stages])));
    Ok(controls)
}

/// Fine grain: how much for each brightness of Y, Cb and Cr, then the switches for the noise
/// that hides steps (colour, brightness), the strength, and three seeds.
pub(super) fn grain(tuning: &Tree, gain: f64, request: u32) -> Result<Vec<u8>> {
    const VALUES: usize = 1 + 3 * 32;
    let mut values = vec![];
    // The end of the last region that starts at a lower gain. Unlike elsewhere, the original
    // mixes these in `f64`.
    let mut before = None;
    for region in tuning.get("regions")?.items() {
        let next = region.get("v")?.numbers()?;
        require(next.len() == VALUES, "the grain has a wrong number of values")?;
        let interval = region.get("gain")?;
        let (start, end) = (interval.item(0)?.number()?, interval.item(1)?.number()?);
        match before {
            Some(before) if gain < start => {
                let ratio = (gain - before) / (start - before);
                values.iter_mut().zip(next).for_each(|(a, b): (&mut f64, f64)| *a += (b - *a) * ratio);
            }
            _ => values = next,
        }
        if gain <= end || gain < start {
            break;
        }
        before = Some(end);
    }
    let rounded: Vec<u32> = values.iter().map(|v| (v + 0.5) as i64 as u32).collect();
    let (strength, tables) = rounded.split_first().ok_or_else(|| Refused("the grain has no regions".into()))?;
    let pair = |name: &str| -> Result<[u32; 2]> {
        let node = tuning.get(name)?;
        Ok([node.item(0)?.number()? as u32, node.item(1)?.number()? as u32])
    };
    let request = request.wrapping_mul(6).wrapping_add(1);
    Ok(bytes(&[tables, &pair("dither")?, &[*strength, request], &pair("seeds")?].concat()))
}

/// How the processor reads its input: no margin, 8 bits, and the weights of the Catmull-Rom
/// filter between two pixels, in 1/4096 for each 1/32 of the way.
pub(super) fn input_filter() -> Vec<u32> {
    const OUTER: fn(f64) -> f64 = |t| -0.5 * t.powi(3) + t.powi(2) - 0.5 * t;
    const NEAR: fn(f64) -> f64 = |t| 1.5 * t.powi(3) - 2.5 * t.powi(2) + 1.0;
    const FAR: fn(f64) -> f64 = |t| -1.5 * t.powi(3) + 2.0 * t.powi(2) + 0.5 * t;
    let weights = |weight: fn(f64) -> f64, first: f64| -> [i32; 16] {
        std::array::from_fn(|i| ((if i == 0 { first } else { weight(i as f64 / 32.0) }) * 4096.0).round() as i32)
    };
    // The first place of two rows has the weight for half way instead.
    let rows = [weights(OUTER, 0.0), weights(NEAR, NEAR(0.5)), weights(FAR, OUTER(0.5))];
    let words = rows.as_flattened().chunks_exact(2).map(|two| (two[0] as u32 & 0xffff) | ((two[1] as u32) << 16));
    [0, 1, 0, 512, 512, 1].into_iter().chain(words).collect()
}

#[cfg(test)]
mod tests {
    use super::super::recorded::{check, stock};
    use super::*;

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_recordings() {
        check("still", || {
            |tree, input| {
                let [gain, lux, temperature_k, contrast, width, height, whole] = input.try_into().unwrap();
                let shot = Shot {
                    gain,
                    lux,
                    temperature_k,
                    contrast,
                    digital_gain: 1.0,
                    white_balance: [1.0; 3],
                    matrix: None,
                    tones: None,
                    led: 0.0,
                };
                let picture = Picture { width: width as u32, height: height as u32, passes: 4 };
                let mut results = vec![];
                for (id, data) in still(tree, &shot, picture)? {
                    results.extend([id, data.len() as u32]);
                    if whole == 1.0 {
                        let padded: Vec<u8> = data.iter().copied().chain([0; 3]).collect();
                        results.extend(padded.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())));
                    } else {
                        // To save space, most cases have only a checksum (FNV-1a) of each control.
                        let hash = |hash: u64, byte: &u8| (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3);
                        let sum = data.iter().fold(0xcbf2_9ce4_8422_2325, hash);
                        results.extend([sum as u32, (sum >> 32) as u32]);
                    }
                }
                Ok(results)
            }
        });
    }

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_original() {
        stock("still", || {
            |tree, input| {
                let [gain, lux, temperature_k, contrast, width, height, request] = input.try_into().unwrap();
                let shot = Shot {
                    gain,
                    lux,
                    temperature_k,
                    contrast,
                    digital_gain: 1.0,
                    white_balance: [1.0; 3],
                    matrix: None,
                    tones: None,
                    led: 0.0,
                };
                let picture = Picture { width: width as u32, height: height as u32, passes: 4 };
                still_of(tree, &shot, picture, request as u32)
            }
        });
    }

    /// What a photo with flash has different here.
    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn flash_matches_the_original() {
        stock("flash", || {
            |tree, input| {
                let [lux, temperature_k, gain, led] = input.try_into().unwrap();
                let shot = Shot {
                    gain,
                    lux,
                    temperature_k,
                    contrast: 1.0,
                    digital_gain: 1.0,
                    white_balance: [1.0; 3],
                    matrix: None,
                    tones: None,
                    led,
                };
                let picture = Picture { width: 4624, height: 3468, passes: 4 };
                still(tree, &shot, picture)
            }
        });
    }

    #[test]
    fn refuses_missing_tuning() {
        let shot = Shot {
            gain: 2.0,
            lux: 300.0,
            temperature_k: 5e3,
            contrast: 1.0,
            digital_gain: 1.0,
            white_balance: [1.0; 3],
            matrix: None,
            tones: None,
            led: 0.0,
        };
        let picture = Picture { width: 4624, height: 3468, passes: 4 };
        assert!(still(&Tree::Nothing, &shot, picture).is_err());
        assert!(still(&members(vec![("still", members(vec![]))]), &shot, picture).is_err());
    }

    fn list(values: &[f64]) -> Tree {
        Tree::List(values.iter().map(|v| Tree::Number(*v)).collect())
    }

    fn members(all: Vec<(&str, Tree)>) -> Tree {
        Tree::Members(all.into_iter().map(|(name, node)| (name.into(), node)).collect())
    }

    #[test]
    fn grain_changes_between_regions() {
        let region = |gain: [f64; 2], v: f64| members(vec![("gain", list(&gain)), ("v", list(&[v; 97]))]);
        let tuning = |regions| {
            members(vec![("regions", Tree::List(regions)), ("dither", list(&[1.0, 0.0])), ("seeds", list(&[8.0, 9.0]))])
        };
        let known = tuning(vec![region([1.0, 2.0], 10.0), region([4.0, 8.0], 20.0)]);
        for (gain, value) in [(0.5, 10), (2.0, 10), (3.0, 15), (4.0, 20), (99.0, 20)] {
            let expected = [vec![value; 96], vec![1, 0, value, 7, 8, 9]].concat();
            assert_eq!(grain(&known, gain, 1), Ok(bytes(&expected)), "{gain}");
        }
        assert!(grain(&tuning(vec![]), 1.0, 1).is_err());
        assert!(grain(&tuning(vec![members(vec![("gain", list(&[1.0, 2.0])), ("v", list(&[1.0]))])]), 1.0, 1).is_err());
    }

    #[test]
    fn input_filter_keeps_the_brightness() {
        let words = input_filter();
        let weight = |i: usize| (words[6 + i / 2] >> (16 * (i % 2))) as u16 as i16;
        assert_eq!((words.len(), weight(0), weight(16), weight(32)), (30, 0, 2304, -256));
        // A quarter of the way; the fourth weight is the first one from the other side.
        let far_side = (4096.0 * (-0.5 * 0.75f64.powi(3) + 0.75f64.powi(2) - 0.375)) as i16;
        assert_eq!(weight(8) + weight(24) + weight(40) + far_side, 4096);
    }
}
