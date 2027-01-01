mod chart;

use crate::{
    capture::{find, open, wait, Found},
    Args, Result,
};
use parfocal_3a::{LensShading, Noise, NoiseModel, Tuning};
use parfocal_pipeline::{FrameControls, PipelineBackend, StreamUse};
use parfocal_v4l2::RawFormat;
use std::{
    array, fs,
    io::{self, Write},
    path::Path,
};

const W: usize = 384;
const H: usize = 288;
type Cell = [f32; 4];
type Field = Vec<Cell>;
type Size = (u32, u32);

fn prompt(text: &str) -> Result<()> {
    eprintln!("{text} Press Enter when ready.");
    if io::stdin().read_line(&mut String::new())? == 0 {
        return Err("calibration cancelled".into());
    }
    Ok(())
}

fn capture(found: &Found, t: &Tuning, relative: f32, dark: bool) -> Result<(f32, Field, Field, Size)> {
    let (mut backend, config, buffers) = open(found, StreamUse::Still { max_pixels: 17_000_000 }, 4)?;
    let f = config.format;
    let size = (f.width, f.height);
    let layout = RawFormat::from_fourcc(f.fourcc).ok_or("calibration needs a raw sensor")?;
    let order = layout.bayer.map_or(0, |b| b as usize);
    if layout.packing.bits() != 10
        || f.width < 2 * W as u32
        || f.height < 2 * H as u32
        || f.stride < layout.packing.line_bytes(f.width)
    {
        return Err("calibration needs a 10-bit raw frame at least 768 by 576".into());
    }
    let state = backend.optional_state()?.ok_or("calibration needs manual exposure and gain controls")?;
    let a = state.analogue_gain;
    let min = if backend.is_generic() { a.min.max(t.gain.code(1.)) } else { a.min };
    let (lo, hi) = t.gain.range((min, a.max)).ok_or("bad gain model")?;
    if dark && hi <= lo {
        return Err("noise measurement needs adjustable analogue gain".into());
    }
    let code = t.gain.code(lo * (hi / lo).powf(relative)).clamp(a.min, a.max);
    let code = a.min + (code - a.min) / a.step.max(1) * a.step.max(1);
    let exp = state.exposure_lines;
    let step = exp.step.max(1);
    let aligned = |n: i32| exp.min + (n.clamp(exp.min, exp.max) - exp.min) / step * step;
    let mut lines = aligned(exp.max / 4);
    let controls = FrameControls {
        analogue_gain: Some(code),
        digital_gain: state.digital_gain.map(|d| d.min),
        exposure_lines: Some(lines),
        ..Default::default()
    };
    for index in 0..buffers.len() {
        let initial = if index == 0 { controls } else { FrameControls::default() };
        backend.queue_request(index as u32, &initial)?;
    }
    backend.start()?;
    let gain = t.gain.gain(backend.sensor_state()?.analogue_gain.value);
    let black = t.black_at(size, gain).ok_or("set the nominal black_level first")?;
    let delay = t.exposure_delay.max(t.gain_delay).unwrap_or(2).max(3) as usize + buffers.len();
    let mut first = None;
    let mut skip = delay;
    for _ in 0..10 * (delay + 2) {
        let frame = wait(&mut backend)?;
        if frame.corrupt || frame.bytes_used < f.stride * f.height {
            return Err("damaged raw frame, try again".into());
        }
        let mut controls = FrameControls::default();
        if skip > 0 {
            skip -= 1
        } else {
            // SAFETY: complete frame, unmapped before requeue.
            let data = unsafe { buffers[frame.index as usize].map() }?;
            let cells: Field = (0..W * H)
                .map(|i| {
                    let x = (i % W * (f.width as usize / 2 - 1) / (W - 1)) * 2;
                    let y = (i / W * (f.height as usize / 2 - 1) / (H - 1)) * 2;
                    array::from_fn(|c| {
                        let p = c ^ order;
                        let j = x + p % 2;
                        let k = (y + p / 2) * f.stride as usize;
                        f32::from(layout.packing.sample(&data[k..], j))
                    })
                })
                .collect();
            drop(data);
            if let Some(before) = first {
                backend.teardown()?;
                return Ok((gain, before, cells, size));
            }
            let mut peaks: Vec<_> = cells.iter().map(|p| (0..4).map(|c| p[c] - black[c]).fold(0., f32::max)).collect();
            let peak = *peaks.select_nth_unstable_by(W * H * 99 / 100, f32::total_cmp).1;
            if dark || (400.0..=790.).contains(&peak) {
                first = Some(cells);
            } else {
                let ratio = if peak >= 935. { 0.25 } else { (600. / peak.max(1.)).min(8.) };
                let next = aligned((lines as f32 * ratio).round() as i32);
                if next == lines {
                    return Err(if peak < 400. {
                        "too dark, add light"
                    } else {
                        "clipped or too bright, reduce the light"
                    }
                    .into());
                }
                lines = next;
                controls.exposure_lines = Some(lines);
                skip = delay;
            }
        }
        backend.queue_request(frame.index, &controls)?;
    }
    Err("exposure did not settle, use a steady light".into())
}

