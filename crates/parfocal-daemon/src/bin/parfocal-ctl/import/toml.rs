//! The private part of a tuning file: colours and lens shading from stock Android.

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
    }
    for (kelvin, rows) in matrices {
        let rows: Vec<_> = rows.chunks(3).collect();
        add(format_args!("[[colour_matrix]]\ntemperature_k = {kelvin}\nrows = {rows:?}\n"));
    }

    add(format_args!(
        "[lens_shading]\ncolumns = 17\nrows = 13\nr = {red:?}\ngr = {green:?}\ngb = {green:?}\nb = {blue:?}\n"
    ));
    Ok(out)
}

fn decimals(value: f64, places: usize) -> f64 {
    format!("{value:.places$}").parse().expect("a number")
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
