//! The trees for photos: "bps" for the processor that makes a picture of a raw frame, "still" for the
//! one that finishes it, and what a photo merged from several frames needs.

use super::{
    chromatix::*,
    ipe::{self, Nodes},
    live,
};

#[derive(Clone, Copy, PartialEq)]
pub enum Colours {
    /// The module's calibration applies after the rows are mixed, and there is a row for the flash.
    Flash,
    Separate,
    /// The calibration is in the rows.
    Joined,
    /// A sensor without colour filters.
    Grey,
}

/// `own` is the same as `nodes`, except in merged photos: there `nodes` avoids modules that are switched off.
pub fn bps(
    blob: &Blob,
    nodes: Nodes,
    own: Nodes,
    size: [u32; 2],
    colours: Colours,
    module: Option<&[u16]>,
) -> Result<Value> {
    let root = |name: &str| blob.module(name, nodes(name)?);
    let main = colours == Colours::Flash;

    let recipe = root("demosaic36_bps")?;
    let recipe = first(blob, recipe, 11, "demosaic36", &[DRC, HDR], 96)?[0].slots(4..12)?;
    let [edge, noise, green, others, strength, strength_others, limit, limit_others] = recipe[..] else {
        unreachable!("eight slots")
    };
    let mut demosaic = vec![];
    for value in [strength, strength_others] {
        demosaic.extend((value.abs().min(255.0).round() as u16).to_le_bytes());
    }
    demosaic.extend(((edge * 1024.0).round().clamp(-512.0, 511.0) as i16).to_le_bytes());
    demosaic.extend((noise.abs().min(400.0).round() as u16).to_le_bytes());
    demosaic.extend([green >= 0.5, others >= 1.0, limit >= 1.0, limit_others >= 1.0].map(u8::from));

    let correction = root("cc13_bps")?;
    let factor = correction.u(15)?;
    let row = first(blob, correction, 16, "cc13", &[DRC, HDR, LED], 48)?[0];
    let table = blob.records(row, 32, "mod_cc13_cct_data", 72)?[0];
    if factor > 3 {
        return Err("the colour matrix has unknown steps".into());
    }
    let scale = (128 << factor) as f32;
    let mut matrix = vec![];
    for value in table.floats(16, 9)? {
        matrix.push(ipe::whole(value * scale, -2048, 2047)? as i16);
    }
    for value in table.floats(56, 3)? {
        matrix.push(ipe::whole(value, -4096, 4095)? as i16);
    }
    matrix.extend([factor as i16, 0]);
    if colours == Colours::Grey {
        if matrix != [128, 0, 0, 0, 128, 0, 0, 0, 128, 0, 0, 0, 0, 0] {
            return Err("the depth camera has colours".into());
        }
        // The mean of the four pixels of a square, so that noise gets no colour.
        matrix = [[32, 64, 32], [32, 64, 32], [32, 64, 32]].concat();
        matrix.extend([0; 5]);
    }

    let conversion = root("cst12_bps")?;
    let mut cst = ipe::conversion(conversion)?;
    for (at, low) in [(120, 0), (132, -1024), (52, 0), (64, 0)] {
        cst.extend(ipe::triple(conversion, at, low, 1023)?);
    }
    cst.push(0);
    let bytes = |values: Vec<i16>| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();

    let line = root("linearization34_bps")?;
    let straight = line.u(0)? == 0;
    if main && straight {
        return Err("the tuning leaves the linearization out".into());
    }
    let lin = list(first(blob, line, 15, "linearization34", &[DRC, HDR, LED], 48)?, |row| {
        let tables = list(blob.records(row, 32, "mod_linearization34_cct_data", 304)?, |t| {
            let values = if straight { identity() } else { live::lines(t)? };
            Ok(map([("cct", t.range(0)?.into()), ("v", values.into())]))
        })?;
        Ok(map([("gain", row.range(2)?.into()), ("v", tables)]))
    })?;

    let black = root("bls12_bps")?.sized(136)?;
    let (axis, slot) = if black.u(11)? == 0 { ("lux", 0) } else { ("gain", 2) };
    let mut bls = vec![];
    for row in ipe::rows(blob, black, 15, "bls12", 56)? {
        if row.unlit()? {
            let tables = list(row.tables, |t| Ok(map([("cct", t.range(0)?.into()), ("v", t.slots(2..7)?.into())])))?;
            bls.push(map([(axis, row.branch[3].range(slot)?.into()), ("v", tables)]));
        }
    }

    // The first row counts below its limit, the second one above.
    let curves = gamma(blob, nodes)?;
    let (dark, bright) = (&curves[0], &curves[1.min(curves.len() - 1)]);
    let limits = if curves.len() == 1 { [0.0, 1.0] } else { [dark.0[1], bright.0[0]] };
    let gamma = Value::List(vec![
        map([("lux", [0.0, limits[0]].into()), ("v", dark.1.clone().into())]),
        map([("lux", [limits[1], 65535.0].into()), ("v", bright.1.clone().into())]),
    ]);

    let gtm = list(live::by_drc(blob, root("gtm10_bps")?, 13, "gtm10", 496)?, |(drc, rows)| {
        let rows = list(rows, |r| {
            let values = [r.slots(4..19)?, r.floats(152, 65)?, r.slots(52..62)?].concat();
            Ok(map([("lux", r.range(0)?.into()), ("v", values.into())]))
        })?;
        Ok(map([("drc", drc.range(0)?.into()), ("v", rows)]))
    })?;

    let noise = root("abf40_bps")?.sized(240)?;
    const NOISE: &[(usize, usize)] = &[
        (1, 4),
        (2, 1),
        (65, 1),
        (4, 1),
        (18, 1),
        (4, 2),
        (5, 1),
        (10, 1),
        (5, 2),
        (32, 1),
        (1, 7),
        (42, 1),
        (1, 4),
        (4, 1),
    ];
    let abf = list(live::by_drc(blob, noise, 28, "abf40", 968)?, |(drc, rows)| {
        let rows = list(rows, |r| Ok(map([("gain", r.range(2)?.into()), ("v", ipe::region(r, 32, NOISE)?.into())])))?;
        Ok(map([("drc", drc.range(0)?.into()), ("v", rows)]))
    })?;

    let dots = root("pdpc20_bps")?.sized(168)?;
    let (axis, slot) = if dots.u(10)? == 0 { ("lux", 0) } else { ("gain", 2) };
    let pdpc = list(live::by_drc(blob, dots, 19, "pdpc20", 128)?, |(drc, rows)| {
        let rows = list(rows, |r| Ok(map([(axis, r.range(slot)?.into()), ("v", r.slots(4..16)?.into())])))?;
        Ok(map([("drc", drc.range(0)?.into()), ("v", rows)]))
    })?;

    let green = first(blob, root("gic30_bps")?.sized(184)?, 21, "gic30", &[HDR], 392)?;
    let by_gain = |values: &dyn Fn(&Record) -> Result<Vec<f32>>| {
        list(&green, |r| Ok(map([("gain", r.range(2)?.into()), ("v", values(r)?.into())])))
    };
    for row in &green {
        if row.f(4)? != 1.0 {
            return Err("the tuning leaves the green balance out at some gains".into());
        }
    }

    let shading = live::shading(blob, "lsc34_bps", nodes("lsc34_bps")?)?;
    let lsc = list(shading.rows, |(row, tables)| {
        let tables = list(tables, |t| {
            let mesh = live::mesh(t)?;
            let values: Value = match (colours, module) {
                (Colours::Grey, _) => grey(&mesh).into(),
                (Colours::Joined, Some(module)) => calibrated(&mesh, &shading.golden, module).into(),
                _ => mesh.into(),
            };
            Ok(map([("cct", t.range(0)?.into()), ("v", values)]))
        })?;
        Ok(map([("lux", row.range(0)?.into()), ("v", tables)]))
    })?;

    let mut out = map([
        ("size", size.into()),
        ("demosaic", demosaic.into()),
        ("cc", bytes(matrix).into()),
        ("cst", bytes(cst.into_iter().map(|v| v as i16).collect()).into()),
        ("lin", lin),
        ("bls", bls.into()),
        ("gamma", gamma),
        ("reserve", root("demux13_bps")?.slots(6..10)?.into()),
        ("gtm", gtm),
        ("abf", abf),
        ("abf_anchors", noise.floats(200, 5)?.into()),
        ("pdpc", pdpc),
        ("gic", by_gain(&|r| Ok([r.floats(48, 65)?, r.slots(39..42)?, vec![r.f(44)?]].concat()))?),
        ("gic_scale", by_gain(&|r| r.floats(336, 4))?),
        ("gic_noise", by_gain(&|r| r.slots(5..6))?),
    ]);
    for (name, value) in colour_noise(blob, nodes("hnr10_bps")?)? {
        out.push(name, value);
    }
    out.push("lsc", lsc);
    if !main {
        let mut off = 0u32;
        for (name, bit) in [("linearization34_bps", 5), ("gtm10_bps", 9)] {
            if blob.module(name, own(name)?)?.u(0)? == 0 {
                off |= 1 << bit;
            }
        }
        out.push("off", off);
        let green = blob.module("gic30_bps", own("gic30_bps")?)?;
        out.push("gic_radius", radius(&green.floats(136, 7)?, size)?);
    }
    if main {
        let share = blob.module("lsc34_bps", nodes("lsc34_bps")?)?.slots(14..16)?;
        let row = shading.flash.ok_or("the tuning has no lens shading for the flash")?;
        out.push("lsc_flash", map([("led", share.into()), ("v", row.into())]));
    }
    if let (Colours::Flash | Colours::Separate, Some(module)) = (colours, module) {
        out.push("lsc_module", live::module_gains(&shading.golden, module));
    }
    Ok(out)
}

