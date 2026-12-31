//! All settings of the noise and sharpening processor (IPE) for the frames of a stream.

use super::{
    anr::anr10,
    asf::asf30,
    colour::{cac22, colour_matrix, cs20, cv12, exactly, gamma15, tdl10},
    ltm::{Ltm13, Tables},
    motion::{ica2_lut, Motion, Moved, IDENTITY},
    still::{grain, input_filter},
    tf::{tf10, Tf10, TfJob},
    Picture, Result, Shot, Tree,
};

/// Control numbers of the driver's `qcom-icp-ipe.h`.
const BASE: u32 = 0x0098_0900 + 0x1300;
pub(super) const STAGES: u32 = BASE;
const CCM: u32 = BASE + 1;
const CST: u32 = BASE + 2;
const CV: u32 = BASE + 3;
const GAMMA: u32 = BASE + 4;
const ASF_PARAMS: u32 = BASE + 5;
const ASF_REGS: u32 = BASE + 6;
const ASF_LUT: u32 = BASE + 7;
const ANR_PARAMS: u32 = BASE + 8;
const ANR_REGS: u32 = BASE + 9;
const LTM_PARAMS: u32 = BASE + 10;
const LTM_LUTS: u32 = BASE + 11;
pub(super) const TF_PARAMS: u32 = BASE + 12;
pub(super) const TF_REGS: u32 = BASE + 13;
pub(super) const TF_REFINEMENT: u32 = BASE + 14;
pub const TF_RESET: u32 = BASE + 15;
const TF_ICA: u32 = BASE + 16;
pub(super) const INPUT_ICA: u32 = BASE + 17;
const TDL: u32 = BASE + 18;
const CS: u32 = BASE + 19;
const GRA: u32 = BASE + 20;
const ANR_DC_PARAMS: u32 = BASE + 21;
const ANR_DC_REGS: u32 = BASE + 22;
const TF_DC_PARAMS: u32 = BASE + 23;
const TF_DC_REGS: u32 = BASE + 24;
const ICA2_LUT: u32 = BASE + 25;
const CAC: u32 = BASE + 26;

/// Every stage but the one that adds grain, for a tuning that does not say.
const ALL_STAGES: u32 = 0x3ff;
/// Sizes of the picture that the program filters: 1/1, 1/4 and 1/16.
pub const PASSES: usize = 3;
/// The stage that adds grain. Some tunings hide what the noise filters leave behind it.
const GRAIN: u32 = 1 << 10;
/// The stage that takes off coloured edges. Not all versions of the processor have it.
const EDGES: u32 = 1 << 11;
/// Smaller changes of the light do not count.
const SAME: f64 = 1e-9;

/// Controls with their content, in the order in which they have to be set.
pub type Controls = Vec<(u32, Vec<u8>)>;

/// The settings of one stream, frame by frame.
pub struct Video {
    tree: Tree,
    picture: Picture,
    gamma: Vec<f64>,
    frames: u32,
    /// The tone mapping starts without a past for this many frames, until the first measured
    /// light.
    no_past: u32,
    /// What `held` was calculated for, and whether that had a frame to compare with.
    held_for: Option<([f32; 4], Option<[f32; 9]>, bool)>,
    held: Controls,
    lux: f64,
    motion: Motion,
    tones: Ltm13,
}

impl Video {
    /// `width` and `height` are the size of the processor's input. `passes` is 1 for a
    /// program that filters only that, and else `PASSES`.
    pub fn new(tree: Tree, (width, height): (u32, u32), passes: usize, fps: u32) -> Result<Self> {
        Ok(Self {
            gamma: tree.get("ltm_gamma")?.numbers()?,
            tree,
            picture: Picture { width, height, passes },
            frames: 0,
            no_past: if fps > 30 { 5 } else { 4 },
            held_for: None,
            held: vec![],
            lux: 0.0,
            motion: Motion::default(),
            tones: Ltm13::default(),
        })
    }

