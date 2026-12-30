//! TF, the temporal noise filter: mixes a picture with earlier ones where nothing has moved.

use super::maths::{blend, region_pair, require};
use super::{Picture, Refused, Result, Tree};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TfKind {
    /// Each frame is mixed with the result of the one before.
    Video,
    /// First step of a photo from several frames: only looks for what moved.
    #[allow(dead_code, reason = "photos do not run through the second processor yet")]
    Prefilter,
    /// Later steps of such a photo: add one more frame.
    Temporal,
}

/// A frame of a stream, or a job of a photo merged from several frames.
#[derive(Debug, Clone, Copy)]
pub struct TfJob {
    pub kind: TfKind,
    pub photo: bool,
    /// Counts from 0 within the photo.
    pub frame: u32,
    /// How many frames the photo has.
    pub frames: u32,
    /// For which sizes the spatial noise filter runs. The firmware needs both for a size.
    pub anr: [bool; 4],
}

impl Default for TfJob {
    fn default() -> Self {
        Self { kind: TfKind::Video, photo: false, frame: 0, frames: 0, anr: [true; 4] }
    }
}

/// Sizes that the picture does not use are off.
pub struct Tf10 {
    /// For each size from 1/1 to 1/64.
    pub regs: [[u32; REGISTERS]; 4],
    /// The same settings as the firmware takes them, 86 words for each size.
    pub iq: [u32; 4 * WORDS],
    /// How the firmware refines the motion: nine words for each size from 1/4, then a 1.
    pub refinement: [u32; 28],
}

const REGISTERS: usize = 94;

/// `confidence` says how far the motion between the frames is known, up to 256.
#[allow(clippy::too_many_arguments)]
pub fn tf10(
    entry: &Tree,
    gain: f64,
    lux: f64,
    drc: f64,
    confidence: u32,
    has_reference: bool,
    picture: Picture,
    job: TfJob,
) -> Result<Tf10> {
    require((1..=4).contains(&picture.passes), "TF works on one to four sizes")?;
    require(job.kind != TfKind::Temporal || job.frames >= 2, "a merged photo needs two frames")?;
    let tuning = select(entry, gain, lux, drc)?;
    let enabled = word(entry.get("enable_raw")?)? != 0;
    let frame = Frame { picture, job, confidence, has_reference };

    let mut out = Tf10 { regs: [[0; REGISTERS]; 4], iq: [0; 4 * WORDS], refinement: [0; 28] };
    let mut on = [false; 4];
    for (level, values) in tuning.iter().enumerate().take(picture.passes) {
        let reserve = entry.get("reserve")?.item(level)?.get("fields")?;
        let settings = Settings::new(values, reserve, job.photo)?;
        let pass = Pass::new(&settings, &frame, level, enabled);
        out.regs[level] = pass.regs;
        on[level] = pass.words[ON] != 0 && job.anr[level];
        if level > 0 {
            let refinement = &mut out.refinement[9 * (level - 1)..9 * level];
            refinement.copy_from_slice(&pass.refinement.map(|v| v as u32));
            if !on[level] {
                refinement[0] = 0;
            }
        }
    }
    out.refinement[27] = 1;
    for ((iq, regs), on) in out.iq.chunks_exact_mut(WORDS).zip(&out.regs).zip(on) {
        iq.copy_from_slice(&firmware_words(regs));
        iq[ON] = u32::from(on);
    }
    Ok(out)
}

/// The numbers of the tuning for one size, in the order that `Settings::new` reads.
const VALUES: usize = 280;

/// Modes and counts among them. Halfway between two is no mode, so the nearer one counts.
const NEAREST: [std::ops::Range<usize>; 5] = [125..128, 244..248, 250..255, 257..258, 259..260];

/// The values of each of the four sizes, for the measured light.
fn select(entry: &Tree, gain: f64, lux: f64, drc: f64) -> Result<Vec<Vec<f64>>> {
    let regions = entry.get("regions")?.items();
    let (key, exposure) = match entry.get("aec_exp_control")? {
        Tree::Text(control) if control == "real_gain" => ("aec_gain", gain),
        Tree::Text(control) if control == "lux_index" => ("lux_index", lux),
        _ => return Err(Refused("TF is controlled by something unknown".into())),
    };
    only_light_differs(regions)?;

    let intervals = |key: &str| -> Result<Vec<Vec<f64>>> {
        regions.iter().map(|row| row.get("selection")?.get(key)?.numbers()).collect()
    };
    let (drcs, exposures) = (intervals("drc_gain")?, intervals(key)?);

    // The rows of one DRC range follow each other.
    let for_exposure = |first: usize, by_trigger: bool| {
        let count = drcs[first..].iter().take_while(|d| **d == drcs[first]).count();
        let pair = region_pair(&exposures[first..first + count], exposure)?;
        let (a, b) = (&regions[first + pair.a], &regions[first + pair.b]);
        if pair.a == pair.b {
            return load(a, by_trigger);
        }
        blend_all(&load(a, true)?, &load(b, true)?, pair.ratio)
    };
    let starts: Vec<usize> = (0..drcs.len()).filter(|&i| i == 0 || drcs[i] != drcs[i - 1]).collect();
    let pair = region_pair(&starts.iter().map(|&i| &drcs[i]).collect::<Vec<_>>(), drc)?;
    if pair.a == pair.b {
        return for_exposure(starts[pair.a], false);
    }
    blend_all(&for_exposure(starts[pair.a], true)?, &for_exposure(starts[pair.b], true)?, pair.ratio)
}

