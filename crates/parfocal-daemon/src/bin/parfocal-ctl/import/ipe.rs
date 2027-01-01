//! What `parfocal_pipeline::stock` needs for the second image processor (IPE) and for its photo blocks.

use super::chromatix::*;

/// The module's node for a use case or for one step of a merged photo.
pub type Nodes<'a> = &'a dyn Fn(&str) -> Result<u64>;

/// The names of the switches of the noise filter, and how many numbers each has. From the
/// manufacturer's public schema anr_1_0_0.
const ANR_SWITCHES: &[(&str, usize)] = &[
    ("top/enable_luma_noise_reduction_pass", 1),
    ("top/enable_chroma_noise_reduction_pass", 1),
    ("power_control/enable_chroma_filter_extension", 1),
    ("power_control/enable_luma_smoothing_treatment_and_peak_treatment", 1),
    ("power_control/enable_chroma_smoothing_treatment_and_peak_treatment", 1),
    ("power_control/enable_luma_chroma_filter_all_thresholds_per_uv", 1),
    ("power_control/enable_luma_chroma_filter_uv_thresholds_per_yuv", 1),
    ("power_control/enable_luma_filter_uv_thresholds", 1),
    ("luma_filter_config/filter_decision_mode", 1),
    ("luma_filter_config/filter_enable_external_derivatives", 1),
    ("luma_filter_config/dcind_decision_mode", 1),
    ("luma_filter_config/dcind_enable_external_derivatives", 1),
    ("luma_filter_config/enable_use_second_derivative_for_luma_3x3", 1),
    ("chroma_filter_config/filter_decision_mode", 1),
    ("chroma_filter_config/dcind_decision_mode", 1),
    ("luma_filter_kernel/kernel_definition_mode", 1),
    ("luma_filter_kernel/manual_edge_kernel_complement_mode", 1),
    ("luma_filter_kernel/manual_flat_kernel_complement_mode", 1),
    ("luma_peak_management/enable_luma_peak_management", 1),
    ("chroma_peak_management/enable_chroma_peak_management", 1),
    ("inter_length_output_indication/luma_neighbours_impact_enable", 1),
    ("inter_length_output_indication/chroma_neighbours_impact_enable", 1),
    ("grey_treatment/enable_grey_treatment_thr_modification", 1),
    ("grey_treatment/enable_grey_treatment_isotropic_filter_blend", 1),
    ("chroma_filter_extension/enable_chroma_filter_extension_median", 1),
    ("chroma_filter_extension/enable_chroma_filter_extension_bilateral", 1),
    ("luma_smoothing_treatment/enable_luma_edge_smoothing", 1),
    ("luma_smoothing_treatment/enable_luma_transition_smoothing", 1),
    ("chroma_smoothing_treatment/enable_chroma_edge_smoothing", 1),
    ("chroma_smoothing_treatment/enable_chroma_transition_smoothing", 1),
    ("lnr/enable_lnr", 1),
    ("lnr/use_luts_from_full_pass_configuration", 1),
    ("cnr/enable_cnr", 1),
    ("cnr/input_select", 1),
    ("cnr/number_of_colors", 1),
    ("cnr/detect_chromaticity_calc_mode", 5),
    ("cnr/detect_color0_saturation_mode", 1),
    ("cnr/detect_color0_external_enable", 1),
    ("cnr/face_detection_dependency", 5),
    ("cnr/face_detection_boundary", 1),
    ("cnr/face_detection_transition", 1),
    ("luma_filter_detection_thresholds/control_per_uv_limit", 1),
    ("chroma_filter_detection_thresholds/control_per_uv_limit", 1),
    ("dcblend1/enable_dcblend1_chroma", 1),
    ("dcblend2/enable_dcblend2_luma", 1),
    ("dcblend2/enable_dcblend2_chroma", 1),
    ("dithering/dithering_y_en", 1),
    ("dithering/dithering_c_en", 1),
];