fn pair(a: &[Cell], b: &[Cell]) -> Result<(Cell, f32)> {
    let mut sums = [0.; 4];
    let (mut drift, mut squares, mut rows) = (0f64, 0f64, 0f64);
    for (left, right) in a.chunks_exact(W).zip(b.chunks_exact(W)) {
        let mut row = [0.; 4];
        for (x, y) in left.iter().zip(right) {
            for c in 0..4 {
                sums[c] += f64::from(x[c] + y[c]);
                let d = f64::from(x[c] - y[c]);
                row[c] += d;
                squares += d * d;
            }
        }
        for d in row {
            drift += d;
            rows += (d / W as f64).powi(2);
        }
    }
    let n = a.len() as f64;
    let means = sums.map(|s| (s / (2. * n)) as f32);
    let variance = squares / (8. * n);
    // Opposite bands can cancel in the frame mean. Independent row differences have variance 2σ²/W.
    if (drift / (4. * n)).abs() > 0.1 * variance.sqrt() + 0.1
        || rows / (4 * H) as f64 > 9. * 2. * variance / W as f64 + 0.04
    {
        return Err("brightness or row bands changed between frames, remove flicker".into());
    }
    Ok((means, variance as f32))
}

struct Measurement {
    gain: f32,
    cells: Field,
    variance: f32,
    size: Size,
}

fn field(found: &Found, t: &Tuning, relative: f32) -> Result<Measurement> {
    let (gain, mut a, b, size) = capture(found, t, relative, false)?;
    let (_, variance) = pair(&a, &b)?;
    let black = t.black_at(size, gain).ok_or("set the nominal black_level first")?;
    let mut clipped = 0;
    for (p, q) in a.iter_mut().zip(b) {
        for c in 0..4 {
            clipped += usize::from(p[c] >= 1022. || q[c] >= 1022.);
            p[c] = (p[c] + q[c]) * 0.5 - black[c];
        }
    }
    if clipped > W * H / 1000 {
        return Err("clipped frame, reduce glare or light".into());
    }
    Ok(Measurement { gain, cells: a, variance, size })
}

fn flat(data: &[Cell]) -> Result<(LensShading, [f32; 2])> {
    let (columns, rows) = (17, 13);
    let mut planes: [Vec<f32>; 4] = array::from_fn(|_| Vec::new());
    for i in 0..columns * rows {
        let x = (W - 1) * (i % columns) / (columns - 1);
        let y = (H - 1) * (i / columns) / (rows - 1);
        let (mut sum, mut n) = ([0.; 4], 0.);
        for line in y.saturating_sub(10)..(y + 11).min(H) {
            for p in &data[line * W + x.saturating_sub(10)..line * W + (x + 11).min(W)] {
                for c in 0..4 {
                    sum[c] += p[c]
                }
                n += 1.;
            }
        }
        for c in 0..4 {
            planes[c].push(sum[c] / n)
        }
    }
    let [red, g, h, blue] = planes.each_ref().map(|p| p[p.len() / 2]);
    for plane in &mut planes {
        let centre = plane[plane.len() / 2];
        if centre < 80. {
            return Err("flat too dark in one channel".into());
        }
        for (i, &p) in plane.iter().enumerate() {
            let opposite = plane[plane.len() - 1 - i];
            if !(0.14..=1.12).contains(&(p / centre))
                || (p - opposite).abs() > centre * 0.08
                || (i % columns > 0 && (p - plane[i - 1]).abs() > centre * 0.20)
                || (i >= columns && (p - plane[i - columns]).abs() > centre * 0.20)
            {
                return Err("uneven flat, check for shadows, edges or flicker".into());
            }
        }
        for p in plane {
            *p = (centre / *p).max(1.)
        }
    }
    let [r, gr, gb, b] = planes;
    let green = (g + h) * 0.5;
    Ok((LensShading { columns, rows, r, gr, gb, b }, [green / red, green / blue]))
}