/// The tuning can also depend on the lens, the scale and the colour temperature. The known
/// ones do not, and this does not choose by them.
fn only_light_differs(regions: &[Tree]) -> Result<()> {
    let selection = |row: &Tree, keys: &[&str]| {
        let mut flat = Vec::new();
        for key in keys {
            flatten(row.get("selection")?.get(key)?, &mut flat)?;
        }
        Ok::<_, Refused>(flat)
    };
    let mut others = Vec::new();
    let mut lights = Vec::new();
    for row in regions {
        let keys = ["lens_position", "lens_zoom", "post_scale_ratio", "pre_scale_ratio", "hdr_triggers"];
        others.push(selection(row, &keys)?);
        let light = (selection(row, &["drc_gain", "lux_index", "aec_gain"])?, selection(row, &["cct"])?);
        // One of the tunings has the same region twice.
        let coloured = |(old, cct): &(Vec<f64>, Vec<f64>)| *old == light.0 && *cct != light.1;
        require(!lights.iter().any(coloured), "TF depends on the colour temperature")?;
        lights.push(light);
    }
    require(others.iter().all(|other| *other == others[0]), "TF depends on more than the light")
}

fn flatten(node: &Tree, out: &mut Vec<f64>) -> Result<()> {
    let items = node.items();
    if items.is_empty() {
        out.push(if *node == Tree::Nothing { 0.0 } else { node.number()? });
        return Ok(());
    }
    out.push(items.len() as f64);
    items.iter().try_for_each(|item| flatten(item, out))
}

/// The values of a row for each size. The original sorts them by their trigger only before it
/// mixes two rows. Otherwise it takes them as they come.
fn load(row: &Tree, by_trigger: bool) -> Result<Vec<Vec<f64>>> {
    let mut passes = Vec::new();
    for pass in row.get("passes")?.items() {
        let values = pass.get("values")?.numbers()?;
        require(values.len() == VALUES && values.iter().all(|v| v.is_finite()), "TF has damaged values")?;
        passes.push((pass.get("pass_trigger")?.number()?, values));
    }
    let mut sorted = passes.clone();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    require(sorted.iter().map(|pass| pass.0).eq([0.0, 1.0, 2.0, 3.0]), "TF needs one set of values for each size")?;
    Ok(if by_trigger { sorted } else { passes }.into_iter().map(|pass| pass.1).collect())
}

fn blend_all(a: &[Vec<f64>], b: &[Vec<f64>], ratio: f32) -> Result<Vec<Vec<f64>>> {
    require((0.0..=1.0).contains(&ratio), "TF cannot mix two regions")?;
    let mix = |(a, b): (&Vec<f64>, &Vec<f64>)| {
        let mut mixed = blend(a, b, ratio)?;
        if ratio < 1.0 {
            mixed[0] = a[0];
            // Not the same as ratio >= 0.5: the sum is rounded.
            let near = if ratio + 0.5 >= 1.0 { b } else { a };
            for range in NEAREST {
                mixed[range.clone()].copy_from_slice(&near[range]);
            }
        }
        Ok(mixed)
    };
    a.iter().zip(b).map(mix).collect()
}

fn word(node: &Tree) -> Result<i32> {
    Ok(node.number()? as i64 as i32)
}

/// Reads the values of one size one after another.
struct Reader<'a>(std::slice::Iter<'a, f32>);

impl Reader<'_> {
    fn next(&mut self) -> f32 {
        *self.0.next().expect("the settings read exactly VALUES")
    }

    fn one(&mut self) -> i32 {
        self.next().round() as i32
    }

    fn some<const N: usize>(&mut self) -> [i32; N] {
        std::array::from_fn(|_| self.one())
    }

    fn truncated(&mut self) -> i32 {
        self.next() as u32 as i32
    }
}

/// How much noise to expect, for one of Y, Cb and Cr.
struct Noise {
    by_luma: [i32; 17],
    by_chroma: [i32; 8],
    top: i32,
    bottom: i32,
}

/// When a difference counts as motion: four curves, each with a value for outside the frame.
struct Decision {
    curves: [[i32; 9]; 4],
    outside: [i32; 4],
}