    /// The next frame's controls. `id` varies the noise that hides steps between colours.
    /// `vectors` say what moved since the frame before. Without them the filter over time
    /// has to be reset, as on the first frame. With a single pass their content is not used.
    pub fn controls(&mut self, id: u32, shot: &Shot, vectors: Option<&[u8]>) -> Result<Controls> {
        self.frames += 1;
        let vectors = vectors.filter(|_| self.frames > 1);
        let moved = match self.picture.passes {
            1 => Moved { confidence: 256, transform: IDENTITY },
            _ => self.motion.step(vectors, self.frames, (self.picture.width, self.picture.height))?,
        };
        self.moved(id, shot, &moved, vectors.is_some())
    }

    /// `compared`: there is a frame before, from which `moved` starts.
    fn moved(&mut self, id: u32, shot: &Shot, moved: &Moved, compared: bool) -> Result<Controls> {
        // The original calculates again only when one of these changes.
        let light = [shot.gain, shot.lux, shot.temperature_k, shot.contrast].map(|v| v as f32);
        let previous_lux = if self.frames <= self.no_past { shot.lux } else { self.lux };
        self.lux = shot.lux;
        let same = |old: &[f32]| light.iter().zip(old).all(|(new, old)| f64::from(new - old).abs() < SAME);
        // After a failure, start over with the next frame.
        let (steady, steady_grain, before) = match self.held_for.take() {
            // The contrast makes no difference to the grain.
            Some((old, matrix, compared)) => (same(&old) && matrix == shot.matrix, same(&old[..3]), Some(compared)),
            None => (false, false, None),
        };
        if !steady || before != Some(compared) {
            let mut new = self.calculate(id, shot, previous_lux, moved.confidence, compared)?;
            // Whether there is a frame to compare with makes no difference to these two. They
            // keep the noise of the frame that they were calculated for.
            for (new, old) in new.iter_mut().zip(&self.held) {
                if match new.0 {
                    ANR_PARAMS | ANR_REGS | ANR_DC_PARAMS | ANR_DC_REGS => steady,
                    GRA => steady_grain,
                    _ => false,
                } {
                    new.1.clone_from(&old.1);
                }
            }
            self.held = new;
        }
        self.held_for = Some((light, shot.matrix, compared));

        let mut controls = self.held.clone();
        if self.picture.passes > 1 {
            controls.push((ICA2_LUT, bytes(&ica2_lut(&moved.transform, self.picture)?)));
        }
        Ok(controls)
    }

    fn calculate(
        &mut self,
        id: u32,
        shot: &Shot,
        previous_lux: f64,
        confidence: u32,
        compared: bool,
    ) -> Result<Controls> {
        let (tree, picture) = (&self.tree, self.picture);
        let Shot { gain, lux, contrast, .. } = *shot;
        let time = tf10(tree.get("tf10")?, gain, lux, contrast, confidence, compared, picture, TfJob::default())?;
        let tones = self.tones.calculate(tree.get("ltm13")?, &self.gamma, lux, contrast, previous_lux)?;

        let mut stages = tree.member("stages").map_or(Ok(ALL_STAGES.into()), Tree::number)? as u32;
        let grain = if stages & GRAIN == 0 { given::<102>(tree, "gra")? } else { grain(tree.get("grain")?, gain, id)? };
        let mut controls = common(tree, shot, picture, id, grain, &time, &tones)?;
        if picture.passes > 1 {
            controls.push((TF_DC_PARAMS, bytes(&time.iq[86..86 * 3])));
            controls.push((TF_DC_REGS, bytes(&time.regs[1..3].concat())));
        } else {
            controls.extend([INPUT_ICA, TF_ICA].map(|id| (id, bytes(&input_filter()))));
            // This program leaves out two parts of the noise filter in a stream, or the firmware
            // hangs: that for grains in brightness and in colour, and the second filter.
            for (id, data) in &mut controls {
                if *id == ANR_PARAMS {
                    data[4..16].copy_from_slice(&bytes(&[1; 3]));
                }
            }
        }
        coloured_edges(tree, gain, &mut controls, &mut stages)?;
        controls.push((STAGES, bytes(&[stages])));
        controls.sort_by_key(|control| control.0);
        Ok(controls)
    }
}