/// The same for the filter over time, schema tf_1_0_0.
const TF_SWITCHES: &[(&str, usize)] = &[
    ("blending_mode", 1),
    ("is_anr_strength_blender_mode", 1),
    ("disable_luma_ghost_detection", 1),
    ("disable_chroma_ghost_detection", 1),
    ("enable_lnr", 1),
    ("noise_params_y_uv_limit", 1),
    ("noise_params_cb_uv_limit", 1),
    ("noise_params_cr_uv_limit", 1),
    ("use_anr_for_decisions_y", 1),
    ("use_anr_for_decisions_c", 1),
    ("enable_noise_est_by_luma", 1),
    ("enable_noise_est_by_chroma", 1),
    ("padding_by_reflection_override", 1),
    ("padding_by_reflection", 1),
    ("morph_erode_en", 1),
    ("morph_dilate_en", 1),
    ("smear_inputs_for_decisions", 1),
    ("indications_premultiply_factor", 1),
    ("invert_temporal_blending_weights", 1),
];

/// How many numbers the fields of a region have: (length, fields in a row).
type Shape = &'static [(usize, usize)];

const ANR_REGION: Shape = &[
    (1, 133),
    (17, 5),
    (1, 6),
    (5, 6),
    (1, 4),
    (5, 2),
    (1, 1),
    (5, 10),
    (1, 4),
    (5, 3),
    (17, 1),
    (8, 1),
    (1, 12),
    (17, 1),
    (8, 1),
    (1, 6),
    (17, 1),
    (8, 1),
    (1, 6),
    (17, 1),
    (8, 1),
    (1, 4),
    (17, 1),
    (8, 1),
    (1, 6),
    (17, 1),
    (8, 1),
    (1, 6),
    (5, 1),
    (6, 1),
];
const TF_REGION: Shape = &[
    (1, 1),
    (17, 1),
    (8, 1),
    (1, 2),
    (17, 1),
    (8, 1),
    (1, 2),
    (17, 1),
    (8, 1),
    (1, 9),
    (9, 4),
    (1, 3),
    (16, 2),
    (1, 4),
    (9, 4),
    (1, 4),
    (9, 4),
    (1, 40),
];
const LTM_REGION: Shape = &[(65, 2), (17, 2), (1, 15)];

/// All numbers of a region, one after the other. The record has to end with the last one.
pub fn region(record: Record, mut at: usize, shape: &[(usize, usize)]) -> Result<Vec<f32>> {
    let mut out = vec![];
    for (length, fields) in shape {
        for _ in 0..*fields {
            out.extend(if *length == 1 { vec![record.f(at / 8)?] } else { record.floats(at, *length)? });
            at += (length * 4).next_multiple_of(8);
        }
    }
    record.sized(at)?;
    Ok(out)
}

fn axis(slot: u64) -> Result<&'static str> {
    match slot {
        0 => Ok("lux_index"),
        1 => Ok("real_gain"),
        _ => Err("unknown trigger of a table".into()),
    }
}

/// The module of `node` with the facts that its tables share.
fn colour_root<'a>(blob: &Blob<'a>, module: &str, node: u64) -> Result<(Record<'a>, Value)> {
    let root = blob.module(module, node)?;
    let start = [
        ("enable_raw", root.u(0)?.into()),
        ("mode_path", blob.mode_path(node)?),
        ("control_slots_raw", root.words(6..13)?.into()),
    ];
    Ok((root, map(start)))
}

const TO_ROW: &[Level] = &[DRC, HDR, LED, aec(48)];

/// Rows by light or gain, each with its tables by colour temperature.
pub fn rows<'a>(blob: &Blob<'a>, root: Record<'a>, slot: usize, stem: &str, size: usize) -> Result<Vec<Row<'a>>> {
    let branches = blob.branches(root, slot, stem, TO_ROW)?;
    let row = |branch: Vec<Record<'a>>| {
        let tables = blob.records(branch[3], 32, &format!("mod_{stem}_cct_data"), size)?;
        Ok(Row { branch, tables })
    };
    branches.into_iter().map(row).collect()
}