/// The tuning for one size. Pairs are for luma and chroma, or for the two directions.
struct Settings {
    on: bool,
    noise: [Noise; 3],
    /// Highest and lowest share of the earlier picture, and the slope between them.
    a2: [[i32; 3]; 2],
    same_blending: i32,
    /// From motion to the shares A1 of luma and chroma, then A4.
    maps: [[i32; 9]; 4],
    dither: [i32; 3],
    corner_luts: [[i32; 16]; 2],
    corner_centre: [i32; 2],
    corner_size: [i32; 2],
    decisions: [Decision; 2],
    rank_filter: i32,
    low_pass: i32,
    /// How differences are added up.
    sad: [i32; 2],
    use_indications: i32,
    indications_decide: i32,
    morph: [i32; 2],
    /// On, columns, rows, threshold, dead zone, and a percentage that the original ignores.
    refinement: [i32; 6],
    outside_confidence: i32,
    dci: i32,
    /// Scale and offset of the first threshold, then of the second.
    a3: [[i32; 4]; 2],
    constant_blending: [i32; 2],
    first_frame_percentage: i32,
    /// Lowest strength in a photo, by channel, for high and low frequencies.
    photo_strengths: [[i32; 2]; 2],
    /// Low and high.
    photo_thresholds: [[i32; 2]; 2],
    reserve: Reserve,
}

/// Settings that the original does not vary with the light.
struct Reserve {
    photo_blender: bool,
    blending_mode: i32,
    no_ghosts: [i32; 2],
    corners: i32,
    uv_limits: [i32; 3],
    decide_by_denoised: [i32; 2],
    estimate_noise: [i32; 2],
    padding: i32,
    smear: i32,
    indications_factor: i32,
    invert_weights: i32,
}

impl Settings {
    fn new(values: &[f64], reserve: &Tree, photo: bool) -> Result<Self> {
        let values: Vec<f32> = values.iter().map(|v| *v as f32).collect();
        require(values.iter().all(|v| v.is_finite()), "TF has values that are too large")?;
        let reserve = Reserve::new(reserve, photo)?;
        let mut r = Reader(values.iter());
        // The order of the fields is the order of the values.
        let settings = Self {
            on: r.truncated() != 0,
            noise: std::array::from_fn(|_| Noise {
                by_luma: r.some(),
                by_chroma: r.some(),
                top: r.one(),
                bottom: r.one(),
            }),
            a2: std::array::from_fn(|_| r.some()),
            same_blending: r.one(),
            maps: std::array::from_fn(|_| r.some()),
            dither: r.some(),
            corner_luts: std::array::from_fn(|_| r.some()),
            corner_centre: r.some(),
            corner_size: r.some(),
            decisions: std::array::from_fn(|_| Decision {
                curves: std::array::from_fn(|_| r.some()),
                outside: r.some(),
            }),
            rank_filter: r.one(),
            low_pass: r.one(),
            sad: r.some(),
            use_indications: r.one(),
            indications_decide: r.one(),
            morph: r.some(),
            refinement: r.some(),
            outside_confidence: r.one(),
            dci: r.one(),
            a3: std::array::from_fn(|_| r.some()),
            constant_blending: r.some(),
            first_frame_percentage: r.truncated(),
            photo_strengths: {
                // The recovery time after a cut has no effect.
                r.next();
                std::array::from_fn(|_| r.some())
            },
            photo_thresholds: std::array::from_fn(|_| r.some()),
            reserve,
        };
        debug_assert!(r.0.next().is_none());
        Ok(settings)
    }
}

impl Reserve {
    fn new(fields: &Tree, photo: bool) -> Result<Self> {
        let get = |name: &str| word(fields.get(name)?);
        Ok(Self {
            photo_blender: photo && get("is_anr_strength_blender_mode")? != 0,
            blending_mode: get("blending_mode")?,
            no_ghosts: [get("disable_luma_ghost_detection")?, get("disable_chroma_ghost_detection")?],
            corners: get("enable_lnr")?,
            uv_limits: [
                get("noise_params_y_uv_limit")?,
                get("noise_params_cb_uv_limit")?,
                get("noise_params_cr_uv_limit")?,
            ],
            decide_by_denoised: [get("use_anr_for_decisions_y")?, get("use_anr_for_decisions_c")?],
            estimate_noise: [get("enable_noise_est_by_luma")?, get("enable_noise_est_by_chroma")?],
            padding: if get("padding_by_reflection_override")? != 0 { get("padding_by_reflection")? } else { 0 },
            smear: get("smear_inputs_for_decisions")?,
            indications_factor: get("indications_premultiply_factor")?,
            invert_weights: get("invert_temporal_blending_weights")?,
        })
    }
}

