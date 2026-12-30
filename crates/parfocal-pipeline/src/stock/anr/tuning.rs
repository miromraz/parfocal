//! The noise reduction's tuning for the measured light, as the 597 numbers for each pass that
//! the registers are calculated from.

use super::super::maths::{blend, region_pair, require};
use super::super::{Refused, Result, Tree};
use super::MAX_PASSES;

pub const WORDS: usize = 597;
pub type Words = [u32; WORDS];

// Where the numbers are. A name with a comment stands for the first of several.
/// Whether any pass cleans brightness, or colour.
pub const ANY_LUMA: usize = 0;
pub const ANY_CHROMA: usize = 1;
/// Whether this one does.
pub const LUMA: usize = 2;
pub const CHROMA: usize = 3;
pub const WIDE_CHROMA: usize = 4;
pub const REFINE_LUMA: usize = 5;
pub const REFINE_CHROMA: usize = 6;
pub const ALL_THRESHOLDS_BY_COLOUR: usize = 7;
pub const COLOUR_THRESHOLDS_BY_ALL: usize = 8;
pub const LUMA_COLOUR_THRESHOLDS: usize = 9;
pub const THRESHOLD_BLOCK: usize = 10;
/// Which directions count as derivatives: manual or not, smallest size, external ones, flags.
/// First for the filter, then for the flatness that is handed to the next size.
pub const LUMA_DERIVATIVES: [usize; 2] = [11, 15];
pub const SECOND_DERIVATIVE: usize = 19;
/// For the filter and for the flatness.
pub const SECOND_DERIVATIVE_RADIUS: usize = 20;
/// Manual or not, smallest size, flags.
pub const CHROMA_DERIVATIVES: [usize; 2] = [22, 25];
pub const EDGE_KERNEL_SIZE: usize = 28;
pub const MANUAL_KERNEL: usize = 29;
pub const KERNEL_GRAIN: usize = 30;
/// The coefficient of the centre and 11 shifts.
pub const EDGE_KERNEL: usize = 31;
pub const EDGE_KERNEL_COMPLEMENT: usize = 43;
pub const FLAT_WEIGHT: usize = 44;
pub const FLAT_KERNEL_SIZE: usize = 45;
pub const FLAT_KERNEL: usize = 46;
pub const FLAT_KERNEL_COMPLEMENT: usize = 58;
pub const CHROMA_KERNEL_SIZE: usize = 59;
pub const LUMA_PEAKS: usize = 60;
/// Ten numbers, see `refine::Peak`.
pub const LUMA_PEAK: usize = 61;
pub const CHROMA_PEAKS: usize = 71;
pub const CHROMA_PEAK: usize = 72;
pub const LUMA_FLATNESS_SCALE: usize = 82;
pub const CHROMA_FLATNESS_SCALE: usize = 83;
pub const LUMA_CENTRE_FLAT: usize = 84;
pub const LUMA_NEIGHBOURS: usize = 85;
pub const LUMA_NEIGHBOUR_FLAT: usize = 86;
pub const LUMA_NEIGHBOUR_ALONG: usize = 87;
pub const LUMA_NEIGHBOUR_ACROSS: usize = 88;
pub const LUMA_NEIGHBOUR_AGREEMENT: usize = 89;
pub const CHROMA_CENTRE_FLAT: usize = 90;
pub const CHROMA_NEIGHBOURS: usize = 91;
pub const CHROMA_NEIGHBOUR_FLAT: usize = 92;
pub const CHROMA_NEIGHBOUR_ACROSS: usize = 93;
pub const CHROMA_NEIGHBOUR_AGREEMENT: usize = 94;
pub const GREY_THRESHOLDS: usize = 95;
pub const GREY_ROUND: usize = 96;
pub const GREY_BLEND: usize = 97;
pub const GREY_COLOUR_RADIUS: usize = 98;
/// Low and high.
pub const GREY_COLOUR: usize = 99;
pub const GREY_SLOPE_RADIUS: usize = 101;
/// Low and high.
pub const GREY_SLOPE: usize = 102;
pub const GREY_NEIGHBOURS: usize = 104;
pub const GREY_CENTRE: usize = 105;
/// For y, u and v.
pub const GREY_TARGET: usize = 106;
pub const GREY_ROUND_SCALE: usize = 109;
pub const GREY_ROUND_OFFSET: usize = 110;
pub const GREY_ROUND_SIZE: usize = 111;
pub const MEDIAN: usize = 112;
pub const MEDIAN_DETAIL_COLOUR: usize = 113;
pub const MEDIAN_DETAIL_SLOPE: usize = 114;
pub const MEDIAN_CORNER_LUMA: usize = 115;
pub const MEDIAN_CORNER_CHROMA: usize = 116;
/// Up and down, external.
pub const MEDIAN_TRIPLE: usize = 117;
/// Whether to trust the pixel itself, sensitivity of near neighbours, and of far ones.
pub const MEDIAN_ROUND: usize = 119;
pub const MEDIAN_DIRECTED: usize = 122;
pub const BILATERAL: usize = 125;
pub const BILATERAL_MINIMUM: usize = 126;
pub const BILATERAL_SIZE: usize = 127;
/// Flat 9x9, flat 11x11, grey 9x9, grey 11x11.
pub const WIDE_CHROMA_LIMITS: usize = 128;
pub const LUMA_EDGES: usize = 132;
/// Smallest flat value, largest edge value, neighbours that have to agree.
pub const LUMA_EDGE: usize = 133;
pub const LUMA_TRANSITIONS: usize = 136;
pub const LUMA_TRANSITION_SIZE: usize = 137;
/// Five numbers, see `refine::votes`.
pub const LUMA_TRANSITION: usize = 138;
pub const LUMA_FLAT_MINIMUM: usize = 143;
pub const LUMA_FLAT_3X3: usize = 144;
pub const LUMA_FLAT_5X5: usize = 145;
/// Shifts for 3x3 and 5x5.
pub const LUMA_SMOOTHING: usize = 146;
pub const CHROMA_EDGES: usize = 148;
pub const CHROMA_EDGE: usize = 149;
pub const CHROMA_TRANSITIONS: usize = 152;
pub const CHROMA_TRANSITION: usize = 153;
pub const CHROMA_FLAT_MINIMUM: usize = 158;
pub const CHROMA_FLAT_3X3: usize = 159;
/// Shifts for 1x1 and 3x3.
pub const CHROMA_SMOOTHING: usize = 160;
pub const LENS: usize = 162;
pub const LENS_X: usize = 163;
pub const LENS_Y: usize = 164;
pub const LENS_WEIGHT: usize = 165;
/// Four tables of 17: luma by brightness, luma by colour, chroma by brightness, chroma by colour.
pub const LENS_THRESHOLDS: usize = 166;
/// 17 numbers.
pub const LENS_STRENGTH: usize = 234;
pub const LENS_LUMA_BLEND: usize = 251;
pub const LENS_FLAT_WEIGHT: usize = 252;
pub const LENS_CHROMA_BLEND: usize = 253;
pub const LENS_FROM_FULL: usize = 254;
pub const LENS_LUMA_SHARE: usize = 255;
pub const LENS_CHROMA_SHARE: usize = 256;
pub const LENS_STRENGTH_SHARE: usize = 257;
/// The cleaning by colour. From `COLOUR_START` on, most have a number for each of 5 colours.
pub const BY_COLOUR: usize = 258;
pub const COLOUR_INPUT: usize = 259;
pub const COLOURS: usize = 260;
pub const COLOUR_START: usize = 261;
pub const COLOUR_END: usize = 266;
pub const SATURATION_MODE: usize = 271;
pub const SATURATION_START: usize = 276;
pub const SATURATION_END: usize = 281;
pub const COLOUR_LUMA_START: usize = 286;
pub const COLOUR_LUMA_END: usize = 291;
pub const SKIN_MODE: usize = 296;
/// Least and most saturation for the darkest skin, then the same for the brightest.
pub const SKIN_SATURATION: usize = 297;
pub const SKIN_EXTERNAL: usize = 301;
pub const COLOUR_BOUNDARY: usize = 302;
pub const COLOUR_TRANSITION: usize = 307;
pub const SKIN_TRANSITION: usize = 312;
/// For luma, then for chroma: scales by brightness and colour, offsets for y, u and v.
pub const COLOUR_THRESHOLDS: usize = 313;
pub const COLOUR_FACES: usize = 363;
/// Luma by brightness and colour, chroma by brightness and colour.
pub const COLOUR_FAR: usize = 370;
pub const COLOUR_LUMA_BLEND: usize = 374;
pub const COLOUR_CHROMA_BLEND: usize = 379;
pub const COLOUR_FLAT_WEIGHT: usize = 384;
pub const LUMA_THRESHOLD_LIMIT: usize = 389;
/// Thresholds have 17 numbers by brightness, 8 by colour and 2 limits, then pairs of a scale and
/// an offset for other distances.
pub const LUMA_THRESHOLDS: [usize; 3] = [390, 427, 458];
pub const CHROMA_THRESHOLD_LIMIT: usize = 489;
pub const CHROMA_THRESHOLDS: [usize; 3] = [490, 519, 550];
pub const REPLACE_CHROMA: usize = 581;
pub const BLEND_LUMA: usize = 582;
pub const BLEND_CHROMA: usize = 583;
/// 5 numbers for luma, 6 for chroma.
pub const LUMA_BLEND: usize = 584;
pub const CHROMA_BLEND: usize = 589;

