//! All settings for a photo that the processors merge from several raw frames. The raw
//! processor (BPS) develops each frame. The second one (IPE) mixes them one after another,
//! where nothing has moved, into an average with 10 bits. Then the first one cleans the
//! colours of the result, and the second one finishes it like a photo of one frame.
//!
//! These are equal to the recorded settings of four photos of the original camera app, one for
//! each camera of a Galaxy A52, except where the comments say so.

use super::{
    anr::anr10,
    bps::bps,
    maths::{blend_rows, require},
    motion::ica2_lut,
    still::still,
    tf::{tf10, TfJob, TfKind},
    video::{bytes, Controls, INPUT_ICA, STAGES},
    Picture, Result, Shot, Tree,
};

/// Control numbers of the driver's `qcom-icp-bps.h` and `qcom-icp-ipe.h`.
const BLOCKS: u32 = 0x0098_0900 + 0x1340;
const BROKEN_PIXELS: u32 = BLOCKS + 12;
const GREEN_BALANCE: u32 = BLOCKS + 13;
const COLOUR_NOISE: u32 = BLOCKS + 14;
const MODULES_OFF: u32 = BLOCKS + 17;
const ANR_PARAMS: u32 = STAGES + 8;
const ANR_REGS: u32 = STAGES + 9;
const TF_PARAMS: u32 = STAGES + 12;
const TF_REGS: u32 = STAGES + 13;
const TF_REFINEMENT: u32 = STAGES + 14;
const ANR_DC_PARAMS: u32 = STAGES + 21;
const ANR_DC_REGS: u32 = STAGES + 22;
const TF_DC_PARAMS: u32 = STAGES + 23;
const TF_DC_REGS: u32 = STAGES + 24;
const ICA2_LUT: u32 = STAGES + 25;
const TF_DC64_PARAMS: u32 = STAGES + 26;
const TF_DC64_REGS: u32 = STAGES + 27;

/// The filter for noise in colours, in `BLOCKS` and in `MODULES_OFF`.
const COLOUR_NOISE_BLOCK: u32 = 1 << 13;
const GREEN_NOISE: u32 = 1 << 14;
/// Only the filters for noise within a picture and between two.
const MERGE_STAGES: u32 = (1 << 5) | (1 << 7);
/// Parameters of one size of the picture.
const TF_WORDS: usize = 86;
const ANR_WORDS: usize = 14;
const REQUEST: u32 = 1;

/// The size of the small copy of the brightness in which the frames are compared.
pub fn registration(picture: Picture) -> (u32, u32) {
    let third = |side: u32| side.div_ceil(3).next_multiple_of(64);
    (third(picture.width), third(picture.height))
}

/// To develop one raw frame. Its noise in colours stays for `clean`. `exposures` is the ratio of
/// the two exposures that the tones were calculated from, for which `contrast` is what the
/// tuning made of it.
pub fn raw(tree: &Tree, shot: &Shot, exposures: f64) -> Result<Controls> {
    let tree = tree.get("raws")?;
    let mut controls = bps(tree, shot)?;
    controls.retain(|(id, _)| *id != COLOUR_NOISE);
    // The driver can only leave out the noise filter in the green balance for the main camera.
    // For the others it filters with no strength, which is the same.
    let filters = tree.get("bps")?.member("gic_radius").is_some();
    let word = |data: &[u8]| u32::from_le_bytes(data.try_into().expect("four bytes"));
    let quiet = filters && controls.iter().any(|(id, data)| *id == MODULES_OFF && word(data) & GREEN_NOISE != 0);
    for (id, data) in &mut controls {
        match *id {
            BLOCKS => *data = bytes(&[word(data) & !COLOUR_NOISE_BLOCK]),
            MODULES_OFF if quiet => *data = bytes(&[COLOUR_NOISE_BLOCK]),
            MODULES_OFF => *data = bytes(&[word(data) | COLOUR_NOISE_BLOCK]),
            GREEN_BALANCE if quiet => data[6..8].fill(0),
            BROKEN_PIXELS => broken_pixels(tree.get("bps")?, shot.lux, exposures, data)?,
            _ => {}
        }
    }
    Ok(controls)
}

