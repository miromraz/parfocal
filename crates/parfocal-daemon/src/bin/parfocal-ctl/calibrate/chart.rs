use super::{array, Cell, LensShading, Result, H, W};

type Rgb = [f32; 3];
type Fit = ([f32; 2], [Rgb; 3]);

// ColorChecker Classic, X-Rite reference, sRGB D65 (8-bit).
fn reference() -> [Rgb; 24] {
    [
        [115, 82, 68],
        [194, 150, 130],
        [98, 122, 157],
        [87, 108, 67],
        [133, 128, 177],
        [103, 189, 170],
        [214, 126, 44],
        [80, 91, 166],
        [193, 90, 99],
        [94, 60, 108],
        [157, 188, 64],
        [224, 163, 46],
        [56, 61, 150],
        [70, 148, 73],
        [175, 54, 60],
        [231, 199, 31],
        [187, 86, 149],
        [8, 133, 161],
        [243, 243, 242],
        [200, 200, 200],
        [160, 160, 160],
        [122, 122, 121],
        [85, 85, 85],
        [52, 52, 52],
    ]
    .map(|p: [u8; 3]| {
        p.map(|v| {
            let x = f32::from(v) / 255.;
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        })
    })
}

fn fit(samples: &[Rgb; 24], target: &[Rgb; 24]) -> Option<(f32, Fit)> {
    let grey = |p: &[Rgb]| -> Rgb { array::from_fn(|c| [19, 20, 22].into_iter().map(|i| p[i][c]).sum()) };
    let [r, g, b] = grey(samples);
    if r.min(g).min(b) < 40. || !samples[18..].windows(2).all(|p| p[0][1] > 1.15 * p[1][1]) {
        return None;
    }
    let gains = [g / r, g / b];
    let scale = grey(target)[1] / g;
    let balanced = samples.map(|[x, y, z]| [x * gains[0] * scale, y * scale, z * gains[1] * scale]);
    if [19, 20, 22].iter().any(|&i| (balanced[i][1] / target[i][1] - 1.).abs() > 0.06) {
        return None;
    }
    // A row summing to one maps R,G,B to G + a(R-G) + b(B-G).
    let (mut xx, mut xy, mut yy) = (0., 0., 0.);
    let mut rhs = [[0.; 2]; 3];
    for (&[r, g, b], goal) in balanced.iter().zip(target) {
        let (x, y) = (r - g, b - g);
        xx += x * x;
        xy += x * y;
        yy += y * y;
        for c in 0..3 {
            rhs[c][0] += x * (goal[c] - g);
            rhs[c][1] += y * (goal[c] - g);
        }
    }
    let det = xx * yy - xy * xy;
    if det < 1e-5 {
        return None;
    }
    let matrix = rhs.map(|[u, v]| {
        let a = (u * yy - v * xy) / det;
        let b = (v * xx - u * xy) / det;
        [a, 1. - a - b, b]
    });
    if matrix.iter().flatten().any(|x| x.abs() > 5.) {
        return None;
    }
    let mut error = 0.;
    for (&[r, g, b], goal) in balanced.iter().zip(target) {
        for ([x, y, z], expected) in matrix.iter().zip(goal) {
            error += (x * r + y * g + z * b - expected).powi(2);
        }
    }
    Some(((error / 72.).sqrt(), (gains, matrix)))
}