pub struct Row<'a> {
    /// Of the strength of the local tone curve, two exposures, flash, and light or gain.
    pub branch: Vec<Record<'a>>,
    pub tables: Vec<Record<'a>>,
}

impl Row<'_> {
    pub fn unlit(&self) -> Result<bool> {
        Ok(self.branch[2].u(0)? == 0)
    }
}

pub fn cc13(blob: &Blob, node: u64, flash_share: bool) -> Result<Value> {
    let (root, mut out) = colour_root(blob, "cc13_ipe", node)?;
    root.sized(144)?;
    let table = |t: Record| {
        Ok(map([
            ("cct", t.range(0)?.into()),
            ("rgb_row_major", t.floats(16, 9)?.into()),
            ("offsets_rgb", t.floats(56, 3)?.into()),
        ]))
    };
    let regions = list(rows(blob, root, 16, "cc13", 72)?, |row| {
        Ok(map([("selection", selection(TO_ROW, &row.branch)?), ("tables", list(row.tables, table)?)]))
    })?;
    out.push("regions", regions);
    out.push("aec_exp_control", axis(root.u(11)?)?);
    out.push("hdr_control_raw", root.u(12)?);
    out.push("reserve_q_factor", root.u(15)?);
    if flash_share {
        out.push("led", root.slots(13..15)?);
    }
    Ok(out)
}

pub fn gamma15(blob: &Blob, node: u64) -> Result<Value> {
    let (root, mut out) = colour_root(blob, "gamma15_ipe", node)?;
    root.sized(136)?;
    let channel = |c: Record| {
        let code = c.u(0)?;
        let name = ["g", "b", "r"].get(code as usize).ok_or("unknown colour of a curve")?;
        let values = c.floats(8, 257)?.into();
        Ok(map([("channel_code", code.into()), ("channel", (*name).into()), ("table_257", values)]))
    };
    let table = |t: Record| {
        let channels = blob.records(t, 16, "mod_gamma15_channel_data", 1040)?;
        Ok(map([("cct", t.range(0)?.into()), ("channels", list(channels, channel)?)]))
    };
    let regions = list(rows(blob, root, 15, "gamma15", 32)?, |row| {
        Ok(map([("selection", selection(TO_ROW, &row.branch)?), ("tables", list(row.tables, table)?)]))
    })?;
    out.push("regions", regions);
    out.push("aec_exp_control", axis(root.u(11)?)?);
    out.push("hdr_control_raw", root.u(12)?);
    Ok(out)
}

pub fn cs20(blob: &Blob, node: u64) -> Result<Value> {
    const LEVELS: &[Level] = &[DRC, HDR, aec(288)];
    let root = blob.module("cs20_ipe", node)?.sized(120)?;
    if root.u(8)? != root.u(9)? {
        return Err("unknown trigger of the colour suppression".into());
    }
    let regions = list(blob.branches(root, 13, "cs20", LEVELS)?, |branch| {
        let table = |i: usize| Ok::<Value, String>(branch[2].floats(32 + 64 * i, 16)?.into());
        let tables = [("y_knee", table(0)?), ("y_weight", table(1)?), ("c_thr_lo", table(2)?), ("c_thr_hi", table(3)?)];
        Ok(map([("selection", selection(LEVELS, &branch)?), ("tables", map(tables))]))
    })?;
    Ok(map([
        ("enable_raw", root.u(0)?.into()),
        ("mode_path", blob.mode_path(node)?),
        ("module_version", root.words(1..4)?.into()),
        ("revision", blob.revision(root, 4)?),
        ("control_variables_raw", root.words(6..9)?.into()),
        ("aec_exp_control", axis(root.u(9)?)?.into()),
        ("hdr_control_raw", root.u(10)?.into()),
        ("luma_q", root.u(11)?.into()),
        ("chroma_q", root.u(12)?.into()),
        ("regions", regions),
    ]))
}