/// The numbers that are the same in any light: where they are, how many, their name in the tuning.
#[rustfmt::skip]
pub const FIXED: [(usize, usize, &str); 48] = [
    (LUMA, 1, "top/enable_luma_noise_reduction_pass"),
    (CHROMA, 1, "top/enable_chroma_noise_reduction_pass"),
    (WIDE_CHROMA, 1, "power_control/enable_chroma_filter_extension"),
    (REFINE_LUMA, 1, "power_control/enable_luma_smoothing_treatment_and_peak_treatment"),
    (REFINE_CHROMA, 1, "power_control/enable_chroma_smoothing_treatment_and_peak_treatment"),
    (ALL_THRESHOLDS_BY_COLOUR, 1, "power_control/enable_luma_chroma_filter_all_thresholds_per_uv"),
    (COLOUR_THRESHOLDS_BY_ALL, 1, "power_control/enable_luma_chroma_filter_uv_thresholds_per_yuv"),
    (LUMA_COLOUR_THRESHOLDS, 1, "power_control/enable_luma_filter_uv_thresholds"),
    (LUMA_DERIVATIVES[0], 1, "luma_filter_config/filter_decision_mode"),
    (LUMA_DERIVATIVES[0] + 2, 1, "luma_filter_config/filter_enable_external_derivatives"),
    (LUMA_DERIVATIVES[1], 1, "luma_filter_config/dcind_decision_mode"),
    (LUMA_DERIVATIVES[1] + 2, 1, "luma_filter_config/dcind_enable_external_derivatives"),
    (SECOND_DERIVATIVE, 1, "luma_filter_config/enable_use_second_derivative_for_luma_3x3"),
    (CHROMA_DERIVATIVES[0], 1, "chroma_filter_config/filter_decision_mode"),
    (CHROMA_DERIVATIVES[1], 1, "chroma_filter_config/dcind_decision_mode"),
    (MANUAL_KERNEL, 1, "luma_filter_kernel/kernel_definition_mode"),
    (EDGE_KERNEL_COMPLEMENT, 1, "luma_filter_kernel/manual_edge_kernel_complement_mode"),
    (FLAT_KERNEL_COMPLEMENT, 1, "luma_filter_kernel/manual_flat_kernel_complement_mode"),
    (LUMA_PEAKS, 1, "luma_peak_management/enable_luma_peak_management"),
    (CHROMA_PEAKS, 1, "chroma_peak_management/enable_chroma_peak_management"),
    (LUMA_NEIGHBOURS, 1, "inter_length_output_indication/luma_neighbours_impact_enable"),
    (CHROMA_NEIGHBOURS, 1, "inter_length_output_indication/chroma_neighbours_impact_enable"),
    (GREY_THRESHOLDS, 1, "grey_treatment/enable_grey_treatment_thr_modification"),
    (GREY_ROUND, 1, "grey_treatment/enable_grey_treatment_isotropic_filter_blend"),
    (MEDIAN, 1, "chroma_filter_extension/enable_chroma_filter_extension_median"),
    (BILATERAL, 1, "chroma_filter_extension/enable_chroma_filter_extension_bilateral"),
    (LUMA_EDGES, 1, "luma_smoothing_treatment/enable_luma_edge_smoothing"),
    (LUMA_TRANSITIONS, 1, "luma_smoothing_treatment/enable_luma_transition_smoothing"),
    (CHROMA_EDGES, 1, "chroma_smoothing_treatment/enable_chroma_edge_smoothing"),
    (CHROMA_TRANSITIONS, 1, "chroma_smoothing_treatment/enable_chroma_transition_smoothing"),
    (LENS, 1, "lnr/enable_lnr"),
    (LENS_FROM_FULL, 1, "lnr/use_luts_from_full_pass_configuration"),
    (BY_COLOUR, 1, "cnr/enable_cnr"),
    (COLOUR_INPUT, 1, "cnr/input_select"),
    (COLOURS, 1, "cnr/number_of_colors"),
    (SATURATION_MODE, 5, "cnr/detect_chromaticity_calc_mode"),
    (SKIN_MODE, 1, "cnr/detect_color0_saturation_mode"),
    (SKIN_EXTERNAL, 1, "cnr/detect_color0_external_enable"),
    (COLOUR_FACES, 5, "cnr/face_detection_dependency"),
    (COLOUR_FACES + 5, 1, "cnr/face_detection_boundary"),
    (COLOUR_FACES + 6, 1, "cnr/face_detection_transition"),
    (LUMA_THRESHOLD_LIMIT, 1, "luma_filter_detection_thresholds/control_per_uv_limit"),
    (CHROMA_THRESHOLD_LIMIT, 1, "chroma_filter_detection_thresholds/control_per_uv_limit"),
    (REPLACE_CHROMA, 1, "dcblend1/enable_dcblend1_chroma"),
    (BLEND_LUMA, 1, "dcblend2/enable_dcblend2_luma"),
    (BLEND_CHROMA, 1, "dcblend2/enable_dcblend2_chroma"),
    (595, 1, "dithering/dithering_y_en"),
    (596, 1, "dithering/dithering_c_en"),
];