// Where the firmware has each setting among its words for one size. Settings for luma and
// chroma, or for the two directions, follow each other. "Indications" are marks of motion
// that a smaller size hands to the next larger one.
const WORDS: usize = 86;
pub(super) const ON: usize = 0;
const NO_REFERENCE: usize = 1;
const NO_INDICATIONS_OUT: usize = 2;
const NO_INDICATIONS_IN: usize = 3;
const NO_GHOSTS: usize = 4;
const SMEAR: usize = 6;
const DECIDE_BY_DENOISED: usize = 7;
const CORNERS: usize = 9;
const ESTIMATE_NOISE: usize = 10;
const PADDING: usize = 12;
const SAD: usize = 13;
const CORNER_SHIFT: usize = 15;
const DCI: usize = 17;
const INDICATIONS_DECIDE: usize = 18;
const RANK_FILTER: usize = 19;
const LOW_PASS: usize = 20;
const OUTSIDE_FROM: usize = 21;
const SAME_BLENDING: usize = 22;
const DECISION_SHIFT: usize = 23;
const OUTSIDE_CONFIDENCE: usize = 25;
const BLENDING_MODE: usize = 26;
const USE_INDICATIONS_FACTOR: usize = 27;
const INDICATIONS_FACTOR: usize = 28;
const INVERT_WEIGHTS: usize = 29;
const DITHER: usize = 30;
const DENOISED_AS_INPUT: usize = 33;
const INPUT_AS_REFERENCE: usize = 34;
const MORPH: usize = 35;
const CORNER_START: usize = 38;
const CORNER_SCALE: usize = 40;
const TRANSFORM_CONFIDENCE: usize = 43;
const MAPS: [usize; 4] = [44, 53, 62, 71];
const A2_MIN: usize = 80;
const A2_MAX: usize = 82;
const A2_SLOPE: usize = 84;

/// Where the registers have the same settings: word, register, shift, width.
const FIELDS: [(usize, usize, u32, u32); 44] = [
    (NO_REFERENCE, 0, 0, 1),
    (NO_INDICATIONS_OUT, 0, 1, 1),
    (NO_GHOSTS, 0, 3, 1),
    (NO_GHOSTS + 1, 0, 4, 1),
    (SMEAR, 0, 5, 1),
    (DECIDE_BY_DENOISED, 0, 6, 1),
    (DECIDE_BY_DENOISED + 1, 0, 7, 1),
    (CORNERS, 0, 8, 1),
    (ESTIMATE_NOISE, 0, 9, 1),
    (ESTIMATE_NOISE + 1, 0, 10, 1),
    (PADDING, 0, 11, 1),
    (SAD, 0, 12, 2),
    (SAD + 1, 0, 14, 1),
    (CORNER_SHIFT, 0, 15, 1),
    (CORNER_SHIFT + 1, 0, 16, 1),
    (DCI, 0, 17, 1),
    (INDICATIONS_DECIDE, 0, 18, 1),
    (RANK_FILTER, 0, 19, 1),
    (LOW_PASS, 0, 20, 1),
    (OUTSIDE_FROM, 0, 21, 1),
    (SAME_BLENDING, 0, 22, 1),
    (DECISION_SHIFT, 0, 23, 2),
    (DECISION_SHIFT + 1, 0, 25, 2),
    (OUTSIDE_CONFIDENCE, 0, 27, 4),
    (INDICATIONS_FACTOR, 1, 2, 5),
    (INVERT_WEIGHTS, 1, 7, 1),
    (BLENDING_MODE, 1, 8, 3),
    (DITHER, 1, 11, 1),
    (DITHER + 1, 1, 12, 1),
    (DITHER + 2, 1, 13, 1),
    (DENOISED_AS_INPUT, 1, 16, 1),
    (INPUT_AS_REFERENCE, 1, 17, 1),
    (MORPH, 2, 1, 2),
    (MORPH + 1, 3, 1, 2),
    (CORNER_START, 6, 0, 21),
    (CORNER_START + 1, 15, 0, 21),
    (CORNER_SCALE, 16, 0, 16),
    (CORNER_SCALE + 1, 16, 16, 16),
    (A2_MIN, 82, 0, 8),
    (A2_MAX, 82, 8, 8),
    (A2_MIN + 1, 82, 16, 8),
    (A2_MAX + 1, 82, 24, 8),
    (A2_SLOPE, 83, 0, 8),
    (A2_SLOPE + 1, 83, 8, 8),
];

fn insert(word: u32, value: i32, shift: u32, width: u32) -> u32 {
    let mask = ((1 << width) - 1) << shift;
    (word & !mask) | (((value as u32) << shift) & mask)
}

/// Fields of a value, its shift and its width.
fn pack<const N: usize>(fields: [(i32, u32, u32); N]) -> u32 {
    fields.into_iter().fold(0, |word, (value, shift, width)| insert(word, value, shift, width))
}

/// The original reads the firmware's words back from the registers.
fn firmware_words(regs: &[u32; REGISTERS]) -> [u32; WORDS] {
    let mut words = [0; WORDS];
    for (word, reg, shift, width) in FIELDS {
        words[word] = (regs[reg] >> shift) & ((1 << width) - 1);
    }
    words[NO_INDICATIONS_IN] = 1 - ((regs[0] >> 2) & 1);
    words[USE_INDICATIONS_FACTOR] = u32::from(words[INDICATIONS_FACTOR] != 16);
    for start in &mut words[CORNER_START..CORNER_START + 2] {
        *start = ((*start << 11) as i32 >> 11) as u32;
    }
    for (i, reg) in regs[84..93].iter().enumerate() {
        for (map, share) in MAPS.into_iter().zip(reg.to_le_bytes()) {
            words[map + i] = share.into();
        }
    }
    words[TRANSFORM_CONFIDENCE] = 256;
    words
}