/// What `bps` leaves out here: the ratio of the exposures, and the thresholds of a camera that
/// goes by the light index instead of the gain.
fn broken_pixels(tree: &Tree, lux: f64, exposures: f64, data: &mut [u8]) -> Result<()> {
    let mut put = |at: usize, value: f64| {
        data[2 * at..][..2].copy_from_slice(&((value + 0.5) as u16).to_le_bytes());
    };
    put(10, exposures * 1024.0);
    put(11, 256.0 / exposures);
    let Some(rows) = tree.member("pdpc_lux") else { return Ok(()) };
    let region = blend_rows(rows, "lux", lux)?;
    require(region.len() == 12, "thresholds for broken pixels")?;
    for (at, from) in [0, 1, 4, 5, 6, 7, 8, 11].into_iter().enumerate() {
        put(at, region[from].clamp(0.0, if from < 2 { 255.0 } else { 16383.0 }));
    }
    put(8, region[10].trunc());
    put(9, region[9].trunc());
    Ok(())
}

/// To clean the merged picture of noise in colours.
pub fn clean(tree: &Tree, shot: &Shot) -> Result<Controls> {
    let mut controls = bps(tree.get("raws")?, shot)?;
    controls.retain(|(id, _)| *id == COLOUR_NOISE);
    controls.extend([(MODULES_OFF, bytes(&[0])), (BLOCKS, bytes(&[COLOUR_NOISE_BLOCK]))]);
    Ok(controls)
}

/// To start the average with the first of `frames` frames.
pub fn prefilter(tree: &Tree, shot: &Shot, frames: u32, picture: Picture) -> Result<Controls> {
    noise(tree, shot, (0, frames), None, picture)
}

/// To mix frame `index` into the average. `warp` says where it shows a point of the first one,
/// in pixels of the [`registration`] copy from its middle.
pub fn merge(
    tree: &Tree,
    shot: &Shot,
    (index, frames): (u32, u32),
    warp: &[f32; 9],
    picture: Picture,
) -> Result<Controls> {
    let small = registration(picture);
    let scale = [f64::from(picture.width) / f64::from(small.0), f64::from(picture.height) / f64::from(small.1), 1.0];
    let whole = std::array::from_fn(|i| f64::from(warp[i]) * scale[i / 3] / scale[i % 3]);
    noise(tree, shot, (index, frames), Some(&whole), picture)
}

/// To finish the cleaned picture.
pub fn finish(tree: &Tree, shot: &Shot, picture: Picture) -> Result<Controls> {
    still(tree.get("final")?, shot, picture)
}