pub fn tdl10(blob: &Blob, node: u64, flash_share: bool) -> Result<Value> {
    let root = blob.module("tdl10_ipe", node)?.sized(336)?;
    let table = |t: Record| {
        Ok(map([
            ("cct", t.range(0)?.into()),
            ("table0_384", t.floats(16, 384)?.into()),
            ("table1_384", t.floats(1552, 384)?.into()),
            ("scalars5", t.slots(386..391)?.into()),
        ]))
    };
    let regions = list(rows(blob, root, 40, "tdl10", 3128)?, |row| {
        Ok(map([("selection", selection(TO_ROW, &row.branch)?), ("tables", list(row.tables, table)?)]))
    })?;
    let mut out = map([
        ("mode_path", blob.mode_path(node)?),
        ("root_slots_raw", root.words(0..40)?.into()),
        ("regions", regions),
    ]);
    if flash_share {
        out.push("led", root.slots(13..15)?);
    }
    Ok(out)
}

/// The filters for noise within a picture (anr10) and between pictures (tf10) have the same form.
struct Filter {
    stem: &'static str,
    root: usize,
    /// Where the triggers, the switches of the passes and the tables are.
    controls: usize,
    switches: usize,
    names: &'static [(&'static str, usize)],
    pass: usize,
    region: Shape,
}

const ANR: Filter = Filter {
    stem: "anr10",
    root: 1856,
    controls: 7,
    switches: 18,
    names: ANR_SWITCHES,
    pass: 3040,
    region: ANR_REGION,
};
const TF: Filter =
    Filter { stem: "tf10", root: 848, controls: 6, switches: 24, names: TF_SWITCHES, pass: 1440, region: TF_REGION };

fn filter(blob: &Blob, node: u64, which: &Filter) -> Result<Value> {
    let Filter { stem, switches, .. } = *which;
    let root = blob.module(&format!("{stem}_ipe"), node)?.sized(which.root)?;
    let length = |count: usize| (count * 4).next_multiple_of(8);
    let size = 8 + which.names.iter().map(|(_, count)| length(*count)).sum::<usize>();
    let word = |at: usize| match u32_at(root.0, at + 4)? {
        0 => u32_at(root.0, at),
        _ => Err("a switch has no padding behind it".into()),
    };

    let mut passes = vec![];
    for pass in 0..4 {
        let mut at = 8 * switches + size * pass;
        if word(at)? as usize != pass {
            return Err("the passes of a noise filter are not in order".into());
        }
        at += 8;
        let mut fields = vec![];
        for (name, count) in which.names {
            let value = match count {
                1 => word(at)?.into(),
                _ => (0..*count).map(|i| u32_at(root.0, at + 4 * i)).collect::<Result<Vec<_>>>()?.into(),
            };
            fields.push((name.to_string(), value));
            at += length(*count);
        }
        passes.push(map([("pass_trigger", (pass as u64).into()), ("fields", Value::Map(fields))]));
    }

    let levels = [
        range("lens_posn", &[("lens_position", 0)]),
        range("lens_zoom", &[("lens_zoom", 0)]),
        range("post_scale_ratio", &[("post_scale_ratio", 0)]),
        range("pre_scale_ratio", &[("pre_scale_ratio", 0)]),
        DRC,
        HDR,
        aec(48),
        cct(16 + 4 * (8 + which.pass)),
    ];
    let regions = list(blob.branches(root, switches + 4 * size / 8, stem, &levels)?, |branch| {
        let table = branch[7];
        let passes = list(table.0[16..].chunks_exact(8 + which.pass).enumerate(), |(i, pass)| {
            if u64_at(pass, 0)? != i as u64 {
                return Err("the passes of a noise filter are not in order".into());
            }
            let values = region(Record(&pass[8..]), 0, which.region)?;
            Ok(map([("pass_trigger", (i as u64).into()), ("values", values.into())]))
        })?;
        Ok(map([("selection", selection(&levels, &branch)?), ("passes", passes)]))
    })?;

    let controls = which.controls;
    let mut out = map([("mode_path", blob.mode_path(node)?)]);
    if controls == ANR.controls {
        out.push("enable", root.words(0..2)?);
    } else {
        out.push("enable_raw", root.u(0)?);
    }
    out.push("module_version", root.words(controls - 5..controls - 2)?);
    out.push("revision", blob.revision(root, controls - 2)?);
    out.push("control_variables_raw", root.words(controls..controls + 9)?);
    out.push("aec_exp_control_raw", root.u(controls + 9)?);
    out.push("aec_hdr_control_raw", root.u(controls + 10)?);
    if controls == TF.controls {
        out.push("dynamic_enable_slots_raw", root.words(17..24)?);
    }
    out.push("reserve", passes);
    out.push("regions", regions);
    out.push("aec_exp_control", axis(root.u(controls + 9)?)?);
    Ok(out)
}