fn dark(a: &[Cell], b: &[Cell], nominal: [u16; 4], earlier: &[Noise]) -> Result<(Cell, f32)> {
    let (black, read) = pair(a, b)?;
    if read <= 0.
        || (0..4).any(|c| {
            (black[c] - f32::from(nominal[c])).abs() > 3. || earlier.iter().any(|n| black[c] > n.black[c] + 1.)
        })
    {
        return Err("dark level off or rising with gain, cover the lens completely".into());
    }
    // A block mean averages 32×32 samples in both frames.
    let limit = (5. * (read / 2048.).sqrt()).max(2.);
    for y in (0..H).step_by(32) {
        for x in (0..W).step_by(32) {
            let mut total = [0.; 4];
            for row in y..y + 32 {
                for i in row * W + x..row * W + x + 32 {
                    for (c, sum) in total.iter_mut().enumerate() {
                        *sum += a[i][c] + b[i][c];
                    }
                }
            }
            if (0..4).any(|c| (total[c] / 2048. - black[c]).abs() > limit) {
                return Err("uneven dark frame, check the lens cover for light leaks".into());
            }
        }
    }
    Ok((black, read))
}

fn noise_text(model: &NoiseModel) -> Result<String> {
    let mut ratios: Vec<_> = model.samples.iter().map(|n| n.shot / n.gain).collect();
    ratios.sort_by(f32::total_cmp);
    let median = ratios[ratios.len() / 2];
    let (w, h) = model.readout;
    let mut text = format!("[noise]\nreadout = [{w}, {h}]\n");
    for &Noise { gain, black, read, shot } in &model.samples {
        if !(1. / 1.3..=1.3).contains(&(shot / gain / median)) {
            return Err(format!(
                "shot noise inconsistent at gain {gain:.2}, check for flicker, light leaks or a gain mode change"
            )
            .into());
        }
        text += &format!("[[noise.samples]]\ngain = {gain:?}\nblack = {black:?}\nread = {read:?}\nshot = {shot:?}\n");
    }
    Ok(text)
}

fn noise(found: &Found, t: &mut Tuning) -> Result<String> {
    let nominal = t.black_level.ok_or("set the nominal black_level first")?;
    prompt("Cover the lens completely with an opaque cap.")?;
    let gains = [0., 0.25, 0.5, 0.75, 1.];
    for step in gains {
        let (gain, a, b, size) = capture(found, t, step, true)?;
        let model = t.noise.get_or_insert_with(|| NoiseModel { readout: size, samples: vec![] });
        if size != model.readout || model.samples.last().is_some_and(|n| gain <= n.gain) {
            return Err("need five distinct gains on one readout".into());
        }
        let (black, read) = dark(&a, &b, nominal, &model.samples)?;
        model.samples.push(Noise { gain, black, read, shot: 0. });
    }
    prompt("Fill the view with evenly lit matte white paper.")?;
    for (i, step) in gains.into_iter().enumerate() {
        let Measurement { gain, cells, variance, size } = field(found, t, step)?;
        flat(&cells)?;
        let signal = cells.iter().flatten().map(|&x| f64::from(x)).sum::<f64>() / (4 * W * H) as f64;
        let model = t.noise.as_mut().unwrap();
        let sample = &mut model.samples[i];
        sample.shot = (variance - sample.read) / signal as f32;
        if size != model.readout || gain != sample.gain || sample.shot <= 0. {
            return Err("unrepeatable readout, gain or no shot noise, repeat both sets".into());
        }
    }
    noise_text(t.noise.as_ref().unwrap())
}

