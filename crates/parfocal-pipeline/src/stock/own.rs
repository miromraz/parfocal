//! parfocal's own settings for the processors, for phones without the manufacturer's tuning. They follow from
//! the measured noise of the sensor and a few strengths, in the same form as that tuning.

use super::{
    anr::tuning as anr,
    bps::{COLUMNS, MESH, ROWS},
    Tree::{self, List, Members, Number, Text},
};
use parfocal_3a::{AllPixels, LensShading, Processor, Strength, Tones, Tuning};

const PASSES: usize = 4;
/// Colours, noise, tones, sharpness: the stages that the processor insists on.
const STAGES: f64 = 0xf3 as f64;

/// What we know about a sensor and its lens.
pub struct Own<'a> {
    processor: Processor,
    /// In codes of ten bits.
    black: f64,
    shading: Option<&'a LensShading>,
    tones: Option<Tones>,
    /// How much the colour matrix strengthens the noise of brightness and of colours.
    matrix: [f64; 2],
}

impl<'a> Own<'a> {
    pub fn of(tuning: &'a Tuning) -> Option<Self> {
        let black = tuning.black_level?[0].into();
        let matrix = tuning.matrix().map_or([1.0; 2], |rows| stronger(rows.map(|row| row.map(f64::from))));
        Some(Self { processor: tuning.processor?, black, shading: tuning.shading(), tones: tuning.tones, matrix })
    }

    /// From light to the finished picture, both from 0 to 1.
    fn shown(&self, light: f64) -> f64 {
        srgb(self.tones.map_or(light, |tones| tones.apply(light)))
    }

    /// The opposite of `shown`.
    fn light(&self, shown: f64) -> f64 {
        let light = if shown <= 0.040_45 { shown / 12.92 } else { ((shown + 0.055) / 1.055).powf(2.4) };
        self.tones.map_or(light, |tones| tones.light(light))
    }

    /// The standard deviation of one raw pixel in the finished picture, for a brightness from 0 to 255 there.
    fn noise(&self, gain: f64, level: f64) -> f64 {
        const WHITE: f64 = 959.0;
        let Processor { read, shot, .. } = self.processor;
        let light = self.light(level / 255.0);
        let noise = ((read[0] + read[1] * gain).powi(2) + shot * gain * WHITE * light).sqrt() / WHITE;
        // BPS cuts off what is below black.
        255.0 * (self.shown((light + noise).min(1.0)) - self.shown((light - noise).max(0.0))) / 2.0
    }

    /// The correction of the lens shading makes noise stronger like the gain of the sensor. This is the gain that
    /// counts at the square root of `square` between the centre and the corners.
    fn gain_at(&self, gain: f64, square: f32) -> f64 {
        let at = 0.5 + square.sqrt() / 2.0;
        gain * self.shading.map_or(1.0, |shading| f64::from(shading.at(1, at, at)))
    }
}

/// For equal noise in all three colours of the sensor.
fn stronger(matrix: [[f64; 3]; 3]) -> [f64; 2] {
    // BT.601.
    const Y: [f64; 3] = [0.299, 0.587, 0.114];
    const U: [f64; 3] = [-0.169, -0.331, 0.5];
    const V: [f64; 3] = [0.5, -0.419, -0.081];
    let square = |row: [f64; 3]| row.iter().map(|v| v * v).sum::<f64>();
    let through = |row: [f64; 3]| std::array::from_fn(|i| (0..3).map(|j| row[j] * matrix[j][i]).sum());
    [
        (square(through(Y)) / square(Y)).sqrt(),
        ((square(through(U)) + square(through(V))) / (square(U) + square(V))).sqrt(),
    ]
}

pub fn srgb(light: f64) -> f64 {
    if light <= 0.003_130_8 {
        12.92 * light
    } else {
        1.055 * light.powf(1.0 / 2.4) - 0.055
    }
}

/// The noise of a finished picture against that of one raw pixel with the same brightness.
struct Shares {
    luma: f64,
    chroma: f64,
    /// For each step to a quarter of the width.
    smaller: f64,
    /// How much of the next smaller size replaces the colours, in 1/128, for the largest size, the next and the rest.
    /// With noise of less than `MIXED` levels in the colours it is less in proportion.
    smaller_chroma: [f64; 3],
    /// Of the Gaussian mean that the sharpening compares with, in pixels.
    width: f64,
    /// Of the noise before the filters, as a share in the difference from that mean. So much is not sharpened. In
    /// recorded pictures more costs detail and hardly removes noise. Without any, twice the noise is left.
    left: f64,
}

/// For IFE's pictures of this width from a sensor with so many columns. White noise through a bilinear demosaic and a
/// mean over the area, within 2 % for 1.1 to 3.2 times smaller pictures. Binning in the sensor leaves as much.
/// Recordings of 1920 columns have up to a fifth more.
fn live_shares(columns: u32, width: u32) -> Shares {
    let times = f64::from(columns) / f64::from(width);
    let luma = 1.048 / (1.17 * times * times + 5.0).sqrt();
    Shares { luma, chroma: 0.75 * luma, smaller: 0.3, smaller_chroma: [0.0; 3], width: 1.0, left: 0.087 }
}

