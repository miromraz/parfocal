//! The tree for a stream: the first image processor (IFE) and the members for the second one.

use super::{chromatix::*, ipe};

const CHANNELS: usize = 4;
pub const MESH: usize = 17 * 13;

/// The gains of a lens shading table: red, green beside red, green beside blue, blue.
pub fn mesh(table: Record) -> Result<Vec<f32>> {
    table.sized(3568)?;
    (0..CHANNELS).map(|c| table.floats(16 + 888 * c, MESH)).collect::<Result<Vec<_>>>().map(|c| c.concat())
}

pub struct Shading<'a> {
    /// The row without flash, by light, with its tables by colour temperature.
    pub rows: Vec<Rows<'a>>,
    /// Of the module that the manufacturer tuned with.
    pub golden: Vec<f32>,
    /// The row for the flash, if any.
    pub flash: Option<Vec<f32>>,
}

pub fn shading<'a>(blob: &Blob<'a>, module: &str, node: u64) -> Result<Shading<'a>> {
    let root = blob.module(module, node)?.sized(160)?;
    let golden = mesh(blob.records(root, 144, "mod_lsc34_golden_cct_data", 3568)?[0])?;
    let (mut at, mut slot) = (root, 16);
    for level in [LENS, DRC, HDR] {
        at = blob.level(at, slot, "lsc34", &level)?[0];
        slot = level.next;
    }
    let lights = blob.level(at, slot, "lsc34", &LED)?;
    let tables = |light: Record| {
        let rows = blob.level(light, LED.next, "lsc34", &aec(48))?;
        rows.into_iter().map(|r| Ok((r, blob.level(r, 4, "lsc34", &cct(3568))?))).collect::<Result<Vec<_>>>()
    };
    let flash = match lights.get(1) {
        Some(light) => Some(mesh(tables(*light)?[0].1[0])?),
        None => None,
    };
    Ok(Shading { rows: tables(lights[0])?, golden, flash })
}

/// How much more this camera module has to be lit up than the one that the tuning is for.
pub fn module_gains(golden: &[f32], module: &[u16]) -> Value {
    golden.iter().zip(module).map(|(g, m)| if *m == 0 { 0.0 } else { g / f32::from(*m) }).collect::<Vec<_>>().into()
}

type Rows<'a> = (Record<'a>, Vec<Record<'a>>);

/// Rows under each strength of the local tone curve, for one exposure: the first branch of that level.
pub fn by_drc<'a>(blob: &Blob<'a>, root: Record, slot: usize, stem: &str, size: usize) -> Result<Vec<Rows<'a>>> {
    let rows = |drc| {
        let hdr = blob.level(drc, DRC.next, stem, &HDR)?[0];
        Ok((drc, blob.level(hdr, HDR.next, stem, &aec(size))?))
    };
    blob.level(root, slot, stem, &DRC)?.into_iter().map(rows).collect()
}

/// The four knees and lines of a linearization table.
pub fn lines(table: Record) -> Result<Vec<f32>> {
    (0..CHANNELS).map(|c| table.floats(16 + 72 * c, 17)).collect::<Result<Vec<_>>>().map(|c| c.concat())
}

/// The curves of a gamma table in the order `colours`.
pub fn curves(blob: &Blob, table: Record, colours: &[u64]) -> Result<Vec<f32>> {
    let channels = blob.records(table, 16, "mod_gamma16_channel_data", 272)?;
    let mut out = vec![];
    for colour in colours {
        let mut fits = vec![];
        for channel in &channels {
            if channel.u(0)? == *colour {
                fits.push(channel);
            }
        }
        out.extend(fits.last().ok_or("a curve is missing")?.floats(8, 65)?);
    }
    Ok(out)
}

pub const GREEN: u64 = 0;
pub const BLUE: u64 = 1;
pub const RED: u64 = 2;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Main,
    Other,
    /// The depth camera. Its viewfinder gets along without shading and grain.
    Grey,
}