/// How many numbers of a pass depend on the light. They fill the places that `FIXED` leaves.
const VARIABLE: usize = 539;
/// Of those, the choices: they are taken from the nearer region, not mixed.
const NEAREST: [usize; 13] = [0, 2, 4, 8, 10, 47, 57, 71, 72, 75, 85, 92, 95];

/// The numbers of each pass.
pub fn words(entry: &Tree, gain: f64, lux: f64, drc: f64, passes: usize) -> Result<Vec<Words>> {
    let variable = select(entry, gain, lux, drc)?;
    let fixed = entry.get("reserve")?;
    let mut all: Vec<Words> = (variable.iter().take(passes).enumerate())
        .map(|(p, values)| arrange(values, fixed.item(p)?.get("fields")?))
        .collect::<Result<_>>()?;
    let [luma, chroma] = [LUMA, CHROMA].map(|on| all.iter().fold(0, |any, c| any | c[on] & 1));
    for c in &mut all {
        c[ANY_LUMA] = luma;
        c[ANY_CHROMA] = chroma;
    }
    Ok(all)
}

fn arrange(variable: &[f64], fixed: &Tree) -> Result<Words> {
    let mut words = [0; WORDS];
    let mut free = [true; WORDS];
    free[ANY_LUMA] = false;
    free[ANY_CHROMA] = false;
    for (word, count, name) in FIXED {
        let values = match fixed.get(name)? {
            list @ Tree::List(_) => list.numbers()?,
            single => vec![single.number()?],
        };
        require(values.len() == count, "a setting of the noise reduction has the wrong size")?;
        for (i, value) in values.iter().enumerate() {
            words[word + i] = *value as i64 as u32;
            free[word + i] = false;
        }
    }
    let places = (0..WORDS).filter(|word| free[*word]);
    for (word, (i, value)) in places.zip(variable.iter().enumerate()) {
        words[word] = whole(i, *value as f32);
    }
    Ok(words)
}