/// Measured behind BPS on a computed grey picture with the noise of the Galaxy A52's main camera.
const PHOTO: Shares =
    Shares { luma: 0.67, chroma: 0.53, smaller: 0.25, smaller_chroma: [112.0, 64.0, 0.0], width: 2.0, left: 0.15 };

/// The same without joining pixels of one colour. What the sensor does to get a normal mosaic makes the noise coarser.
/// Sharpening as broad as in [`PHOTO`] brought no more contrast here, and less in common with the scene.
const ALL_PIXELS: Shares =
    Shares { luma: 0.6, chroma: 0.53, smaller: 0.35, smaller_chroma: [112.0; 3], width: 1.0, left: 0.087 };

/// The noise of this gain and its doubles is calculated, the rest lies between.
const GAINS: [f64; 8] = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0];
const ANY_CONTRAST: [f64; 2] = [1.0, 1000.0];
const ANY_LUX: [f64; 2] = [0.0, 999.0];
const ANY_TEMPERATURE: [f64; 2] = [1.0, 20000.0];

/// What both processors leave as it is. Who calls this has applied the colours and the tones before.
fn unchanged(ltm_gamma: Tree, photo: bool) -> [(&'static str, Tree); 9] {
    [
        ("stages", Number(STAGES)),
        ("ltm13", no_local_tones(photo)),
        ("ltm_gamma", ltm_gamma),
        ("cst", list(CST_AS_IT_IS)),
        ("cv", fill(0.0, 14)),
        (
            "gamma15",
            by_light([("channels", List(vec![members([("channel", text("all")), ("table_257", ramp(257, 1024.0))])]))]),
        ),
        ("cs20", no_colour_limit()),
        ("tdl10", no_colour_table()),
        ("gra", fill(0.0, 102)),
    ]
}

/// For the viewfinder and videos of a sensor with so many columns. IFE has already applied the colours and the tones.
pub fn live(own: &Own, columns: u32, width: u32) -> Tree {
    live_with(own, &live_shares(columns, width), own.processor.live)
}

/// For 4K, which the image processor enlarges if the sensor has fewer columns.
pub fn uhd(own: &Own, columns: u32) -> Tree {
    /// For luma and chroma. With these, as much noise is left as in Android's pictures of the Galaxy A52.
    const STRONGER: [f64; 2] = [4.0, 2.0];
    let Strength { luma, chroma, sharpness } = own.processor.live;
    let strength = Strength { luma: STRONGER[0] * luma, chroma: STRONGER[1] * chroma, sharpness };
    live_with(own, &live_shares(columns, columns.min(3840)), strength)
}

fn live_with(own: &Own, shares: &Shares, strength: Strength) -> Tree {
    let mut all = unchanged(ramp(65, 1024.0), false).map(|(name, node)| (name.into(), node)).to_vec();
    all.extend([
        ("anr10".into(), noise_filter(own, shares, strength)),
        ("tf10".into(), over_time(own, shares, false)),
        ("asf30".into(), sharpening(own, shares, strength.sharpness)),
    ]);
    Members(all)
}

/// For a photo from a raw frame of this size: BPS applies the colours and the tones, IPE filters and sharpens.
pub fn photo(own: &Own, size: (u32, u32)) -> Tree {
    photo_with(own, &PHOTO, size)
}

fn photo_with(own: &Own, shares: &Shares, size: (u32, u32)) -> Tree {
    let rows = |name: &str, values: Tree| List(vec![members([(name, list([0.0, 999.0])), ("v", values)])]);
    let mut still = unchanged(rows("lux", ramp(65, 1024.0)), true).map(|(name, node)| (name.into(), node)).to_vec();
    still.retain(|(name, _): &(String, Tree)| name != "gra");
    still.extend([
        ("anr10".into(), noise_filter(own, shares, own.processor.photo)),
        ("tf10".into(), over_time(own, shares, true)),
        ("asf30".into(), sharpening(own, shares, own.processor.photo.sharpness)),
        (
            "gra".into(),
            members([
                ("regions", List(vec![members([("gain", list(ANY_CONTRAST)), ("v", fill(0.0, 97))])])),
                ("dither", fill(0.0, 2)),
                ("seeds", fill(1.0, 2)),
            ]),
        ),
    ]);
    members([("still", Members(still)), ("bps", developer(own, size))])
}

/// `below_gain` is for `developer::enough_light`.
pub fn all_pixels(own: Own, size: (u32, u32)) -> Option<Tree> {
    let AllPixels { read, shot, photo, below_gain } = own.processor.all_pixels?;
    let own = Own { processor: Processor { read, shot, photo, ..own.processor }, ..own };
    let Members(mut all) = photo_with(&own, &ALL_PIXELS, size) else { unreachable!() };
    all.push(("below_gain".into(), Number(below_gain)));
    Some(Members(all))
}

/// The raw processor: black level, lens shading, colours and tones, everything else unchanged.
fn developer(own: &Own, (width, height): (u32, u32)) -> Tree {
    const FULL: f64 = 16383.0;
    let within = |key: &str, last: f64, node: Tree| List(vec![members([(key, list([1.0, last])), ("v", node)])]);
    let by_gain = |node| within("gain", 1000.0, node);
    let by_lux = |node| List(vec![members([("lux", list(ANY_LUX)), ("v", node)])]);
    let by_cct = |node| within("cct", 20000.0, node);
    let by_contrast = |node| within("drc", 1000.0, by_gain(node));
    let bytes = |fields: &[i16]| list(fields.iter().flat_map(|v| v.to_le_bytes()).map(f64::from));

    let knees: Vec<f64> = (0..8).map(|i| 2048.0 * f64::from(i)).collect();
    let line = [&knees[..], &[0.0], &knees].concat().repeat(4);
    let tones = [vec![0.0; 15], vec![4096.0; 65], vec![1.0], vec![0.0; 9]].concat();
    let shown = (0..65).map(|i| 1024.0 * own.shown(f64::from(i) / 64.0));
    // For R, Gr, Gb and B.
    let shading = (0..4 * MESH).map(|i| {
        let (x, y) = (i % MESH % COLUMNS, i % MESH / COLUMNS);
        let (x, y) = (x as f32 / (COLUMNS - 1) as f32, y as f32 / (ROWS - 1) as f32);
        own.shading.map_or(1.0, |shading| shading.at(i / MESH, x, y).into())
    });
    let mut raw_noise = vec![0.0; 215];
    for i in 0..6 {
        raw_noise[75 + 3 * i] = 1.0;
    }
    (0..5).for_each(|i| raw_noise[101 + i] = i as f64 / 4.0);
    for range in [106..126, 160..161, 211..215] {
        raw_noise[range].fill(1.0);
    }
    let mut colour_noise = vec![0.0; 31];
    colour_noise[21] = 1.0;
    colour_noise[24..].fill(1.0);
    // This filter keeps the gain / 64 times the first table / 63 of all detail, up to the second table.
    let kept = [vec![0.0; 33], vec![63.0; 17], vec![255.0; 17], vec![0.0; 68]].concat();
    let dots = [255.0, 0.0, FULL, FULL, FULL, FULL, FULL, FULL, 0.0, 0.0, 0.0, FULL];
    // BT.601 in 1/1024, offsets before and after, least and most.
    let brightness =
        [306, 601, 117, -173, -339, 512, 512, -429, -83, 0, 512, 512, 0, 0, 0, 0, 0, 0, 1023, 1023, 1023, 0];

    members([
        ("size", list([width.into(), height.into()])),
        ("lin", by_gain(by_cct(list(line)))),
        ("reserve", fill(1.0, 4)),
        ("gtm", within("drc", 1000.0, by_lux(list(tones)))),
        ("bls", by_gain(by_cct(list([16.0 * own.black, 0.0, 0.0, 0.0, 0.0])))),
        ("abf", by_contrast(list(raw_noise))),
        ("abf_anchors", list((1..=5).map(f64::from))),
        ("pdpc", by_contrast(list(dots))),
        ("demosaic", bytes(&[128, 128, 0, 0, 0x101, 0x101])),
        ("cst", bytes(&brightness)),
        ("gamma", by_lux(list(shown.collect::<Vec<_>>().repeat(3)))),
        ("lsc", by_lux(by_cct(list(shading)))),
        ("gic", by_gain(fill(0.0, 69))),
        ("hnr_par", by_contrast(list(colour_noise))),
        ("hnr_anchors", list((1..=7).map(f64::from))),
        ("hnr_lut", by_contrast(list(kept))),
        ("hnr_gain", by_contrast(list([vec![64.0; 33], vec![0.0; 25]].concat()))),
    ])
}

/// 1024 is 1. Three rows, offsets before and after, least and most.
#[rustfmt::skip]
const CST_AS_IT_IS: [f64; 21] = [
    1024.0, 0.0, 0.0, 0.0, 1024.0, 0.0, 0.0, 0.0, 1024.0,
    0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1023.0, 1023.0, 1023.0,
];

fn list(values: impl IntoIterator<Item = f64>) -> Tree {
    List(values.into_iter().map(Number).collect())
}

fn fill(value: f64, count: usize) -> Tree {
    List(vec![Number(value); count])
}

fn ramp(count: usize, top: f64) -> Tree {
    list((0..count).map(|i| i as f64 * top / (count - 1) as f64))
}

fn text(s: &str) -> Tree {
    Text(s.into())
}

fn members<const N: usize>(all: [(&str, Tree); N]) -> Tree {
    Members(all.into_iter().map(|(name, node)| (name.into(), node)).collect())
}

fn by_light<const N: usize>(tables: [(&str, Tree); N]) -> Tree {
    let Members(mut table) = members(tables) else { unreachable!() };
    table.push(("cct".into(), list(ANY_TEMPERATURE)));
    let region = members([("selection", selection(None)), ("tables", List(vec![Members(table)]))]);
    members([("aec_exp_control", text("lux_index")), ("regions", List(vec![region]))])
}

fn selection(gain: Option<f64>) -> Tree {
    let gain = gain.map_or([1.0, 1000.0], |g| [g, g]);
    members([
        ("drc_gain", list(ANY_CONTRAST)),
        ("lux_index", list(ANY_LUX)),
        ("aec_gain", list(gain)),
        ("cct", list(ANY_TEMPERATURE)),
        ("hdr_triggers", list([0.0, 1.0])),
        ("led_index", Number(0.0)),
        ("lens_position", list([0.0, 1.0])),
        ("lens_zoom", list([1.0, 1.0])),
        ("post_scale_ratio", list([1.0, 1.0])),
        ("pre_scale_ratio", list([1.0, 1.0])),
    ])
}

/// Nothing is too colourful.
fn no_colour_limit() -> Tree {
    let tables = members([
        ("y_knee", ramp(16, 255.0)),
        ("y_weight", fill(0.0, 16)),
        ("c_thr_lo", fill(0.0, 16)),
        ("c_thr_hi", fill(64.0, 16)),
    ]);
    let region = members([("selection", selection(None)), ("tables", tables)]);
    members([
        ("aec_exp_control", text("lux_index")),
        ("luma_q", Number(0.0)),
        ("chroma_q", Number(0.0)),
        ("regions", List(vec![region])),
    ])
}

fn no_colour_table() -> Tree {
    // Pairs of `f32` in each of the 64-bit numbers: 25 hues in degrees from 120 bytes on, 16 saturations from 224.
    let pairs = |values: Vec<f32>| {
        let pair = |two: &[f32]| {
            ((u64::from(two.get(1).map_or(0, |v| v.to_bits())) << 32) | u64::from(two[0].to_bits())) as f64
        };
        values.chunks(2).map(pair).collect::<Vec<_>>()
    };
    let mut slots = [0.0; 40];
    let hues = pairs((0..25).map(|i| 15.0 * i as f32).collect());
    let saturations = pairs((0..16).map(|i| i as f32 / 15.0).collect());
    slots[15..][..hues.len()].copy_from_slice(&hues);
    slots[28..][..saturations.len()].copy_from_slice(&saturations);
    let mut table =
        by_light([("table0_384", fill(0.0, 384)), ("table1_384", fill(0.0, 384)), ("scalars5", fill(0.0, 5))]);
    if let Members(all) = &mut table {
        all.push(("root_slots_raw".into(), list(slots)));
    }
    table
}

/// One for each 1/16 more brightness.
const LEVELS: usize = 17;

/// How much to smooth, in units of the noise's standard deviation.
fn noise_filter(own: &Own, shares: &Shares, strength: Strength) -> Tree {
    let words = |gain: f64| -> Vec<[f64; anr::WORDS]> {
        (0..PASSES).map(|pass| noise_words(own, shares, strength, gain, pass)).collect()
    };
    let mut fixed = [false; anr::WORDS];
    fixed[anr::ANY_LUMA] = true;
    fixed[anr::ANY_CHROMA] = true;
    anr::FIXED.iter().for_each(|(at, count, _)| fixed[*at..at + count].fill(true));
    let same = words(1.0).into_iter().map(|w| {
        let field = |(at, count, name): &(usize, usize, &str)| {
            (name.to_string(), if *count == 1 { Number(w[*at]) } else { list(w[*at..at + count].iter().copied()) })
        };
        members([("fields", Members(anr::FIXED.iter().map(field).collect()))])
    });
    let regions = GAINS.map(|gain| {
        let passes = words(gain)
            .into_iter()
            .map(|w| members([("values", list(w.into_iter().zip(fixed).filter(|(_, fixed)| !fixed).map(|(v, _)| v)))]));
        members([("selection", selection(Some(gain))), ("passes", List(passes.collect()))])
    });
    members([
        ("aec_exp_control", text("real_gain")),
        ("reserve", List(same.collect())),
        ("regions", List(regions.into())),
    ])
}

/// The words of `anr::words` for one size. Luma counts in 1/4 of a brightness level, chroma in whole ones.
fn noise_words(own: &Own, shares: &Shares, strength: Strength, gain: f64, pass: usize) -> [f64; anr::WORDS] {
    const LUMA_STEPS: f64 = 4.0;
    const GREY: f64 = 64.0;
    const MIXED: f64 = 4.5;
    let mut w = [0.0; anr::WORDS];
    let mut put = |at: usize, values: &[f64]| w[at..at + values.len()].copy_from_slice(values);
    for at in [anr::LUMA, anr::CHROMA, anr::BLEND_LUMA, anr::BLEND_CHROMA] {
        put(at, &[1.0]);
    }
    put(anr::EDGE_KERNEL_SIZE, &[4.0]);
    put(anr::CHROMA_KERNEL_SIZE, &[3.0]);
    for at in [anr::COLOUR_LUMA_BLEND, anr::COLOUR_CHROMA_BLEND, anr::COLOUR_FLAT_WEIGHT] {
        put(at, &[128.0; 5]);
    }
    for at in [anr::LENS_LUMA_BLEND, anr::LENS_FLAT_WEIGHT, anr::LENS_CHROMA_BLEND] {
        put(at, &[128.0]);
    }
    if own.shading.is_some() {
        // Steps of the squared distance from the centre, 128 for no change.
        let more: [f64; 17] = std::array::from_fn(|i| {
            let more = own.noise(own.gain_at(gain, i as f32 / 16.0), GREY) / own.noise(gain, GREY);
            (128.0 * more).round().min(2047.0)
        });
        put(anr::LENS, &[1.0]);
        for at in [anr::LENS_X, anr::LENS_Y] {
            put(at, &[8192.0]);
        }
        put(anr::LENS_WEIGHT, &[32768.0]);
        put(anr::LENS_THRESHOLDS, &more.repeat(4));
        put(anr::LENS_STRENGTH, &[128.0; 17]);
        for at in [anr::LENS_LUMA_SHARE, anr::LENS_CHROMA_SHARE, anr::LENS_STRENGTH_SHARE] {
            put(at, &[128.0]);
        }
    }
    for at in [anr::LUMA_THRESHOLD_LIMIT, anr::CHROMA_THRESHOLD_LIMIT] {
        put(at, &[127.0]);
    }
    // The layout of the tiles counts on these steps, the processor stalls without them. Their limits are
    // out of reach, only a single pixel that differs from all others by everything is touched.
    for at in [anr::WIDE_CHROMA, anr::REFINE_LUMA, anr::REFINE_CHROMA, anr::BILATERAL, anr::BILATERAL_SIZE] {
        put(at, &[1.0]);
    }
    for (on, limits) in [(anr::LUMA_PEAKS, anr::LUMA_PEAK), (anr::CHROMA_PEAKS, anr::CHROMA_PEAK)] {
        put(on, &[1.0]);
        put(limits, &[0.0, 255.0, 0.0, 255.0, 0.0, 254.0, 129.0]);
    }
    for at in [anr::LUMA_FLAT_3X3, anr::LUMA_FLAT_5X5, anr::CHROMA_FLAT_3X3] {
        put(at, &[129.0]);
    }
    put(anr::LUMA_EDGE + 1, &[5.0]);
    put(anr::CHROMA_EDGE + 1, &[6.0]);
    let mixed = (own.noise(gain, GREY) * shares.chroma * own.matrix[1] / MIXED).min(1.0);
    put(anr::CHROMA_BLEND, &[(mixed * shares.smaller_chroma[pass.min(2)]).round(); 6]);
    let noise: [f64; LEVELS] = std::array::from_fn(|i| {
        own.noise(gain, (16.0 * i as f64).clamp(4.0, 255.0)) * shares.smaller.powi(pass as i32)
    });
    let mut table = |at: usize, by_luma: [f64; LEVELS], most: f64, pairs: usize| {
        put(at, &by_luma.map(|v| v.round().min(most)));
        put(at + LEVELS, &[128.0; 8]);
        put(at + LEVELS + 8, &[most, 0.0]);
        put(at + LEVELS + 10, &[16.0, 0.0].repeat(pairs));
    };
    let [luma_noise, chroma_noise] = [shares.luma * own.matrix[0], shares.chroma * own.matrix[1]];
    let luma = noise.map(|n| n * luma_noise * LUMA_STEPS * strength.luma);
    let chroma = noise.map(|n| n * chroma_noise * strength.chroma);
    // How much brightness may differ where colours are smoothed.
    let near = noise.map(|n| n * luma_noise * LUMA_STEPS * 3.0);
    let [by_luma, others @ ..] = anr::LUMA_THRESHOLDS;
    table(by_luma, luma, 1023.0, 5);
    others.map(|at| table(at, [255.0; LEVELS], 255.0, 2));
    let [by_luma, others @ ..] = anr::CHROMA_THRESHOLDS;
    table(by_luma, near, 1023.0, 1);
    others.map(|at| table(at, chroma, 255.0, 2));
    w
}

/// The processor's programs insist on this stage. Everything in it is a straight line here.
fn no_local_tones(photo: bool) -> Tree {
    // The largest ratio of brightness before and after. At 0 the picture turns black.
    const MOST: (usize, f64) = (164, 1023.0);
    let mut values = [0.0; 179];
    values[MOST.0] = MOST.1;
    let on = ["ltm_scale_manual_curve_enable", "la_manual_curve_enable", "mask_filter_en", "c1"];
    let off = ["la_en", "igamma_en", "c2", "c3", "c4", "lce_thd"];
    let switches = on.map(|name| (name, 1.0)).into_iter().chain(off.map(|name| (name, 0.0)));
    // The layout of the tiles in a photo counts on this one.
    let switches = switches.chain([("img_process_en", photo.into())]);
    let mut reserve: Vec<(String, Tree)> = switches.map(|(name, v)| (name.into(), Number(v))).collect();
    reserve.extend([
        ("wt".into(), fill(0.0, 24)),
        ("ltm_curve".into(), ramp(65, 4095.0)),
        ("mask_rect_curve".into(), ramp(65, 4095.0)),
        ("mask_filter_kernel".into(), fill(1.0, 6)),
    ]);
    let region = members([("selection", selection(None)), ("values", list(values))]);
    members([("reserve", Members(reserve)), ("regions", List(vec![region]))])
}

/// The filter over time. Where nothing has moved since the last picture, most of it stays.
/// A photo has no past, and the driver wants the same switches for all of its sizes.
fn over_time(own: &Own, shares: &Shares, photo: bool) -> Tree {
    let largest = |pass: usize| pass == 0 && !photo;
    // The driver checks the distances from the centre that `enable_lnr` brings.
    let fields = |largest: bool| {
        let on = ["enable_noise_est_by_luma", "padding_by_reflection", "padding_by_reflection_override"];
        let off = [
            "is_anr_strength_blender_mode",
            "noise_params_y_uv_limit",
            "noise_params_cb_uv_limit",
            "noise_params_cr_uv_limit",
            "use_anr_for_decisions_y",
            "use_anr_for_decisions_c",
            "enable_noise_est_by_chroma",
            "smear_inputs_for_decisions",
            "invert_temporal_blending_weights",
        ];
        let others = [
            // The largest size relies on the next smaller one. It stalls if both look for what has moved.
            ("disable_luma_ghost_detection", largest.into()),
            ("disable_chroma_ghost_detection", largest.into()),
            // With 0, the processor stalls when it enlarges the picture.
            ("blending_mode", (!largest && !photo).into()),
            ("enable_lnr", photo.into()),
            ("indications_premultiply_factor", 16.0),
        ];
        let all = on.map(|name| (name, 1.0)).into_iter().chain(off.map(|name| (name, 0.0))).chain(others);
        members([("fields", Members(all.map(|(name, v)| (name.into(), Number(v))).collect()))])
    };
    let regions = GAINS.map(|gain| {
        let differs = allowed_difference(own, shares, gain);
        let passes = (0..PASSES).map(|pass| {
            members([("pass_trigger", Number(pass as f64)), ("values", list(past_values(differs, largest(pass))))])
        });
        members([("selection", selection(Some(gain))), ("passes", List(passes.collect()))])
    });
    members([
        ("aec_exp_control", text("real_gain")),
        ("enable_raw", Number(1.0)),
        ("regions", List(regions.into())),
        ("reserve", List((0..PASSES).map(|pass| fields(largest(pass))).collect())),
    ])
}

/// How many levels of brightness a place in the next smaller size may differ from the past, and still count
/// as the same.
fn allowed_difference(own: &Own, shares: &Shares, gain: f64) -> f64 {
    1.5 + 2.0 * picture_noise(own, shares, gain) * shares.smaller
}

/// Of brightness, in a dark grey before the filters. Half of the picture is farther from the centre than `HALF`.
fn picture_noise(own: &Own, shares: &Shares, gain: f64) -> f64 {
    const DARK_GREY: f64 = 48.0;
    const HALF: f32 = 0.5;
    own.noise(own.gain_at(gain, HALF), DARK_GREY) * shares.luma * own.matrix[0]
}

/// The values of one size in the order of `tf::Settings`.
fn past_values(differs: f64, largest: bool) -> Vec<f64> {
    /// Of the past where nothing has moved, in 1/256.
    const PAST: f64 = 192.0;
    /// Measured: a limit of 46 lets one level of brightness pass.
    const LEVEL: f64 = 46.0;
    let limit = (LEVEL * differs).min(1000.0);
    let mut v = vec![1.0];
    for _ in 0..3 {
        v.extend([&[10.0; LEVELS][..], &[128.0; 8], &[1023.0, 0.0]].concat());
    }
    // Of the new picture, take only the smoothed copy, for luma and chroma.
    v.extend([255.0, 255.0, 0.0].repeat(2));
    v.push(0.0);
    (0..4).for_each(|_| v.extend((0..9).map(|i| PAST * f64::from(i) / 8.0)));
    v.extend([0.0; 3]);
    v.extend([128.0; 32]);
    v.extend([8192.0, 8192.0, 0.0, 0.0]);
    for _ in 0..2 {
        [0.0, limit, 0.0, 2.0 * limit].iter().for_each(|v4| v.extend([*v4; 9]));
        v.extend([0.0; 4]);
    }
    v.extend([0.0; 4]);
    // Whether the marks of the smaller size are used, and whether they decide.
    v.extend([largest.into(), 1.0]);
    // The processor stalls without this when the marks decide.
    v.extend([2.0, 2.0]);
    v.extend([0.0; 8]);
    v.extend([16.0, 0.0, 16.0, 0.0].repeat(2));
    v.extend([0.0, 0.0, 100.0, 0.0]);
    v.extend([256.0; 4]);
    v.extend([0.0; 4]);
    v
}

/// So much is taken off what the sharpening adds, in 1/4 of a brightness level.
fn least_sharpened(own: &Own, shares: &Shares, sharpness: f64, gain: f64) -> f64 {
    (4.0 * sharpness * shares.left * picture_noise(own, shares, gain)).min(255.0)
}

/// `sharpness` times the difference between a pixel and the Gaussian mean around it is added, as far as it is
/// larger than noise makes it.
fn sharpening(own: &Own, shares: &Shares, sharpness: f64) -> Tree {
    /// For 7 x 7 pixels by their distances in both directions. Each stands for 1, 4 or 8 of them.
    const PLACES: [(i32, i32); 10] = [(3, 3), (3, 2), (3, 1), (3, 0), (2, 2), (2, 1), (2, 0), (1, 1), (1, 0), (0, 0)];
    const ONE: f64 = 1024.0;
    let count = |(x, y): (i32, i32)| match () {
        _ if x == 0 => 1.0,
        _ if y == 0 || x == y => 4.0,
        _ => 8.0,
    };
    let near = |(x, y): (i32, i32)| (-f64::from(x * x + y * y) / (2.0 * shares.width * shares.width)).exp();
    let all: f64 = PLACES.iter().map(|at| count(*at) * near(*at)).sum();
    let around = PLACES[..9].iter().map(|at| (*at, -(ONE * sharpness * near(*at) / all).round()));
    let centre = -around.clone().map(|(at, v)| count(at) * v).sum::<f64>();
    let mut scalars: Vec<(usize, f64)> = [(0, 26), (1640, 10), (1680, 18), (3288, 5), (3308, 8), (3340, 15), (4048, 2)]
        .into_iter()
        .flat_map(|(start, count)| (0..count).map(move |i| (start + 4 * i, 0.0)))
        .collect();
    let mut set = |at: usize, value: f64| scalars.iter_mut().filter(|(i, _)| *i == at).for_each(|(_, v)| *v = value);
    around.map(|(_, v)| v).chain([centre]).enumerate().for_each(|(i, v)| set(4 * i, v));
    // Most and least change, for both layers, and how much of each layer counts.
    for (at, value) in [(1648, 255.0), (1652, -256.0), (1656, 1.0), (3288, 255.0), (3292, -256.0), (3296, 1.0)] {
        set(at, value);
    }
    // Above the other limit, this one leaves out a fixed filter of 3 x 3 pixels.
    set(1668, 1.0 / 16.0);
    (0..8).for_each(|i| set(3308 + 4 * i, 1.0));

    let two = |value: f64, count: usize| List(vec![fill(value, count); 2]);
    let scalars = Members(scalars.into_iter().map(|(at, v)| (at.to_string(), Number(v))).collect());
    let regions = GAINS.map(|gain| {
        members([
            ("curves", List(vec![fill(1.0, 64); 4])),
            ("activity", two(1.0, 64)),
            ("soft_threshold", two(least_sharpened(own, shares, sharpness, gain), 64)),
            ("gain_weight", two(1.0, 64)),
            ("weight_modulation", two(0.0, 64)),
            ("tail", members([("contrast", two(1.0, 32)), ("chroma", two(1.0, 32)), ("skin", two(1.0, 17))])),
            ("scalars", scalars.clone()),
        ])
    });
    let leaves = GAINS.iter().enumerate().map(|(i, gain)| {
        members([("intervals", List(vec![list(ANY_LUX), list([*gain; 2])])), ("leaf", Number(i as f64))])
    });
    let node = |name: &str, interval: Tree, children| members([(name, interval), ("children", List(children))]);
    let any = list([1.0, 1000.0]);
    let zoom = node("intervals", List(vec![list([1.0, 1.0]); 3]), leaves.collect());
    // The layout of the tiles counts on both layers, contrast and aligned edges.
    let on = ["4060", "4092", "4096", "4100", "4108"].map(|name| (name, 1.0));
    let off = ["4064", "4068", "4088", "4104"].map(|name| (name, 0.0));
    members([
        ("aec_exp_control", text("real_gain")),
        ("hdr_control_raw", Number(0.0)),
        ("regions", List(regions.into())),
        ("tree", List(vec![node("interval", list([1.0, 1.0]), vec![node("interval", any, vec![zoom])])])),
        ("radial_anchors", list([0.0, 0.25, 0.5, 1.0])),
        ("appended_raw", Members(on.into_iter().chain(off).map(|(name, v)| (name.into(), Number(v))).collect())),
    ])
}

#[cfg(test)]
mod tests {
    use super::super::{asf::asf30, bps::bps, still::still, video::Video, Picture, Shot};
    use super::*;

    const TUNING: &str = "bit_depth = 10\nblack_level = [64, 64, 64, 64]\ngain = { m0 = 1, c0 = 0, m1 = 0, c1 = 32 }\n\
        lens_falloff = [3.0, 0.5]\ntones = { contrast = 1.4, knee = 0.2 }\n[processor]\nread = [0.3, 0.07]\nshot = 0.035\n\
        live = { luma = 1.0, chroma = 2.0, sharpness = 0.5 }\nphoto = { luma = 1.0, chroma = 2.0, sharpness = 0.5 }\n\
        all_pixels = { read = [0.3, 0.1], shot = 0.2, photo = { luma = 2.0, chroma = 3.0, sharpness = 1.0 }, below_gain = 8.0 }";

    fn shot(gain: f64, lux: f64) -> Shot {
        Shot {
            gain,
            lux,
            temperature_k: 4000.0,
            contrast: 1.0,
            digital_gain: 1.0,
            white_balance: [1.8, 1.0, 2.2],
            matrix: None,
            tones: None,
            led: 0.0,
        }
    }

    #[test]
    fn every_light_has_settings() {
        let even = TUNING.replace("lens_falloff = [3.0, 0.5]\ntones = { contrast = 1.4, knee = 0.2 }", "");
        for tuning in [TUNING, &even].map(|text| Tuning::parse(text).unwrap()) {
            let own = Own::of(&tuning).unwrap();
            let (live, photo) = (live(&own, 4624, 1440), photo(&own, (4624, 3468)));
            let whole = all_pixels(Own::of(&tuning).unwrap(), (9248, 6936)).unwrap();
            assert_eq!(whole.get("below_gain").unwrap().number().unwrap(), 8.0);
            for (gain, lux) in [(1.0, 1.0), (3.8, 250.0), (200.0, 600.0)] {
                let shot = shot(gain, lux);
                Video::new(live.clone(), (1440, 1080), 3, 30).unwrap().controls(1, &shot, None).unwrap();
                for columns in [3264, 4624] {
                    let size = (columns.min(3840), columns.min(3840) * 9 / 16);
                    Video::new(uhd(&own, columns), size, 4, 30).unwrap().controls(1, &shot, None).unwrap();
                }
                for (photo, width, height) in [(&photo, 4624, 3468), (&whole, 9248, 6936)] {
                    still(photo, &shot, Picture { width, height, passes: 4 }).unwrap();
                    bps(photo, &shot).unwrap();
                }
            }
        }
    }

    #[test]
    fn small_sizes_of_live_pictures_are_blended() {
        let tuning = Tuning::parse(TUNING).unwrap();
        let own = Own::of(&tuning).unwrap();
        let modes = |tree: Tree| -> Vec<f64> {
            let passes = tree.get("reserve").unwrap().items();
            passes.iter().map(|p| p.get("fields").unwrap().get("blending_mode").unwrap().number().unwrap()).collect()
        };
        assert_eq!(modes(over_time(&own, &live_shares(3264, 3264), false)), [0.0, 1.0, 1.0, 1.0]);
        assert_eq!(modes(over_time(&own, &PHOTO, true)), [0.0; 4]);
    }

    #[test]
    fn more_noise_smooths_larger_differences() {
        let tuning = Tuning::parse(TUNING).unwrap();
        let own = Own::of(&tuning).unwrap();
        let words = |gain| noise_words(&own, &live_shares(4624, 1440), own.processor.live, gain, 0);
        let threshold = |gain| words(gain)[anr::LUMA_THRESHOLDS[0] + 8];
        assert!(threshold(1.0) < threshold(8.0) && threshold(8.0) < threshold(64.0));
        let mixed = |gain| noise_words(&own, &PHOTO, own.processor.photo, gain, 0)[anr::CHROMA_BLEND];
        assert!(mixed(1.0) < mixed(4.0) && mixed(4.0) < 112.0 && mixed(64.0) == 112.0);
        let corners = &words(8.0)[anr::LENS_THRESHOLDS..][..17];
        assert_eq!(corners[0], 128.0);
        assert!(corners.is_sorted() && corners[16] > 2.0 * corners[0]);
    }

    #[test]
    fn noise_is_not_sharpened() {
        let tuning = Tuning::parse(TUNING).unwrap();
        let own = Own::of(&tuning).unwrap();
        let sharpening = live(&own, 4624, 1440);
        let left = |gain, difference: f64| {
            let picture = Picture { width: 1440, height: 1080, passes: 3 };
            let asf = asf30(sharpening.get("asf30").unwrap(), gain, 300.0, 1.0, picture).unwrap();
            let least = f64::from(asf.tables[0][0] & 255) / 4.0;
            (own.processor.live.sharpness * difference - least).max(0.0)
        };
        let noise = 0.08 * picture_noise(&own, &live_shares(4624, 1440), 128.0);
        assert!(noise > 0.5 && left(128.0, noise) == 0.0);
        assert!(left(1.0, noise) > 0.4 * noise);
    }

    #[test]
    fn noise_matches_the_curves() {
        let tuning = Tuning::parse(TUNING).unwrap();
        let own = Own::of(&tuning).unwrap();
        for shown in [0.0, 0.01, 0.3, 0.9, 1.0] {
            assert!((own.shown(own.light(shown)) - shown).abs() < 1e-4, "{shown}");
        }
        // Three times the colours, the same brightness.
        let colourful = [[2.4, -1.2, -0.2], [-0.6, 1.8, -0.2], [-0.6, -1.2, 2.8]];
        assert_eq!(stronger([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]), [1.0, 1.0]);
        let [luma, chroma] = stronger(colourful);
        assert!((luma - 1.0).abs() < 0.05 && (chroma - 3.0).abs() < 0.1, "{luma} {chroma}");
        // In the dark only brighter pixels are left of the noise.
        assert!((own.noise(64.0, 0.0) - 127.5 * own.shown((0.3 + 0.07 * 64.0) / 959.0)).abs() < 1e-6);
    }
}