/// Where the block for linear light is switched off: what goes in comes out, at any eight knees.
fn identity() -> Vec<f32> {
    let knees = (0..8).map(|i| 2048.0 * i as f32);
    let curve: Vec<f32> = knees.clone().chain([0.0]).chain(knees).collect();
    curve.repeat(4)
}

/// The curves of a photo by light: green, blue and red one after the other.
fn gamma(blob: &Blob, nodes: Nodes) -> Result<Vec<([f32; 2], Vec<f32>)>> {
    let root = blob.module("gamma16_bps", nodes("gamma16_bps")?)?;
    let rows = first(blob, root, 15, "gamma16", &[DRC, HDR, LED], 48)?;
    let curves = |row: Record| {
        let table = blob.records(row, 32, "mod_gamma16_cct_data", 32)?[0];
        Ok((row.range(0)?, live::curves(blob, table, &[live::GREEN, live::BLUE, live::RED])?))
    };
    rows.into_iter().map(curves).collect()
}

/// The noise filter of the BPS: its tables, gains, settings, and the distances from the centre for the last ones.
fn colour_noise(blob: &Blob, node: u64) -> Result<[(&'static str, Value); 4]> {
    let root = blob.module("hnr10_bps", node)?.sized(280)?;
    let scale = blob.records(root, 264, "mod_hnr10_total_scale_ratio_data", 32)?[0];
    let branches = live::by_drc(blob, scale, 2, "hnr10", 1088)?;
    let member = |values: &dyn Fn(&Record) -> Result<Vec<f32>>| {
        list(&branches, |(drc, rows)| {
            let rows = list(rows, |r| Ok(map([("gain", r.range(2)?.into()), ("v", values(r)?.into())])))?;
            Ok(map([("drc", drc.range(0)?.into()), ("v", rows)]))
        })
    };
    const TABLES: [(usize, usize); 7] = [(32, 33), (360, 17), (432, 17), (504, 17), (752, 17), (832, 17), (1008, 17)];
    let tables = |r: &Record| Ok(TABLES.iter().map(|(at, n)| r.floats(*at, *n)).collect::<Result<Vec<_>>>()?.concat());
    let settings = |r: &Record| {
        let parts = [21..22, 39..45, 72..73, 90..94, 103..104, 113..124].map(|slots| r.slots(slots));
        Ok([parts.into_iter().collect::<Result<Vec<_>>>()?.concat(), r.floats(176, 7)?].concat())
    };
    Ok([
        ("hnr_lut", member(&tables)?),
        ("hnr_gain", member(&|r| Ok([r.floats(584, 33)?, r.floats(208, 25)?].concat()))?),
        ("hnr_par", member(&settings)?),
        ("hnr_anchors", root.floats(232, 7)?.into()),
    ])
}

fn grey(mesh: &[f32]) -> Vec<f64> {
    let (red, green) = (&mesh[live::MESH..2 * live::MESH], &mesh[2 * live::MESH..3 * live::MESH]);
    red.iter().zip(green).map(|(a, b)| (f64::from(*a) + f64::from(*b)) / 2.0).collect::<Vec<_>>().repeat(4)
}

/// The shading of this module, with one gain for both greens, as the original mixes them.
fn calibrated(mesh: &[f32], golden: &[f32], module: &[u16]) -> Vec<f32> {
    let n = live::MESH;
    let ratio = |i: usize| if module[i] == 0 { 0.0 } else { golden[i] / f32::from(module[i]) };
    let own: Vec<f32> = (0..4 * n).map(|i| mesh[i] * ratio(i)).collect();
    let green: Vec<f32> = (0..n).map(|i| (own[2 * n + i] + own[n + i]) * 0.5).collect();
    [&own[..n], &green, &green, &own[3 * n..]].concat()
}

/// The kernel's struct qcom_icp_bps_gic_radius: the strength of the green balance by the distance from the centre.
fn radius(anchors: &[f32], [width, height]: [u32; 2]) -> Result<Vec<u8>> {
    const WRONG: &str = "the green balance has damaged distances";
    let share = |v: &f32| {
        let part = v / anchors[6];
        (f64::from(part * part * 4095.0) + 0.5) as i64
    };
    let at: Vec<i64> = anchors.iter().map(share).collect();
    let gain: Vec<i64> = (0..7).map(|i| 256 + 16 * i * i).collect();
    let (mut slopes, mut shifts) = (vec![], vec![]);
    for i in 0..6 {
        let (step, rise) = ((at[i + 1] - at[i]).min(1023), gain[i + 1] - gain[i]);
        if step * 1023 < rise {
            return Err(WRONG.into());
        }
        let shift = (step * 1023 / rise).ilog2().min(15);
        slopes.push((rise << shift) / step);
        shifts.push(i64::from(shift));
    }
    let (x, y) = (i64::from(width / 2), i64::from(height / 2));
    let corner = x * x + y * y;
    let down = (0..16).find(|s| corner >> s < 8192).ok_or(WRONG)?;
    let mut out = (corner as u32).to_le_bytes().to_vec();
    let head = [-x, -y, (4095 * 64 / (corner >> down)).min(127), down];
    let knees = at[..6].iter().map(|a| *a.min(&1023));
    for v in head.into_iter().chain(knees).chain(gain[..6].iter().copied()).chain(slopes).chain(shifts) {
        out.extend((v as u16).to_le_bytes());
    }
    Ok(out)
}

/// The records under the first branch: a photo has one exposure and no flash there.
fn first<'a>(
    blob: &Blob<'a>,
    root: Record<'a>,
    slot: usize,
    stem: &str,
    levels: &[Level],
    size: usize,
) -> Result<Vec<Record<'a>>> {
    let (mut at, mut slot) = (root, slot);
    for level in levels {
        at = blob.level(at, slot, stem, level)?[0];
        slot = level.next;
    }
    blob.level(at, slot, stem, &aec(size))
}

