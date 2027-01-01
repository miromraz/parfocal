//! The private part of a tuning file: colours, exposure and lens shading from stock Android.

use super::{chromatix::*, ipe, live, live::MESH, Camera, PREVIEW};
use std::fmt::Write;

const MARK: &str = "\n# From stock Android, private.\n";
const TRIGGER: &str = "shading_light = ";

/// The file without what an earlier import added.
pub fn public(file: &str) -> String {
    let own = file.split(MARK).next().unwrap_or_default();
    own.lines()
        .filter(|l| !l.starts_with(TRIGGER) && !l.starts_with("# Not measured yet"))
        .flat_map(|l| [l, "\n"])
        .collect()
}

pub fn extended(public: &str, blob: &Blob, camera: &Camera) -> Result<String> {
    let colours = camera.indoor.is_some();
    let mut out = String::new();
    let mut add = |text: std::fmt::Arguments| out.write_fmt(text).expect("a string takes everything");
    let shading = live::shading(blob, "lsc34_ife", blob.node("lsc34_ife", PREVIEW)?)?;
    let mesh = live::mesh(shading.rows[0].1[0])?;
    let plane = |c: usize| mesh[c * MESH..][..MESH].iter().map(|v| f64::from(*v));
    let green: Vec<f64> = plane(1).zip(plane(2)).map(|(a, b)| decimals((a + b) / 2.0, 4)).collect();
    let [mut red, mut blue] = [0, 3].map(|c| plane(c).map(|v| decimals(v, 4)).collect::<Vec<_>>());
    if colours {
        let light = blob.module("tintless20_sw", blob.node("tintless20_sw", PREVIEW)?)?;
        let rows = blob.level(light, 17, "tintless20", &HDR)?[0];
        let rows = blob.level(rows, HDR.next, "tintless20", &aec(136))?;
        let limits = if let [dark, bright, ..] = rows[..] { [dark.f(1)?, bright.f(0)?] } else { [0.0; 2] };
        add(format_args!("{TRIGGER}[{}, {}]\n", limits[0], limits[1]));
        // parfocal measures the colours before it corrects the shading. So a grey picture has to
        // have the same mean in all colours there.
        let mean = mean_light(&green, camera.size);
        for plane in [&mut red, &mut blue] {
            let share = mean_light(plane, camera.size) / mean;
            plane.iter_mut().for_each(|v| *v = decimals(*v * share, 4));
        }
    } else {
        (red, blue) = (green.clone(), green.clone());
    }
    add(format_args!("{public}{MARK}"));

    let mut matrices = vec![];
    if let Some(indoor) = camera.indoor {
        let root = blob.module("cc13_ipe", blob.node("cc13_ipe", PREVIEW)?)?;
        for row in ipe::rows(blob, root, 16, "cc13", 72)? {
            let [low, high] = row.branch[3].range(0)?;
            if matrices.is_empty() && row.unlit()? && (low..=high).contains(&indoor) {
                for table in row.tables {
                    let [low, high] = table.range(0)?;
                    let rows = table.floats(16, 9)?.into_iter().map(|v| decimals(v.into(), 4)).collect::<Vec<_>>();
                    matrices.push(((low + high) as u32 / 2, rows));
                }
            }
        }
        if matrices.is_empty() {
            return Err("the tuning has no colours for a lit room".into());
        }
    } else {
        // No colour filters: the mean of the four pixels of a square, so that noise gets no colour.
        matrices.push((5000, [0.25, 0.5, 0.25].repeat(3)));
    }
    for (kelvin, rows) in matrices {
        let rows: Vec<_> = rows.chunks(3).collect();
        add(format_args!("[[colour_matrix]]\ntemperature_k = {kelvin}\nrows = {rows:?}\n"));
    }

    let module = |name: &str| blob.module(name, blob.node(name, PREVIEW)?);
    let plan = blob.records(module("Arbitration")?, 40, "expTables", 0)?[0];
    let mut steps = vec![];
    for step in blob.records(plan, 8, "expKneeEntries", 32)? {
        steps.push((f64::from(step.f(0)?), step.u(1)? as f64, f64::from(step.f(3)?)));
    }
    // The third value is the same light as a number, which shows that the columns are right.
    let light = |(gain, ns, index): &(f64, f64, f64)| (gain * ns).ln() / 1.03f64.ln() - index;
    let first = light(&steps[0]);
    if !steps.iter().all(|s| (light(s) - first).abs() < 0.2) {
        return Err("the tuning has an unknown exposure plan".into());
    }
    let step = |(gain, ns, _): &(f64, f64, f64)| format!("[{}, {}]", digits(*gain, 4), digits(ns / 1000.0, 6));
    let steps: Vec<_> = steps.iter().map(step).collect();
    let zones = blob.records(module("Metering")?, 2224, "luxLumaTargetZone", 24)?;
    let mut brightness = vec![];
    for zone in zones {
        let [low, high, value] = [0, 1, 2].map(|i| zone.f(i).map(f64::from));
        brightness.push([low?, high?, decimals(value? / 255.0, 5)]);
    }
    add(format_args!("[exposure]\nsteps = [{}]\nbrightness = {brightness:?}\n", steps.join(", ")));
    add(format_args!(
        "[lens_shading]\ncolumns = 17\nrows = 13\nr = {red:?}\ngr = {green:?}\ngb = {green:?}\nb = {blue:?}\n"
    ));
    Ok(out)
}

fn decimals(value: f64, places: usize) -> f64 {
    format!("{value:.places$}").parse().expect("a number")
}

fn digits(value: f64, count: usize) -> f64 {
    format!("{value:.*e}", count - 1).parse().expect("a number")
}

/// How much of even light is left behind a lens with this mesh of gains, which are mixed by their logarithm.
fn mean_light(mesh: &[f64], [width, height]: [u32; 2]) -> f64 {
    let logs: Vec<f64> = mesh.iter().map(|v| v.log2()).collect();
    // Where in the mesh each pixel is.
    let places = |pixels: u32, cells: usize| {
        let place = move |i| (f64::from(i) + 0.5) / f64::from(pixels) * cells as f64;
        (0..pixels).map(move |i| (place(i) as usize, place(i).fract()))
    };
    let mut sum = 0.0;
    for (row, down) in places(height, 12) {
        let line: [f64; 17] = std::array::from_fn(|x| {
            let [above, below] = [row, row + 1].map(|r| logs[r * 17 + x]);
            above + (below - above) * down
        });
        sum += places(width, 16).map(|(x, share)| (-(line[x] + (line[x + 1] - line[x]) * share)).exp2()).sum::<f64>();
    }
    sum / f64::from(width * height)
}