fn shading(s: &LensShading) -> String {
    let mut text = format!("columns = {}\nrows = {}\n", s.columns, s.rows);
    for (key, plane) in [("r", &s.r), ("gr", &s.gr), ("gb", &s.gb), ("b", &s.b)] {
        text += &format!("{key} = {plane:.5?}\n");
    }
    text
}

fn colour(found: &Found, t: &Tuning, mono: bool) -> Result<String> {
    let mut text = String::new();
    for light in ["a warm lamp", "daylight"] {
        prompt(&format!("Fill the view with evenly lit matte white paper under {light}."))?;
        let flat_field = field(found, t, 0.)?;
        let (grid, neutral) = flat(&flat_field.cells)?;
        if mono {
            return Ok(format!("[lens_shading]\n{}", shading(&grid)));
        }
        prompt("Keep the same light. Centre the 24-patch chart, square to the camera.")?;
        let patches = field(found, t, 0.)?;
        if patches.size != flat_field.size {
            return Err("readout changed between flat and chart".into());
        }
        let (gains, matrix) =
            chart::measure(&patches.cells, &grid, neutral, patches.size.0 as f32 / patches.size.1 as f32)?;
        text += &format!(
            "[[calibration]]\ngains = {gains:?}\nmatrix = {matrix:?}\n[calibration.shading]\n{}",
            shading(&grid)
        );
    }
    Ok(text)
}

fn base(original: &str, key: &str) -> Result<String> {
    let start = format!("# parfocal-ctl {key} begin\n");
    let end = format!("# parfocal-ctl {key} end\n");
    if let Some((before, rest)) = original.split_once(&start) {
        let (_, after) = rest.split_once(&end).ok_or("missing calibration end marker")?;
        Ok(format!("{before}{after}"))
    } else {
        Ok(original.to_owned())
    }
}

fn updated(original: &str, key: &str, body: &str) -> Result<String> {
    let text = base(original, key)?;
    let text = format!("{}\n\n# parfocal-ctl {key} begin\n{body}# parfocal-ctl {key} end\n", text.trim_end());
    Tuning::parse(&text)?;
    Ok(text)
}