/// The members that single and merged photos have in common, by their names.
fn finishing(blob: &Blob, nodes: Nodes, raws: Nodes, flash: bool) -> Result<[(&'static str, Value); 13]> {
    let node = |name: &str| nodes(&format!("{name}_ipe"));
    let curves = list(gamma(blob, raws)?, |(lux, v)| Ok(map([("lux", lux.into()), ("v", v[..65].to_vec().into())])))?;
    let [cst, cv] = ipe::fixed(blob, nodes)?;
    Ok([
        ("anr10", ipe::anr10(blob, node("anr10")?)?),
        ("tf10", ipe::tf10(blob, node("tf10")?)?),
        ("asf30", ipe::asf30(blob, node("asf30")?)?),
        ("ltm13", ipe::ltm13(blob, node("ltm13")?)?),
        ("cc13", ipe::cc13(blob, node("cc13")?, flash)?),
        ("gamma15", ipe::gamma15(blob, node("gamma15")?)?),
        ("cs20", ipe::cs20(blob, node("cs20")?)?),
        ("tdl10", ipe::tdl10(blob, node("tdl10")?, flash)?),
        ("ltm_gamma", curves),
        ("gra", ipe::grain(blob, node("gra10")?)?),
        ("cst", cst),
        ("cv", cv),
        ("stages", ipe::stages(blob, nodes)?.into()),
    ])
}

pub fn still(blob: &Blob, nodes: Nodes, flash: bool) -> Result<Value> {
    Ok(map(finishing(blob, nodes, nodes, flash)?))
}

/// Single photos of Samsung's camera app.
const PHOTO: Selectors = [1, 1, 5, 0, 0, 0];

pub fn merged(
    blob: &Blob,
    size: [u32; 2],
    colours: Colours,
    module: Option<&[u16]>,
) -> Result<[(&'static str, Value); 3]> {
    // Sensor mode and use case of a photo, then what stock calls blend (7) and postfilter (8), then the processor.
    let step = |feature: u32, processor| {
        let feature = 3 | (feature << 16);
        blob.nested(&[(1 | (1 << 16), 0), (2 | (1 << 16), 0), (feature, 0), (feature, processor)])
    };
    let (raws, filters, after, last) = (step(7, 1)?, step(7, 3)?, step(8, 1)?, step(8, 3)?);
    // A block that a step switches off keeps the tables of single photos: the job leaves it out.
    let active = |name: &str, step: u64| {
        let near = blob.nearest(name, step)?;
        let switch = usize::from(name == "pdpc20_bps");
        if blob.module(name, near)?.u(switch)? == 1 {
            Ok(near)
        } else {
            blob.node(name, PHOTO)
        }
    };
    let own = |name: &str| blob.nearest(name, raws);
    let nodes = |name: &str| match name {
        "lsc34_bps" => blob.node(name, PHOTO),
        // One noise filter runs, after the merge.
        "hnr10_bps" => active(name, after),
        "bls12_bps" | "gic30_bps" | "pdpc20_bps" | "gtm10_bps" | "abf40_bps" => active(name, raws),
        _ => own(name),
    };
    let mut picture = bps(blob, &nodes, &own, size, colours, module)?;
    let curves = list(gamma(blob, &own)?, |(lux, v)| Ok(map([("lux", lux.into()), ("v", v.into())])))?;
    *picture.get_mut("gamma").expect("bps makes it") = curves;

    let anr = ipe::anr10(blob, filters)?;
    let mut noise = map([("anr10", anr.clone()), ("tf10", ipe::tf10(blob, filters)?), ("input_ica", taps().into())]);
    if let Some(anr) = ten_bits(anr)? {
        noise.push("anr10_merge", anr);
    }

    let finish = |name: &str| blob.nearest(name, last);
    let mut parts = finishing(blob, &finish, &own, false)?;
    for (name, value) in &mut parts {
        if matches!(*name, "cc13" | "tdl10") {
            unlit(value);
        }
    }
    // Only so that the file is the same as from the first exporter.
    const ORDER: [&str; 13] = [
        "gamma15",
        "cs20",
        "asf30",
        "anr10",
        "tf10",
        "ltm13",
        "cc13",
        "tdl10",
        "ltm_gamma",
        "cst",
        "cv",
        "stages",
        "gra",
    ];
    parts.sort_by_key(|(name, _)| ORDER.iter().position(|o| o == name));
    Ok([("raws", map([("bps", picture)])), ("noise", noise), ("final", map([("still", map(parts))]))])
}

fn unlit(table: &mut Value) {
    if let Some(Value::List(regions)) = table.get_mut("regions") {
        regions.retain_mut(|r| r.get_mut("selection").and_then(|s| s.get_mut("led_index")) == Some(&mut Value::Int(0)));
    }
}

/// The merging filter works on 10 bits, and parfocal's only knows 8: it divides the limits of
/// saturation by four. None if no filter by colour uses them.
fn ten_bits(mut anr: Value) -> Result<Option<Value>> {
    const SATURATION: std::ops::Range<usize> = 234..244;
    let mut by_colour = vec![];
    if let Some(Value::List(passes)) = anr.get_mut("reserve") {
        for pass in passes {
            let on = pass.get_mut("fields").and_then(|f| f.get_mut("cnr/enable_cnr"));
            by_colour.push(on != Some(&mut Value::Int(0)));
        }
    }
    let (mut used, mut first) = (false, [const { None }; 4]);
    let Some(Value::List(regions)) = anr.get_mut("regions") else { return Ok(None) };
    for region in regions {
        let Some(Value::List(passes)) = region.get_mut("passes") else { continue };
        for ((pass, by_colour), first) in passes.iter_mut().zip(&by_colour).zip(&mut first) {
            let Some(Value::List(values)) = pass.get_mut("values") else { continue };
            let limits = &mut values[SATURATION];
            if *by_colour {
                used |= limits.iter().any(|v| *v != Value::Float(0.0));
                if first.get_or_insert_with(|| limits.to_vec()) != limits {
                    return Err("the limits of saturation depend on the light".into());
                }
            }
            for value in limits {
                if let Value::Float(v) = value {
                    *v *= 4.0;
                }
            }
        }
    }
    Ok(used.then_some(anr))
}

/// The scaler in front of the filters: no margin, 8 bits, and the taps of a Catmull-Rom curve in
/// steps of 1/4096, for 16 positions between two pixels. Tables one and two keep the middle first.
fn taps() -> Vec<u32> {
    let tap = |i: u32, t: f64| {
        let v = match i {
            0 => -0.5 * t.powi(3) + t.powi(2) - 0.5 * t,
            1 => 1.5 * t.powi(3) - 2.5 * t.powi(2) + 1.0,
            _ => -1.5 * t.powi(3) + 2.0 * t.powi(2) + 0.5 * t,
        };
        (v * 4096.0).round() as i32 as u32 & 0xffff
    };
    let mut out = vec![0, 1, 0, 512, 512, 1];
    for table in 0..3 {
        let value = |k: u32| match (table, k) {
            (1, 0) => tap(1, 0.5),
            (2, 0) => tap(0, 0.5),
            _ => tap(table, f64::from(k) / 32.0),
        };
        out.extend((0..16).step_by(2).map(|k| value(k) | (value(k + 1) << 16)));
    }
    out
}

pub fn single(blob: &Blob, mut size: [u32; 2], full: bool, colours: Colours, module: Option<&[u16]>) -> Result<Value> {
    let mut case = PHOTO;
    if full {
        // The sensor mode that stock calls default: all pixels.
        case[0] = 0;
        size = size.map(|v| v * 2);
    }
    let nodes = |name: &str| blob.node(name, case);
    let picture = bps(blob, &nodes, &nodes, size, colours, module)?;
    Ok(map([("bps", picture), ("still", still(blob, &nodes, colours == Colours::Flash)?)]))
}