/// What the original starts from. Most of it shows only when a size is switched off late.
fn default_registers() -> [u32; REGISTERS] {
    const DECISION: [u32; 10] = [
        0x08000000, 0x08018002, 0x08038004, 0x08058006, 0x08078008, 0x0809800a, 0x080b800c, 0x080d800e, 0x080f8010,
        0x02020001,
    ];
    let mut regs = [0; REGISTERS];
    regs[..4].copy_from_slice(&[0x40184600, 0x40, 3, 5]);
    regs[9] = 0x20341;
    regs[10] = 0xf0;
    regs[12] = 0x81001;
    regs[18] = 0x1010001;
    regs[19..36].fill(0x0781e064);
    regs[48..51].copy_from_slice(&[0x7ffffff, 0x0781e064, 0x0781e064]);
    regs[51..59].fill(0x80808080);
    regs[59..69].copy_from_slice(&DECISION);
    regs[69..79].copy_from_slice(&DECISION);
    regs[79] = 0x1c71ef;
    regs[82..84].copy_from_slice(&[0xfab4fa19, 0x2472]);
    for (reg, share) in regs[84..93].iter_mut().zip([0, 0x18, 0x31, 0x49, 0x62, 0x7b, 0x93, 0xac, 0xc5]) {
        *reg = share * 0x01010101;
    }
    regs[93] = 0x8080;
    regs
}

struct Frame {
    picture: Picture,
    job: TfJob,
    confidence: u32,
    has_reference: bool,
}

/// The program for one size while it is worked out.
struct Pass {
    words: [i32; WORDS],
    regs: [u32; REGISTERS],
    /// On, threshold, dead zone, then start, count and size of the blocks across and down.
    refinement: [i32; 9],
}

impl Pass {
    fn new(settings: &Settings, frame: &Frame, level: usize, enabled: bool) -> Self {
        let mut pass = Self { words: [0; WORDS], regs: [0; REGISTERS], refinement: [0; 9] };
        let mut on = enabled && settings.on;
        if on {
            pass.regs = default_registers();
            if frame.job.kind == TfKind::Video && level == 0 && settings.reserve.photo_blender {
                on = pass.fill_photo_blender(settings);
            } else {
                pass.fill(settings);
            }
        }
        pass.words[ON] = on.into();
        if on {
            pass.adapt(settings, frame);
            pass.resolve(settings, frame, level);
            pass.write_registers(frame);
        } else {
            pass.regs[0] = insert(pass.regs[0], 1, 1, 1);
        }
        pass
    }

    fn fill(&mut self, s: &Settings) {
        let w = &mut self.words;
        w[BLENDING_MODE] = s.reserve.blending_mode;
        w[INDICATIONS_FACTOR] = s.reserve.indications_factor;
        w[INVERT_WEIGHTS] = s.reserve.invert_weights;
        w[SMEAR] = s.reserve.smear;
        w[NO_INDICATIONS_IN] = i32::from(s.use_indications == 0);
        w[INDICATIONS_DECIDE] = s.indications_decide;
        w[DCI] = s.dci;
        w[RANK_FILTER] = s.rank_filter;
        w[LOW_PASS] = s.low_pass;
        w[SAME_BLENDING] = s.same_blending;
        w[OUTSIDE_CONFIDENCE] = s.outside_confidence;
        w[DITHER..DITHER + 3].copy_from_slice(&s.dither);
        for k in 0..2 {
            w[NO_GHOSTS + k] = s.reserve.no_ghosts[k];
            w[DECIDE_BY_DENOISED + k] = s.reserve.decide_by_denoised[k];
            w[ESTIMATE_NOISE + k] = s.reserve.estimate_noise[k];
            w[SAD + k] = s.sad[k];
            w[MORPH + k] = match s.morph[k] {
                0 => 0,
                1 => 1,
                _ => 2,
            };
            [w[A2_MAX + k], w[A2_MIN + k], w[A2_SLOPE + k]] = s.a2[k];
        }
        for (at, map) in MAPS.into_iter().zip(&s.maps) {
            w[at..at + 9].copy_from_slice(map);
        }
        let [on, _, _, threshold, dead_zone, _] = s.refinement;
        self.refinement[..3].copy_from_slice(&[on, threshold, dead_zone]);

        let r = &mut self.regs;
        let [y, cb, cr] = &s.noise;
        let channels = |y, cb, cr| pack([(y, 0, 12), (cb, 12, 10), (cr, 22, 10)]);
        for i in 0..17 {
            r[19 + i] = channels(y.by_luma[i], cb.by_luma[i], cr.by_luma[i]);
        }
        let by_chroma = s.noise.iter().flat_map(|noise| noise.by_chroma.chunks_exact(2));
        for (reg, two) in r[36..48].iter_mut().zip(by_chroma) {
            *reg = pack([(two[0], 0, 11), (two[1], 11, 11)]);
        }
        let limits = s.reserve.uv_limits;
        r[48] = pack([(limits[0], 0, 9), (limits[1], 9, 9), (limits[2], 18, 9)]);
        r[49] = channels(y.top, cb.top, cr.top);
        r[50] = channels(y.bottom, cb.bottom, cr.bottom);
        let [[scale1_y, offset1_y, scale2_y, offset2_y], [scale1_c, offset1_c, scale2_c, offset2_c]] = s.a3;
        r[79] = pack([(scale1_y, 0, 5), (scale1_c, 5, 5), (scale2_y, 10, 6), (scale2_c, 16, 6)]);
        r[80] = pack([(offset1_y, 0, 10), (offset1_c, 10, 10)]);
        r[81] = pack([(offset2_y, 0, 12), (offset2_c, 12, 12)]);
        r[93] = pack([(s.constant_blending[0], 0, 8), (s.constant_blending[1], 8, 8)]);
        for (k, decision) in s.decisions.iter().enumerate() {
            let (regs, shift) = decision_registers(decision);
            r[59 + 10 * k..69 + 10 * k].copy_from_slice(&regs);
            self.words[DECISION_SHIFT + k] = shift as i32;
        }
    }