pub fn anr10(blob: &Blob, node: u64) -> Result<Value> {
    filter(blob, node, &ANR)
}

pub fn tf10(blob: &Blob, node: u64) -> Result<Value> {
    filter(blob, node, &TF)
}

pub fn ltm13(blob: &Blob, node: u64) -> Result<Value> {
    const LEVELS: &[Level] = &[DRC, HDR, aec(824)];
    // The fields of schema ltm_1_3_0, `u` and `i` for whole numbers.
    const SETTINGS: &[(&str, usize, char)] = &[
        ("ltm_en", 1, 'u'),
        ("data_collect_en", 1, 'u'),
        ("img_process_en", 1, 'u'),
        ("igamma_en", 1, 'u'),
        ("la_en", 1, 'u'),
        ("mask_filter_en", 1, 'u'),
        ("ltm_scale_manual_curve_enable", 1, 'u'),
        ("la_manual_curve_enable", 1, 'u'),
        ("c1", 1, 'f'),
        ("c2", 1, 'f'),
        ("c3", 1, 'f'),
        ("c4", 1, 'f'),
        ("wt", 24, 'u'),
        ("mask_filter_kernel", 6, 'u'),
        ("mask_rect_curve", 65, 'i'),
        ("ltm_curve", 65, 'i'),
        ("lce_thd", 1, 'u'),
        ("r0", 1, 'f'),
        ("r1", 1, 'f'),
    ];
    let root = blob.module("ltm13_ipe", node)?.sized(872)?;
    let (trigger, hdr) = (root.u(9)?, root.u(10)?);
    let hdr = ["exposure_sensitivity_ratio", "exposure_time_ratio", "exposure_gain_ratio"].get(hdr as usize);
    if root.u(8)? != trigger {
        return Err("unknown trigger of the local tone curve".into());
    }
    let (mut settings, mut at) = (vec![], 88);
    for (name, count, kind) in SETTINGS {
        let number = |i: usize| {
            Ok::<Value, String>(match kind {
                'f' => f32_at(root.0, at + 4 * i)?.into(),
                'i' => i64::from(u32_at(root.0, at + 4 * i)? as i32).into(),
                _ => u32_at(root.0, at + 4 * i)?.into(),
            })
        };
        settings.push((name.to_string(), if *count == 1 { number(0)? } else { list(0..*count, number)? }));
        at += (count * 4).next_multiple_of(8);
    }
    let regions = list(blob.branches(root, 107, "ltm13", LEVELS)?, |branch| {
        let values = region(branch[2], 32, LTM_REGION)?;
        Ok(map([("selection", selection(LEVELS, &branch)?), ("values", values.into())]))
    })?;
    Ok(map([
        ("enable", root.u(0)?.into()),
        ("module_version", root.words(1..4)?.into()),
        ("revision", blob.revision(root, 4)?),
        ("mode_path", blob.mode_path(node)?),
        ("control_variables_raw", root.words(6..9)?.into()),
        ("aec_exp_control", axis(trigger)?.into()),
        ("aec_hdr_control", (*hdr.ok_or("unknown trigger of the local tone curve")?).into()),
        ("reserve", Value::Map(settings)),
        ("regions", regions),
    ]))
}