fn ife(blob: &Blob, case: Selectors, size: [u32; 2], module: Option<&[u16]>, kind: Kind) -> Result<Value> {
    let root = |name: &str| blob.module(name, blob.node(name, case)?);
    let demux = root("demux13_ife")?;
    if demux.slots(6..10)? != [1.0; 4] {
        return Err("the tuning uses gains that parfocal does not know".into());
    }

    let black = root("bls12_ife")?.sized(136)?;
    let axis = if black.u(11)? == 0 { "lux" } else { "gain" };
    let trigger = |root: Record| Ok::<usize, String>(if root.u(11)? == 0 { 0 } else { 2 });
    let mut bls = vec![];
    for row in ipe::rows(blob, black, 15, "bls12", 56)?.iter() {
        if row.unlit()? {
            let [table] = row.tables[..] else {
                return Err("the black level depends on the colour of the light".into());
            };
            bls.push(map([(axis, row.branch[3].range(trigger(black)?)?.into()), ("v", table.slots(2..7)?.into())]));
        }
    }
    let line = root("linearization33_ife")?.sized(136)?;
    let mut linear = vec![];
    for row in ipe::rows(blob, line, 15, "linearization33", 304)? {
        if row.unlit()? {
            let tables = list(row.tables, |t| Ok(map([("cct", t.range(0)?.into()), ("v", lines(t)?.into())])))?;
            linear.push(map([("gain", row.branch[3].range(2)?.into()), ("cct", tables)]));
        }
    }

    let defects = &by_drc(blob, root("bpcbcc50_ife")?, 18, "bpcbcc50", 96)?[0].1;
    let bpc = list(defects, |r| Ok(map([("gain", r.range(2)?.into()), ("v", r.slots(4..12)?.into())])))?;

    let noise = root("abf34_ife")?;
    let abf = list(by_drc(blob, noise, 23, "abf34", 472)?, |(drc, rows)| {
        let rows = list(rows, |r| {
            let values = ipe::region(r, 32, &[(1, 7), (65, 1), (6, 1), (4, 1), (1, 2), (2, 2), (10, 1), (1, 1)])?;
            Ok(map([("gain", r.range(2)?.into()), ("v", values.into())]))
        })?;
        Ok(map([("drc", drc.range(0)?.into()), ("rows", rows)]))
    })?;

    let tone = root("gtm10_ife")?;
    let gtm = list(by_drc(blob, tone, 13, "gtm10", 496)?, |(drc, rows)| {
        let rows = list(rows, |r| {
            let mut values = r.floats(152, 65)?;
            values.push(r.f(52)?);
            Ok(map([("lux", r.range(0)?.into()), ("v", values.into())]))
        })?;
        Ok(map([("drc", drc.range(0)?.into()), ("rows", rows)]))
    })?;

    let mut gamma = vec![];
    for row in ipe::rows(blob, root("gamma16_ife")?, 15, "gamma16", 32)? {
        if row.unlit()? {
            let tables = list(row.tables, |t| {
                Ok(map([("cct", t.range(0)?.into()), ("v", curves(blob, t, &[RED, GREEN, BLUE])?.into())]))
            })?;
            gamma.push(map([("lux", row.branch[3].range(0)?.into()), ("cct", tables)]));
        }
    }

    let shading = shading(blob, "lsc34_ife", blob.node("lsc34_ife", case)?)?;
    let lsc = list(shading.rows, |(row, tables)| {
        let tables = list(tables, |t| Ok(map([("cct", t.range(0)?.into()), ("v", mesh(t)?.into())])))?;
        Ok(map([("lux", row.range(0)?.into()), ("v", tables)]))
    })?;

    let mut members = vec![
        ("size", size.into()),
        ("anchors", noise.floats(160, 5)?.into()),
        ("bls", bls.into()),
        ("bpc", bpc),
        ("abf", abf),
        ("gamma", gamma.into()),
    ];
    if line.u(0)? != 0 {
        if trigger(line)? == 0 {
            return Err("the linearization depends on the light instead of the gain".into());
        }
        members.push(("linear", linear.into()));
    }
    if tone.u(0)? != 0 {
        members.push(("gtm", gtm));
    }
    if kind == Kind::Main {
        // Only so that the file is the same as from the first exporter.
        let order = ["bls", "linear", "bpc", "abf", "gtm", "gamma", "anchors", "size"];
        members.sort_by_key(|(name, _)| order.iter().position(|o| o == name));
    }
    if kind != Kind::Grey {
        members.push(("lsc", lsc));
    }
    if let Some(module) = module {
        members.push(("lsc_module", module_gains(&shading.golden, module)));
    }
    Ok(Value::Map(members.into_iter().map(|(name, value)| (name.into(), value)).collect()))
}

/// `second` has the use case for the second image processor.
pub fn export(
    blob: &Blob,
    case: Selectors,
    second: Selectors,
    size: [u32; 2],
    module: Option<&[u16]>,
    kind: Kind,
) -> Result<Value> {
    let node = |module: &str| blob.node(module, second);
    let tone = blob.module("gamma16_ife", blob.node("gamma16_ife", second)?)?;
    let first = ipe::rows(blob, tone, 15, "gamma16", 32)?[0].tables[0];
    let curve = blob.records(first, 16, "mod_gamma16_channel_data", 272)?[0].floats(8, 65)?;
    let [cst, cv] = ipe::fixed(blob, &node)?;
    let mut out = map([
        ("cc13", ipe::cc13(blob, node("cc13_ipe")?, false)?),
        ("gamma15", ipe::gamma15(blob, node("gamma15_ipe")?)?),
        ("cs20", ipe::cs20(blob, node("cs20_ipe")?)?),
        ("tdl10", ipe::tdl10(blob, node("tdl10_ipe")?, false)?),
        ("anr10", ipe::anr10(blob, node("anr10_ipe")?)?),
        ("tf10", ipe::tf10(blob, node("tf10_ipe")?)?),
        ("ltm13", ipe::ltm13(blob, node("ltm13_ipe")?)?),
        ("asf30", ipe::asf30(blob, node("asf30_ipe")?)?),
        ("ltm_gamma", curve.into()),
        ("cst", cst),
        ("cv", cv),
        ("gra", vec![0u32; 102].into()),
        ("ife", ife(blob, case, size, module, kind)?),
    ]);
    if kind == Kind::Grey {
        return Ok(out);
    }
    let stages = ipe::stages(blob, &node)?;
    out.push("stages", stages);
    if (stages >> 10) & 1 != 0 {
        out.push("grain", ipe::grain(blob, node("gra10_ipe")?)?);
    }
    Ok(out)
}