    /// In the largest size of a photo, TF mixes the picture with its own denoised copy. False:
    /// that would change nothing.
    fn fill_photo_blender(&mut self, s: &Settings) -> bool {
        let [[luma_high, luma_low], [chroma_high, chroma_low]] = s.photo_strengths;
        let strengths = [luma_high, chroma_high, luma_low, chroma_low];
        if strengths == [256; 4] {
            return false;
        }
        let w = &mut self.words;
        w[SAD] = 3;
        w[NO_INDICATIONS_IN] = 1;
        w[ESTIMATE_NOISE] = 1;
        w[INPUT_AS_REFERENCE] = 1;
        w[DENOISED_AS_INPUT] = 1;
        for (k, [low, high]) in s.photo_thresholds.into_iter().enumerate() {
            w[DECIDE_BY_DENOISED + k] = 1;
            w[DECISION_SHIFT + k] = 3;
            let doubled = |v: i32| ((v as u32) << 1) & 0x7fffe;
            self.regs[59 + 10 * k..68 + 10 * k].fill((doubled(low).min(1023) << 5) | (doubled(high).min(2047) << 21));
        }
        for (map, strength) in MAPS.into_iter().zip(strengths) {
            for k in 1..9 {
                let share = 256u32.wrapping_sub(strength as u32).wrapping_mul(32 * k as u32).wrapping_add(128);
                w[map + k] = (share >> 8).min(255) as i32;
            }
        }
        true
    }

    /// What the job changes.
    fn adapt(&mut self, s: &Settings, frame: &Frame) {
        let w = &mut self.words;
        let job = frame.job;
        match job.kind {
            TfKind::Prefilter => {
                for k in 0..2 {
                    w[A2_SLOPE + k] = 0;
                    w[A2_MIN + k] = 0;
                    w[NO_GHOSTS + k] = 1;
                }
                for word in [DCI, INDICATIONS_DECIDE, RANK_FILTER, LOW_PASS] {
                    w[word] = 0;
                }
                w[INPUT_AS_REFERENCE] = 1;
                w[DENOISED_AS_INPUT] = 1;
                w[BLENDING_MODE] = 4;
                w[SAD] = 3;
            }
            TfKind::Temporal => {
                // Each of the frames so far has the same weight.
                for map in MAPS {
                    for k in 0..9 {
                        w[map + k] = (2048 * k as u64 / (63 * (u64::from(job.frame) + 1))) as i32;
                    }
                }
                let weight = 256i32.wrapping_sub(divide((job.frame << 9) as i32, (job.frames - 1) as i32)).max(0);
                for k in 0..2 {
                    w[A2_SLOPE + k] = 0;
                    w[A2_MIN + k] = 0;
                    w[A2_MAX + k] = w[A2_MAX + k].wrapping_mul(weight).wrapping_add(128) / 256;
                }
                w[INVERT_WEIGHTS] = 1;
            }
            // Nothing to mix with yet, so the spatial filter alone gets a fixed share.
            TfKind::Video if !frame.has_reference => {
                for k in 0..2 {
                    let (low, high) = (w[A2_MIN + k], w[A2_MAX + k]);
                    let part = high.wrapping_sub(low).wrapping_mul(s.first_frame_percentage) / 100;
                    let share = low.wrapping_add(part).clamp(0, 255);
                    w[A2_MIN + k] = share;
                    w[A2_MAX + k] = share;
                }
            }
            TfKind::Video => {}
        }
    }