pub fn asf30(blob: &Blob, node: u64) -> Result<Value> {
    const SCALE: Level = range("total_scale_ratio", &[("total_scale_ratio", 0)]);
    const ROW: Level = Level { name: "aec", size: 4224, next: 0, keys: &[("lux_index", 0), ("real_gain", 2)] };
    const LEVELS: &[Level] = &[SCALE, DRC, HDR, ROW];
    // Where the calculation has a number, where the file has it, how many, and their distance there.
    const SCALARS: [(usize, usize, usize, usize); 7] = [
        (0, 32, 26, 4),
        (1640, 1672, 10, 8),
        (1680, 1752, 18, 4),
        (3288, 3360, 5, 8),
        (3308, 3400, 8, 4),
        (3340, 3432, 15, 8),
        (4048, 4208, 2, 8),
    ];
    const APPENDED: [(usize, usize); 9] =
        [(4060, 0), (4064, 1), (4068, 2), (4088, 23), (4092, 24), (4096, 25), (4100, 26), (4104, 27), (4108, 28)];

    let root = blob.module("asf30_ipe", node)?.sized(248)?;
    let branches = blob.branches(root, 29, "asf30", LEVELS)?;
    let regions = list(&branches, |branch| {
        let row = branch[3];
        let curves = |offsets: &[usize], count| list(offsets, |at| Ok(row.floats(*at, count)?.into()));
        let mut scalars = vec![];
        for (to, from, count, stride) in SCALARS {
            for i in 0..count {
                scalars.push(((to + 4 * i).to_string(), f32_at(row.0, from + stride * i)?.into()));
            }
        }
        let tail = [
            ("contrast", curves(&[3680, 3552], 32)?),
            ("chroma", curves(&[4080, 3952], 32)?),
            ("skin", curves(&[3808, 3880], 17)?),
        ];
        Ok(map([
            ("selection", selection(LEVELS, branch)?),
            ("curves", curves(&[904, 1160, 2592, 2848], 64)?),
            ("activity", curves(&[136, 1824], 64)?),
            ("soft_threshold", curves(&[648, 2336], 64)?),
            ("gain_weight", curves(&[1416, 3104], 64)?),
            ("weight_modulation", curves(&[392, 2080], 64)?),
            ("tail", map(tail)),
            ("scalars", Value::Map(scalars)),
        ]))
    })?;

    // The same rows as a tree of triggers, with the place of each in `regions`.
    let mut leaf = 0u64;
    let tree = list(blob.records(root, 232, "mod_asf30_total_scale_ratio_data", 32)?, |scale| {
        let children = list(blob.records(scale, 16, "mod_asf30_drc_gain_data", 32)?, |drc| {
            let children = list(blob.records(drc, 16, "mod_asf30_hdr_aec_data", 64)?, |hdr| {
                let children = list(blob.records(hdr, 48, "mod_asf30_aec_data", 4224)?, |row| {
                    leaf += 1;
                    Ok(map([("intervals", ranges(&row, &[0, 2])?), ("leaf", (leaf - 1).into())]))
                })?;
                Ok(map([("intervals", ranges(&hdr, &[0, 2, 4])?), ("children", children)]))
            })?;
            Ok(map([("interval", drc.range(0)?.into()), ("children", children)]))
        })?;
        Ok(map([("interval", scale.range(0)?.into()), ("children", children)]))
    })?;
    let appended = APPENDED.iter().map(|(at, slot)| Ok((at.to_string(), root.u(*slot)?.into())));
    Ok(map([
        ("mode_path", blob.mode_path(node)?),
        ("enable_raw", root.words(0..3)?.into()),
        ("aec_exp_control", axis(root.u(12)?)?.into()),
        ("hdr_control_raw", root.u(13)?.into()),
        ("regions", regions),
        ("root_slots_raw", root.words(0..29)?.into()),
        ("appended_raw", Value::Map(appended.collect::<Result<_>>()?)),
        ("radial_anchors", root.floats(168, 4)?.into()),
        ("tree", tree),
    ]))
}