/// What a photo needs as well as a stream. `id` varies the noise that hides steps between
/// colours. The order is that of the original's photos.
pub(super) fn common(
    tree: &Tree,
    shot: &Shot,
    picture: Picture,
    id: u32,
    grain: Vec<u8>,
    time: &Tf10,
    tones: &Tables,
) -> Result<Controls> {
    let Shot { gain, lux, temperature_k: cct, contrast, led, .. } = *shot;
    let sharpening = asf30(tree.get("asf30")?, gain, lux, contrast, picture)?;
    let noise = anr10(tree.get("anr10")?, gain, lux, contrast, id, picture)?;

    // The tables hold several values in each number, and the driver takes them apart.
    const ROWS: [usize; 9] = [4, 1, 1, 4, 1, 1, 2, 2, 2];
    let mut table = vec![];
    for (numbers, rows) in sharpening.tables.iter().zip(ROWS) {
        for row in 0..rows {
            let start = table.len();
            table.extend(numbers.iter().map(|n| (n >> (8 * row)) as u8));
            table.resize(start + 256, 0);
        }
    }

    let mut controls = vec![
        (CST, given::<21>(tree, "cst")?),
        (CCM, bytes(&colour_matrix(tree, shot)?)),
        (
            CV,
            match tree.member("cv12") {
                Some(entry) => bytes(&cv12(entry, cct, lux, gain)?),
                None => given::<14>(tree, "cv")?,
            },
        ),
        (GAMMA, gamma15(tree.get("gamma15")?, cct, lux, gain)?.iter().flat_map(|v| v.to_le_bytes()).collect()),
        (LTM_PARAMS, bytes(&tones.iq)),
        (LTM_LUTS, bytes(&tones.tables.concat())),
        (TDL, bytes(&tdl10(tree.get("tdl10")?, cct, lux, gain, led)?)),
        (CS, bytes(&cs20(tree.get("cs20")?, lux, gain, contrast)?)),
        (GRA, grain),
        (ASF_REGS, bytes(&sharpening.regs)),
        (ASF_PARAMS, bytes(&sharpening.iq)),
        (ASF_LUT, table),
        (ANR_PARAMS, bytes(&noise.iq[..14])),
        (ANR_REGS, bytes(&noise.regs[0])),
        (TF_PARAMS, bytes(&time.iq[..86])),
        (TF_REGS, bytes(&time.regs[0])),
        (TF_REFINEMENT, bytes(&time.refinement)),
    ];
    if picture.passes > 1 {
        let smaller = [(ANR_DC_PARAMS, bytes(&noise.iq[14..])), (ANR_DC_REGS, bytes(&noise.regs[1..].concat()))];
        // Behind those for the full size, as the original has them.
        let at = controls.len() - 3;
        controls.splice(at..at, smaller);
    }
    Ok(controls)
}

/// Take off coloured edges, unless the tuning does not or the gain is too high for that.
pub(super) fn coloured_edges(tree: &Tree, gain: f64, controls: &mut Controls, stages: &mut u32) -> Result<()> {
    if let Some(edges) = tree.member("cac22") {
        match cac22(edges, gain)? {
            Some(values) => controls.push((CAC, bytes(&values))),
            None => *stages &= !EDGES,
        }
    }
    Ok(())
}

/// Turn the stage for grain off.
pub fn without_grain(controls: &mut Controls) {
    for (_, stages) in controls.iter_mut().filter(|(id, _)| *id == STAGES) {
        stages[1] &= !(GRAIN >> 8) as u8;
    }
}

/// A control that the tuning has as it is, in `N` numbers.
fn given<const N: usize>(tree: &Tree, name: &str) -> Result<Vec<u8>> {
    let numbers: [f64; N] = exactly(tree.get(name)?.numbers()?, "a fixed control has a wrong size")?;
    Ok(bytes(&numbers.map(|v| v as u32)))
}