    /// Settings that depend on each other.
    fn resolve(&mut self, s: &Settings, frame: &Frame, level: usize) {
        let w = &mut self.words;
        let no_reference = !frame.has_reference && w[INPUT_AS_REFERENCE] == 0;
        w[NO_REFERENCE] = no_reference.into();
        w[OUTSIDE_FROM] = (frame.job.kind == TfKind::Temporal || w[INPUT_AS_REFERENCE] != 0 || no_reference).into();
        if level + 1 == frame.picture.passes || no_reference {
            w[NO_INDICATIONS_IN] = 1;
        }
        w[NO_INDICATIONS_OUT] = i32::from(level == 0);
        if w[MAPS[0]..MAPS[2]] == w[MAPS[2]..MAPS[2] + 18] && w[DCI] == 0 {
            w[SAME_BLENDING] = 1;
        }
        if w[NO_INDICATIONS_IN] != 0 {
            w[INDICATIONS_DECIDE] = 0;
        }
        if w[BLENDING_MODE] == 0 {
            w[SMEAR] = 0;
        }
        if no_reference && matches!(w[BLENDING_MODE], 3 | 4) {
            w[BLENDING_MODE] = 1;
        }
        for k in 0..2 {
            if no_reference || w[NO_GHOSTS + k] != 0 {
                w[ESTIMATE_NOISE + k] = 0;
            }
        }
        w[PADDING] = s.reserve.padding;

        self.place_refinement_blocks(s, frame.picture, level);
        if no_reference {
            self.refinement[0] = 0;
        }
        if s.reserve.corners != 0 && !s.reserve.photo_blender {
            self.fill_corners(s, frame.picture, level);
        }
        if frame.confidence != 256 && level == 0 {
            self.trust(frame.confidence as i32);
        }
    }

    /// The less the motion is known, the less of the earlier picture is used.
    fn trust(&mut self, confidence: i32) {
        let scale = |v: i32| v.wrapping_mul(confidence).wrapping_add(128) >> 8;
        let mix = |from: i32, to: i32| from.wrapping_add(scale(to.wrapping_sub(from)));
        let w = &mut self.words;
        for map in MAPS {
            let first = w[map];
            for share in &mut w[map..map + 9] {
                *share = mix(first, *share);
            }
        }
        for k in 0..2 {
            w[A2_SLOPE + k] = scale(w[A2_SLOPE + k]);
            w[A2_MIN + k] = mix(w[A2_MAX + k], w[A2_MIN + k]);
        }
    }

    /// Where the motion is refined: a grid of blocks in the middle of the picture. The largest
    /// size has none.
    fn place_refinement_blocks(&mut self, s: &Settings, picture: Picture, level: usize) {
        const MOST_COLUMNS: [i32; 4] = [0, 10, 4, 2];
        const MOST_ROWS: [i32; 4] = [0, 8, 4, 2];
        if self.refinement[0] == 0 {
            return;
        }
        let (width, height) = (size_at(picture.width, level), size_at(picture.height, level));
        let columns = MOST_COLUMNS[level].min((width - 2) / 59);
        let rows = MOST_ROWS[level].min((height - 4) / 32);
        if columns == 0 || rows == 0 {
            self.refinement[0] = 0;
            return;
        }
        let columns = columns.min(s.refinement[1]);
        let mut rows = rows.min(s.refinement[2]);
        if columns == 2 {
            rows = rows.min(4);
        }
        let block_width = divide(width - 2, columns).min(334);
        let block_height = (divide(height - 4, rows) / 2 * 2).min(510);
        let left = width.wrapping_sub(block_width.wrapping_mul(columns)) / 2;
        let top = height.wrapping_sub(block_height.wrapping_mul(rows)) / 4 * 2;
        self.refinement[3..].copy_from_slice(&[left, columns, block_width, top, rows, block_height]);
    }

    /// Lens shading correction amplifies the noise in the corners, so filter more there.
    fn fill_corners(&mut self, s: &Settings, picture: Picture, level: usize) {
        let w = &mut self.words;
        w[CORNERS] = s.reserve.corners;
        if s.reserve.corners == 1 {
            for (k, size) in [picture.width, picture.height].into_iter().enumerate() {
                let size = size_at(size, level) as u32;
                let span = (s.corner_size[k] as u32).wrapping_mul(size);
                let scale = (0xf0000 + (span >> 15)).checked_div(span >> 14).unwrap_or(0);
                let centre = (s.corner_centre[k] as u32).wrapping_mul(size) >> 14;
                w[CORNER_START + k] = centre.wrapping_neg().wrapping_mul(scale) as i32;
                w[CORNER_SCALE + k] = scale as i32;
            }
        }
        for (k, lut) in s.corner_luts.iter().enumerate() {
            let shift = u32::from(lut.iter().any(|v| *v as u32 > 255));
            w[CORNER_SHIFT + k] = shift as i32;
            for (reg, four) in self.regs[51 + 4 * k..].iter_mut().zip(lut.chunks_exact(4)) {
                let byte = |i: usize| ((four[i] as u32).wrapping_add(shift) >> shift).min(255) as u8;
                *reg = u32::from_le_bytes(std::array::from_fn(byte));
            }
        }
    }