/// Sizes and shifts are rounded up, one is rounded down, everything else to the nearest.
fn whole(index: usize, value: f32) -> u32 {
    match index {
        1 | 3 | 7 | 9 | 11 | 13..=39 | 48 | 58 | 62..=65 | 67..=69 => value.ceil() as u32,
        98..=103 | 107 | 113 | 116 | 117 | 126 | 128 | 129 => value.ceil() as u32,
        12 => value.floor() as u32,
        _ => value.round() as i32 as u32,
    }
}

type Passes = Vec<Vec<f64>>;

struct Region<'a> {
    /// Where the region is valid: by the range of the scene, and by gain or light.
    drc: Vec<f64>,
    light: Vec<f64>,
    passes: &'a Tree,
}

impl Region<'_> {
    fn values(&self) -> Result<Passes> {
        let values = (0..MAX_PASSES).map(|p| self.passes.item(p)?.get("values")?.numbers());
        let values: Passes = values.collect::<Result<_>>()?;
        require(values.iter().all(|v| v.len() == VARIABLE), "a region of the noise reduction has the wrong size")?;
        Ok(values)
    }
}

fn select(entry: &Tree, gain: f64, lux: f64, drc: f64) -> Result<Passes> {
    let (key, light) = match entry.get("aec_exp_control")? {
        Tree::Text(by) if by == "real_gain" => ("aec_gain", gain),
        Tree::Text(by) if by == "lux_index" => ("lux_index", lux),
        _ => return Err(Refused("the noise reduction depends on something unknown".into())),
    };
    let rows = entry.get("regions")?.items();
    let selections: Vec<_> = rows.iter().map(|row| row.get("selection")).collect::<Result<_>>()?;
    for (i, selection) in selections.iter().enumerate() {
        let twice = selections[..i].iter().any(|other| MEASURED.iter().all(|k| other.member(k) == selection.member(k)));
        require(
            !twice && others(selection).eq(others(selections[0])),
            "the noise reduction depends on more than light",
        )?;
    }
    let regions = rows.iter().zip(&selections).map(|(row, selection)| {
        let interval = |key| selection.get(key)?.numbers();
        Ok(Region { drc: interval("drc_gain")?, light: interval(key)?, passes: row.get("passes")? })
    });
    let regions: Vec<Region> = regions.collect::<Result<_>>()?;
    let branches: Vec<&[Region]> = regions.chunk_by(|a, b| a.drc == b.drc).collect();
    let branch = |regions: &&[Region]| mix(regions, |region| &region.light, light, Region::values);
    let passes = mix(&branches, |regions| &regions[0].drc, drc, branch)?;
    let finite = passes.iter().flatten().all(|value| (*value as f32).is_finite());
    require(finite, "the tuning of the noise reduction is not finite")?;
    Ok(passes)
}