/// Half away from zero, as the original rounds.
pub fn whole(value: f32, low: i32, high: i32) -> Result<i32> {
    let value = value.round();
    if value < low as f32 || value > high as f32 {
        return Err("a fixed value does not fit the hardware".into());
    }
    Ok(value as i32)
}

/// A register value as the kernel takes it, 32 bits without a sign.
fn words(values: &[i32]) -> Value {
    values.iter().map(|v| *v as u32).collect::<Vec<_>>().into()
}

/// The matrix of a colour conversion in steps of 1/1024.
pub fn conversion(root: Record) -> Result<Vec<i32>> {
    Ok(root.floats(80, 9)?.iter().map(|v| (v * 1024.0).round().clamp(-4096.0, 4095.0) as i32).collect())
}

/// Three whole numbers within the limits of their registers.
pub fn triple(root: Record, at: usize, low: i32, high: i32) -> Result<Vec<i32>> {
    (0..3).map(|i| Ok((u32_at(root.0, at + 4 * i)? as i32).clamp(low, high))).collect()
}

/// The controls for colour that do not depend on the light: "cst" and "cv".
pub fn fixed(blob: &Blob, node: Nodes) -> Result<[Value; 2]> {
    let root = blob.module("cst12_ipe", node("cst12_ipe")?)?;
    let mut cst = conversion(root)?;
    for (at, low) in [(136, -1024), (120, 0), (48, 0), (64, 0)] {
        cst.extend(triple(root, at, low, 1023)?);
    }
    let root = blob.module("cv12_ipe", node("cv12_ipe")?)?;
    // Its records for the flash have a name of their own.
    let levels = [DRC, HDR, Level { name: "led", ..LED }, aec(48), cct(0)];
    let [branch] = &blob.branches(root, 15, "cv12", &levels)?[..] else {
        return Err("the colour boost depends on the light".into());
    };
    let table = branch[4];
    let mut cv = vec![];
    for i in 0..14 {
        let value = f32_at(table.0, 16 + 8 * i)?;
        cv.push(match i {
            3 => whole(value * 256.0, -1024, 1023)?,
            12.. => whole(value.trunc(), -4096, 4095)?,
            _ => whole(value * 256.0, -2048, 2047)?,
        });
    }
    Ok([words(&cst), words(&cv)])
}

/// The grain, by gain: its strength and a table for each of Y, Cb and Cr.
pub fn grain(blob: &Blob, node: u64) -> Result<Value> {
    let root = blob.module("gra10_ipe", node)?;
    let scales = blob.records(root, 168, "mod_gra10_pre_scale_ratio_data", 32)?;
    let [scale] = scales[..] else { return Err("the grain depends on the size of the picture".into()) };
    let regions = list(blob.records(scale, 16, "mod_gra10_aec_data", 48)?, |row| {
        let tables = blob.records(row, 32, "mod_gra10_cct_data", 408)?;
        let [table] = tables[..] else { return Err("the grain depends on the colour of the light".into()) };
        let mut values = vec![table.f(2)?];
        values.extend(table.floats(24, 96)?);
        Ok(map([("gain", row.range(2)?.into()), ("v", values.into())]))
    })?;
    Ok(map([("regions", regions), ("dither", root.words(17..19)?.into()), ("seeds", root.words(19..21)?.into())]))
}

/// Which stages of the IPE run, as the kernel's qcom-icp-ipe.h counts them: the tuning can switch
/// three of them off.
pub fn stages(blob: &Blob, node: Nodes) -> Result<u32> {
    let mut on = 0x7ff;
    for (module, bit) in [("tdl10_ipe", 8), ("cs20_ipe", 9), ("gra10_ipe", 10)] {
        if blob.module(module, node(module)?)?.u(0)? == 0 {
            on &= !(1 << bit);
        }
    }
    Ok(on)
}