    fn write_registers(&mut self, frame: &Frame) {
        let (w, r) = (&self.words, &mut self.regs);
        for (word, reg, shift, width) in FIELDS {
            r[reg] = insert(r[reg], w[word], shift, width);
        }
        r[0] = insert(r[0], i32::from(w[NO_INDICATIONS_IN] == 0), 2, 1);
        let no_ghosts = w[NO_GHOSTS] != 0 && w[NO_GHOSTS + 1] != 0;
        r[1] = insert(r[1], if no_ghosts { 1 } else { 2 }, 14, 2);
        for k in 0..2 {
            r[2 + k] = insert(r[2 + k], i32::from(w[MORPH + k] != 0), 0, 1);
        }
        // The seed for the dither.
        r[9] = pack([(1, 0, 1), (frame.job.frame as i32, 1, 29)]);
        for i in 0..9 {
            r[84 + i] = u32::from_le_bytes(MAPS.map(|map| w[map + i] as u8));
        }
        let [on, threshold, dead_zone, left, columns, width, top, rows, height] = self.refinement;
        if on != 0 {
            r[10] = pack([(on, 0, 1), (threshold, 2, 6), (dead_zone, 11, 2)]);
            r[12] = pack([(left, 0, 10), (columns, 10, 3), (width, 13, 10)]);
            r[18] = pack([(top, 0, 14), (rows, 14, 5), (height, 19, 9)]);
        } else {
            r[10] = 0;
            r[12] = 0x78400;
            r[18] = 0x1004000;
        }
    }
}

/// Two of the curves can be too large for their fields. They share a shift.
fn decision_registers(decision: &Decision) -> ([u32; 10], u32) {
    let curve = |n: usize| -> [u32; 10] {
        std::array::from_fn(|i| *decision.curves[n].get(i).unwrap_or(&decision.outside[n]) as u32)
    };
    let [first, second, third, fourth] = std::array::from_fn(curve);
    let excess = |curve: &[u32; 10], width: u32| {
        let bits = curve.iter().map(|v| u32::BITS - v.leading_zeros()).max().unwrap_or(0);
        bits.saturating_sub(width)
    };
    let shift = excess(&second, 10).max(excess(&fourth, 11));
    let shifted = |v: u32, width: u32| (v.wrapping_add(1 << shift >> 1) >> shift).min((1 << width) - 1) as i32;
    let reg = |i: usize| {
        pack([
            (first[i] as i32, 0, 5),
            (shifted(second[i], 10), 5, 10),
            (third[i] as i32, 15, 6),
            (shifted(fourth[i], 11), 21, 11),
        ])
    };
    (std::array::from_fn(reg), shift)
}

/// A width or height at 1/1, 1/4, 1/16 or 1/64, rounded up to an even number.
fn size_at(size: u32, level: usize) -> i32 {
    let size = size as f32 / (1u32 << (2 * level)) as f32;
    ((size * 0.5).ceil() * 2.0) as i32
}

/// As the original's processor divides: by zero gives zero.
fn divide(a: i32, b: i32) -> i32 {
    if b == 0 {
        0
    } else {
        a.wrapping_div(b)
    }
}

#[cfg(test)]
mod tests {
    use super::super::recorded;
    use super::*;

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_recordings() {
        recorded::check("tf", || {
            |tree, input| {
                let kind = [TfKind::Video, TfKind::Prefilter, TfKind::Temporal][input[8] as usize];
                let job = TfJob {
                    kind,
                    photo: input[9] != 0.0,
                    frame: input[10] as u32,
                    frames: input[11] as u32,
                    anr: std::array::from_fn(|i| input[12 + i] != 0.0),
                };
                let (confidence, has_reference) = (input[6] as u32, input[7] != 0.0);
                let picture = recorded::picture(&input[3..]);
                let entry = tree.get("tf10")?;
                let tf = tf10(entry, input[0], input[1], input[2], confidence, has_reference, picture, job)?;
                Ok([&tf.regs.concat()[..], &tf.iq, &tf.refinement].concat())
            }
        });
    }

    #[test]
    fn large_decision_curves_share_a_shift() {
        let mut decision = Decision { curves: [[1; 9]; 4], outside: [2; 4] };
        assert_eq!(decision_registers(&decision), {
            let word = |v: u32| v | (v << 5) | (v << 15) | (v << 21);
            let mut regs = [word(1); 10];
            regs[9] = word(2);
            (regs, 0)
        });
        decision.outside[3] = 4095;
        let (regs, shift) = decision_registers(&decision);
        assert_eq!((shift, regs[0], regs[9] >> 21), (1, 1 | (1 << 5) | (1 << 15) | (1 << 21), 2047));
    }

    #[test]
    fn registers_and_firmware_words_agree() {
        let mut regs = [0; REGISTERS];
        regs[6] = 0x1f_ffff;
        regs[84] = 0x04030201;
        let words = firmware_words(&regs);
        assert_eq!(MAPS.map(|map| words[map]), [1, 2, 3, 4]);
        assert_eq!((words[CORNER_START], words[NO_INDICATIONS_IN]), (u32::MAX, 1));
        assert_eq!((size_at(1080, 1), size_at(1080, 3)), (270, 18));
    }
}