fn save(path: &Path, command: &str, measure: impl FnOnce(&mut Tuning) -> Result<String>) -> Result<()> {
    let original = fs::read_to_string(path)?;
    let current = Tuning::parse(&original)?;
    if current.bit_depth != 10 || current.black_level.is_none() {
        return Err("calibration needs 10-bit tuning with a nominal black_level".into());
    }
    // Plans taken from stock tuning have no contrast, the public ones do.
    if path.with_extension("tree").exists() || current.exposure.as_ref().is_some_and(|e| e.contrast.is_empty()) {
        return Err("select a writable copy of the public profile with --data, without stock tuning".into());
    }
    if command == "calibrate-shading" && current.calibration.is_some() {
        return Err("calibrate-shading would erase the two-light calibration, use calibrate-colour".into());
    }
    let key = if command == "calibrate-noise" { "noise" } else { "optics" };
    let stripped = base(&original, key)?;
    let mut t = Tuning::parse(&stripped)?;
    let conflict =
        if key == "noise" { t.noise.is_some() } else { t.measured_shading().is_some() || !t.colour_matrix.is_empty() };
    if conflict {
        return Err(
            format!("conflicting {key} settings outside the calibration markers, check {}", path.display()).into()
        );
    }
    let temp = path.with_extension("toml.new");
    let mut f = fs::File::create_new(&temp).map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
    let result = (|| -> Result<()> {
        f.set_permissions(fs::metadata(path)?.permissions())?;
        let body = measure(&mut t)?;
        let text = updated(&original, key, &body)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        if fs::read_to_string(path)? != original {
            return Err("tuning changed during capture".into());
        }
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub fn run(out: &mut impl Write, args: &Args) -> Result<bool> {
    let found = find(args)?;
    let path = &found.resolved.tuning.as_ref().ok_or("provide a base sensor tuning with the gain model first")?.path;
    save(path, &args.command, |t| match args.command.as_str() {
        "calibrate-noise" => noise(&found, t),
        command => colour(&found, t, command == "calibrate-shading"),
    })?;
    writeln!(out, "Updated {}", path.display())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computed_flats_and_temporal_variance() {
        let mut a = vec![[320.; 4]; W * H];
        let mut b = a.clone();
        for (i, p) in b.iter_mut().enumerate() {
            p.fill(if i % 2 == 0 { 318. } else { 322. });
        }
        assert_eq!(pair(&a, &b).unwrap(), ([320.; 4], 2.));
        let (g, _) = flat(&a).unwrap();
        assert_eq!(g.r, vec![1.; 17 * 13]);
        a[..W * 60].fill([100.; 4]);
        assert!(flat(&a).is_err());
        let original = include_str!("../../../../../data/tuning/sony,imx616.toml");
        let body = format!("[lens_shading]\n{}", shading(&g));
        let text = updated(original, "optics", &body).unwrap();
        assert_eq!(updated(&text, "optics", &body).unwrap(), text);
        assert_eq!(Tuning::parse(&text).unwrap().lens_shading, Some(g));
    }

    #[test]
    fn computed_row_flicker_cancels_in_the_frame_mean() {
        let a = vec![[500.; 4]; W * H];
        let mut b = a.clone();
        for (i, p) in b.iter_mut().enumerate() {
            p.fill(if (i / W) % 2 == 0 { 505. } else { 495. });
        }
        assert!(pair(&a, &b).unwrap_err().to_string().contains("flicker"));
    }

    #[test]
    fn computed_dark_leaks() {
        let mut a = vec![[64.; 4]; W * H];
        let mut b = a.clone();
        for (i, p) in b.iter_mut().enumerate() {
            p.fill(if i % 2 == 0 { 63. } else { 65. });
        }
        let nominal = [64; 4];
        let (black, read) = dark(&a, &b, nominal, &[]).unwrap();
        let lower = [Noise { gain: 1., black, read, shot: 0. }];
        for i in 0..W * H {
            a[i][1] += 2.;
            b[i][1] += 2.;
        }
        assert!(dark(&a, &b, nominal, &lower).is_err());
        for i in 0..W * 32 {
            a[i][2] += 4.;
            b[i][2] += 4.;
        }
        assert!(dark(&a, &b, nominal, &[]).unwrap_err().to_string().contains("uneven"));
        for i in 0..W * H {
            a[i][3] += 4.;
            b[i][3] += 4.;
        }
        assert!(dark(&a, &b, nominal, &[]).unwrap_err().to_string().contains("off"));
    }

    #[test]
    fn computed_noise_requires_consistent_shot_slope() {
        let mut model = NoiseModel {
            readout: (2000, 1500),
            samples: [1., 2., 4., 8., 16.]
                .map(|gain| Noise { gain, black: [64.; 4], read: 1., shot: gain * 0.02 })
                .to_vec(),
        };
        let base = include_str!("../../../../../data/tuning/sony,imx616.toml");
        let text = updated(base, "noise", &noise_text(&model).unwrap()).unwrap();
        assert_eq!(Tuning::parse(&text).unwrap().noise.as_ref(), Some(&model));
        for factor in [0.6, 1.4, 2.1, 5.4] {
            model.samples[0].shot = 0.02 * factor;
            assert!(noise_text(&model).is_err());
        }
    }

    #[test]
    fn preflight_and_cancellation_leave_the_profile_alone() {
        let original = include_str!("../../../../../data/tuning/sony,imx616.toml");
        let path = std::env::temp_dir().join(format!("parfocal-preflight-{}.toml", std::process::id()));
        let temp = path.with_extension("toml.new");
        fs::write(&path, original).unwrap();
        fs::write(&temp, "busy").unwrap();
        let command = "calibrate-colour";
        assert!(save(&path, command, |_| panic!("prompted")).is_err());
        assert_eq!(fs::read_to_string(&temp).unwrap(), "busy");
        fs::remove_file(&temp).unwrap();
        assert!(save(&path, command, |_| Err("cancelled".into())).is_err());
        assert!(!temp.exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let (grid, _) = flat(&vec![[300.; 4]; W * H]).unwrap();
        let conflict = format!("{original}\n[lens_shading]\n{}", shading(&grid));
        fs::write(&path, &conflict).unwrap();
        assert!(save(&path, command, |_| panic!("prompted")).unwrap_err().to_string().contains("conflicting"));
        assert_eq!(fs::read_to_string(&path).unwrap(), conflict);
        fs::remove_file(&path).unwrap();
    }
}