pub(super) fn bytes(numbers: &[u32]) -> Vec<u8> {
    numbers.iter().flat_map(|n| n.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            ife::ife,
            motion::IDENTITY,
            recorded::{check, stock},
        },
        *,
    };

    #[test]
    fn grain_is_the_only_stage_that_goes() {
        let mut controls = vec![(GRA, vec![7; 4]), (STAGES, bytes(&[ALL_STAGES | GRAIN | EDGES]))];
        without_grain(&mut controls);
        assert_eq!(controls, [(GRA, vec![7; 4]), (STAGES, bytes(&[ALL_STAGES | EDGES]))]);
    }

    /// `PARFOCAL_TREES` is a directory with the `.tree` files of streams.
    #[test]
    #[ignore = "needs the manufacturer's tuning"]
    fn accepts_every_light() {
        let mut refused = std::collections::BTreeMap::new();
        for file in std::fs::read_dir(std::env::var_os("PARFOCAL_TREES").unwrap()).unwrap() {
            let path = file.unwrap().path();
            let tree = Tree::parse(&std::fs::read(&path).unwrap()).unwrap();
            for step in 0..60 * 4 * 2 * 2 {
                let gain = 1.1f64.powi(step % 60);
                let lux = f64::from(step / 60 % 4) * 150.0;
                let temperature_k = 2500.0 + 4000.0 * f64::from(step / 240 % 2);
                let contrast = 1.0 + f64::from(step / 480);
                let white_balance = [2.0, 1.0, 2.0];
                let light = Shot {
                    gain,
                    lux,
                    temperature_k,
                    contrast,
                    digital_gain: 1.0,
                    white_balance,
                    matrix: None,
                    tones: None,
                    led: 0.0,
                };
                let mut stream = Video::new(tree.clone(), (1920, 1088), PASSES, 30).unwrap();
                let settings = [
                    stream.controls(1, &light, None).map(drop),
                    ife(&tree, &light, false, (2000, 1128)).map(drop),
                    ife(&tree, &light, true, (2000, 1128)).map(drop),
                ];
                for (made, by) in settings.into_iter().zip(["ipe", "ife", "ife alone"]) {
                    if let Err(why) = made {
                        let seen = refused.entry((path.clone(), by, why.0)).or_insert((0, gain, lux, temperature_k));
                        seen.0 += 1;
                    }
                }
            }
        }
        assert!(refused.is_empty(), "{refused:#?}");
    }

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_original() {
        stock("video", || {
            let mut stream: Option<Video> = None;
            move |tree, input| {
                let [width, height, id, lux, temperature_k, gain, contrast, compared, confidence, no_past] =
                    input.try_into().unwrap();
                let white_balance = [1.0; 3];
                let shot = Shot {
                    gain,
                    lux,
                    temperature_k,
                    contrast,
                    digital_gain: 1.0,
                    white_balance,
                    matrix: None,
                    tones: None,
                    led: 0.0,
                };
                let stream = match &mut stream {
                    Some(stream) => stream,
                    none => none.insert(Video::new(tree.clone(), (width as u32, height as u32), PASSES, 30)?),
                };
                stream.frames += 1;
                stream.no_past = no_past as u32;
                // The recordings lack the motion. See the tool that made this test's data.
                let moved = Moved { confidence: confidence as u32, transform: IDENTITY };
                stream.moved(id as u32, &shot, &moved, compared == 1.0)
            }
        });
    }

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_recordings() {
        check("video", || {
            let mut stream: Option<Video> = None;
            move |tree, input| {
                let [width, height, id, lux, temperature_k, _, gain, _, _, _, _, _, safe, share, ref vectors @ ..] =
                    input[..]
                else {
                    panic!("short input")
                };
                // The contrast is the ratio of two sensitivities, and the gain that of the
                // exposure in between.
                let shot = Shot {
                    gain: safe,
                    lux,
                    temperature_k,
                    contrast: f64::from((input[10] / input[7]) as f32),
                    digital_gain: 1.0,
                    white_balance: [1.0; 3],
                    matrix: None,
                    tones: None,
                    led: 0.0,
                };
                assert!(gain > 0.0 && share > 0.0);
                if id == 1.0 {
                    stream = Some(Video::new(tree.clone(), (width as u32, height as u32), PASSES, 30)?);
                }
                let vectors: Vec<u8> = vectors.iter().flat_map(|v| (*v as i16).to_le_bytes()).collect();
                let vectors = Some(&vectors[..]).filter(|v| !v.is_empty());
                let controls = stream.as_mut().unwrap().controls(id as u32, &shot, vectors)?;
                let words = |data: &[u8]| -> Vec<u32> {
                    let padded: Vec<u8> = data.iter().copied().chain([0; 3]).collect();
                    padded.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect()
                };
                Ok(controls
                    .iter()
                    .flat_map(|(id, data)| [vec![*id, data.len() as u32], words(data)].concat())
                    .collect())
            }
        });
    }
}