pub(super) fn measure(data: &[Cell], grid: &LensShading, neutral: [f32; 2], aspect: f32) -> Result<Fit> {
    let target = reference();
    let mut best = None;
    let mut score = 0.035;
    for turn in 0..4 {
        for pitch in (12..=W / 4).step_by(2) {
            // The samples cover the whole frame even when its aspect ratio differs from W/H.
            let step = (pitch as f32 * aspect * H as f32 / W as f32).round() as usize;
            let (w, h) = if turn % 2 == 0 { (pitch * 6, step * 4) } else { (pitch * 4, step * 6) };
            if step < 12 || w > W || h > H || (w < W / 2 && h < H / 2) {
                continue;
            }
            for dx in (-15..=15).step_by(5) {
                for dy in (-15..=15).step_by(5) {
                    let mut samples = [[0.; 3]; 24];
                    let mut scatter = 0.;
                    for (i, p) in samples.iter_mut().enumerate() {
                        let x = (i % 6) as i32 * 2 - 5;
                        let y = (i / 6) as i32 * 2 - 3;
                        let (x, y) = [(x, y), (-y, x), (-x, -y), (y, -x)][turn];
                        let x = (W as i32 / 2 + dx + x * pitch as i32 / 2) as usize;
                        let y = (H as i32 / 2 + dy + y * step as i32 / 2) as usize;
                        let mut sum = [0.; 4];
                        let mut square = 0.;
                        let d = pitch.min(step) / 6;
                        for row in [y - d, y, y + d] {
                            for col in [x - d, x, x + d] {
                                let cell = data[row * W + col];
                                for c in 0..4 {
                                    sum[c] += cell[c]
                                }
                                square += cell[1] * cell[1];
                            }
                        }
                        scatter += (square / 9. - (sum[1] / 9.).powi(2)).max(0.);
                        let [r, g, h, b]: Cell = array::from_fn(|c| {
                            sum[c] / 9. * grid.at(c, x as f32 / (W - 1) as f32, y as f32 / (H - 1) as f32)
                        });
                        *p = [r, (g + h) / 2., b];
                    }
                    if let Some((err, fit)) = fit(&samples, &target) {
                        let cost = err + (scatter / 24.).sqrt() / 600.;
                        if cost < score {
                            score = cost;
                            best = Some(fit);
                        }
                    }
                }
            }
        }
    }
    let (gains, matrix) = best.ok_or("chart not found or unevenly lit, centre it and fill 60–90% of the long side")?;
    if (0..2).any(|c| (gains[c] / neutral[c] - 1.).abs() > 0.04) {
        return Err("flat and grey patches disagree, keep the same light and use neutral paper".into());
    }
    Ok((gains, matrix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computed_chart_under_two_lights() {
        let target = reference();
        let mut first = None;
        let mut text = String::new();
        for (r, b, aspect) in [(1.2, 2.7, 4. / 3.), (2.3, 1.4, 16. / 9.)] {
            let mut field = vec![[0.; 4]; W * H];
            for (i, [x, g, z]) in target.into_iter().enumerate() {
                let centre = if aspect < 1.5 {
                    (H / 2 - 72 + i / 6 * 48) * W + W / 2 - 120 + i % 6 * 48
                } else {
                    (H / 2 - 100 + i % 6 * 40) * W + W / 2 + 45 - i / 6 * 30
                };
                let cell = [(0.8 * x + 0.2 * g) / r, g, g, (0.8 * z + 0.2 * g) / b].map(|v| 600. * v);
                for y in 0..24 {
                    let at = centre - 12 * W + y * W - 12;
                    field[at..at + 24].fill(cell);
                }
            }
            let (grid, neutral) = super::super::flat(&vec![[500. / r, 500., 500., 500. / b]; W * H]).unwrap();
            let ([a, c], matrix) = measure(&field, &grid, neutral, aspect).unwrap();
            if let Some(warm) = first {
                assert!(measure(&field, &grid, warm, aspect).unwrap_err().to_string().contains("same light"));
            }
            first = Some(neutral);
            if aspect < 1.5 {
                for row in field.chunks_exact_mut(W) {
                    for p in &mut row[..W / 2] {
                        *p = p.map(|v| v * 0.75);
                    }
                }
                assert!(measure(&field, &grid, neutral, aspect).is_err());
            }
            text += &format!(
                "[[calibration]]\ngains = [{a}, {c}]\nmatrix = {matrix:?}\n[calibration.shading]\n{}",
                super::super::shading(&grid)
            );
            assert!((r - a).abs() < 0.01 && (b - c).abs() < 0.01, "{a} {c}");
            let want = [[1.25, -0.25, 0.], [0., 1., 0.], [0., -0.25, 1.25]];
            for (x, y) in matrix.iter().flatten().zip(want.iter().flatten()) {
                assert!((x - y).abs() < 0.01, "{matrix:?}");
            }
        }
        let base = include_str!("../../../../../../data/tuning/sony,imx616.toml");
        let saved = super::super::updated(base, "optics", &text).unwrap();
        assert_eq!(super::super::updated(&saved, "optics", &text).unwrap(), saved);
        let t = super::super::Tuning::parse(&saved).unwrap();
        assert!(super::super::Tuning::calibration_warning(Some(&t)).is_none());
        let grid = t.shading().unwrap();
        assert!(measure(&vec![[300.; 4]; W * H], grid, [1.; 2], 4. / 3.).is_err());
        let path = std::env::temp_dir().join(format!("parfocal-optics-{}.toml", std::process::id()));
        std::fs::write(&path, &saved).unwrap();
        let err = super::super::save(&path, "calibrate-shading", |_| panic!("prompted")).unwrap_err();
        assert!(err.to_string().contains("erase"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        std::fs::remove_file(path).unwrap();
    }
}