/// What the regions differ in.
const MEASURED: [&str; 3] = ["drc_gain", "lux_index", "aec_gain"];

/// Everything else they depend on, which has to be the same for all. The colour temperature may
/// differ, as there is only one region for each light.
fn others(selection: &Tree) -> impl Iterator<Item = &(String, Tree)> {
    let members = match selection {
        Tree::Members(members) => &members[..],
        _ => &[],
    };
    members.iter().filter(|(name, _)| name != "cct" && !MEASURED.contains(&name.as_str()))
}

/// The values for one trigger, mixed from the two regions around it.
fn mix<T>(
    regions: &[T],
    interval: impl Fn(&T) -> &Vec<f64>,
    trigger: f64,
    values: impl Fn(&T) -> Result<Passes>,
) -> Result<Passes> {
    let pair = region_pair(&regions.iter().map(interval).collect::<Vec<_>>(), trigger)?;
    let a = values(&regions[pair.a])?;
    if pair.a == pair.b {
        return Ok(a);
    }
    let b = values(&regions[pair.b])?;
    let nearer = if (f64::from(pair.ratio) + 0.5) as f32 >= 1.0 { &b } else { &a };
    let mixed = a.iter().zip(&b).zip(nearer).map(|((a, b), nearer)| {
        let mut mixed = blend(a, b, pair.ratio)?;
        for i in NEAREST {
            mixed[i] = nearer[i];
        }
        Ok(mixed)
    });
    mixed.collect()
}