fn noise(
    tree: &Tree,
    shot: &Shot,
    (frame, frames): (u32, u32),
    warp: Option<&[f64; 9]>,
    picture: Picture,
) -> Result<Controls> {
    let tree = tree.get("noise")?;
    let Shot { gain, lux, contrast, .. } = *shot;
    let merges = warp.is_some();
    // The average has 10 bits and the developed frames have 8, for which some limits differ.
    let wide = tree.member("anr10_merge").filter(|_| merges);
    let within = anr10(wide.map_or_else(|| tree.get("anr10"), Ok)?, gain, lux, contrast, REQUEST, picture)?;
    let kind = if merges { TfKind::Temporal } else { TfKind::Prefilter };
    let anr = std::array::from_fn(|p| within.iq[ANR_WORDS * p] == 1);
    let job = TfJob { kind, photo: true, frame, frames, anr };
    let sizes = Picture { passes: if merges { 4 } else { 1 }, ..picture };
    let between = tf10(tree.get("tf10")?, gain, lux, contrast, 256, merges, sizes, job)?;
    let filter: Vec<u32> = tree.get("input_ica")?.numbers()?.iter().map(|v| *v as u32).collect();

    let mut controls = vec![
        (ANR_PARAMS, bytes(&within.iq[..ANR_WORDS])),
        (ANR_REGS, bytes(&within.regs[0])),
        (ANR_DC_PARAMS, bytes(&within.iq[ANR_WORDS..])),
        (ANR_DC_REGS, bytes(&within.regs[1..].concat())),
        (TF_PARAMS, bytes(&between.iq[..TF_WORDS])),
        (TF_REGS, bytes(&between.regs[0])),
        (TF_REFINEMENT, bytes(&between.refinement)),
        (INPUT_ICA, bytes(&filter)),
    ];
    if let Some(warp) = warp {
        controls.extend([
            (TF_DC_PARAMS, bytes(&between.iq[TF_WORDS..3 * TF_WORDS])),
            (TF_DC_REGS, bytes(&between.regs[1..3].concat())),
        ]);
        // The tuning of some cameras leaves out the smallest size.
        if between.iq[3 * TF_WORDS] != 0 {
            controls.push((TF_DC64_PARAMS, bytes(&between.iq[3 * TF_WORDS..])));
            controls.push((TF_DC64_REGS, bytes(&between.regs[3])));
        }
        controls.push((ICA2_LUT, bytes(&ica2_lut(warp, picture)?)));
    }
    controls.push((STAGES, bytes(&[MERGE_STAGES])));
    Ok(controls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, fs, path::Path};

    /// Writes what the recorded photos of the original need, for `merged_check.sh` in the
    /// directory of private tools to compare. Each line of `NAME.shots` has the number of
    /// frames, the light, and the warps.
    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn writes_the_recorded_photos() {
        let root = env::var("PARFOCAL_MERGED").expect("PARFOCAL_MERGED has to name the recordings");
        for (name, width, height) in
            [("main", 4624, 3468), ("uw", 4000, 3000), ("front", 3264, 2448), ("macro", 2576, 1932)]
        {
            let picture = Picture { width, height, passes: 4 };
            let file = |end: &str| Path::new(&root).join(format!("{name}.{end}"));
            let tree = Tree::parse(&fs::read(file("tree")).unwrap()).unwrap();
            let mut out = String::new();
            for line in fs::read_to_string(file("shots")).unwrap().lines() {
                let numbers: Vec<f64> = line.split(' ').map(|v| v.parse().unwrap()).collect();
                let [frames, gain, lux, temperature_k, contrast, exposures, digital_gain, r, g, b, ref warps @ ..] =
                    numbers[..]
                else {
                    panic!("short line")
                };
                let shot = Shot { gain, lux, temperature_k, contrast, digital_gain, white_balance: [r, g, b] };
                let frames = frames as u32;
                assert_eq!(warps.len() as u32, 9 * (frames - 1));
                let mut jobs = vec![("bps 0".to_string(), raw(&tree, &shot, exposures)), {
                    ("prefilter".into(), prefilter(&tree, &shot, frames, picture))
                }];
                for (i, warp) in (1..).zip(warps.chunks(9)) {
                    let warp = std::array::from_fn(|k| warp[k] as f32);
                    jobs.push((format!("scale {i}"), Ok(vec![])));
                    jobs.push((format!("bps {i}"), raw(&tree, &shot, exposures)));
                    jobs.push((format!("merge {i}"), merge(&tree, &shot, (i, frames), &warp, picture)));
                }
                jobs.push(("bps merged".into(), clean(&tree, &shot)));
                jobs.push(("final".into(), finish(&tree, &shot, picture)));
                out += "photo\n";
                for (job, controls) in jobs {
                    out += &format!("{job}\n");
                    for (id, data) in controls.unwrap() {
                        out += &id.to_string();
                        data.iter().for_each(|b| out += &format!(" {b:02x}"));
                        out.push('\n');
                    }
                }
            }
            fs::write(file("dump"), out).unwrap();
        }
    }

    #[test]
    fn registration_copies_have_the_recorded_sizes() {
        let of = |width, height| registration(Picture { width, height, passes: 4 });
        assert_eq!([of(4624, 3468), of(4000, 3000)], [(1600, 1216), (1344, 1024)]);
        assert_eq!([of(3264, 2448), of(2576, 1932)], [(1088, 832), (896, 704)]);
    }
}
