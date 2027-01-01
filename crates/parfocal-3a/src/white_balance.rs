use crate::{AutoWhiteBalance, Cells, FrameStats, WhiteBalance};

#[derive(Debug, Clone, Default)]
pub struct GreyWorld {
    pub(crate) gains: Option<[f32; 3]>,
    pub(crate) response: Option<[f32; 2]>,
}

impl GreyWorld {
    /// Part of the remaining error that is corrected per frame, about half a second in total.
    const SPEED: f32 = 0.15;
    /// Below this, sensor noise and black level errors decide the colour.
    const DARKEST: f32 = 0.002;
    const LARGEST: f32 = 4.0;
}

/// How much a part of the picture says about the light, by its red against green (rows) and blue
/// against green (columns) for the Samsung GW1P, in equal steps of the logarithm from FIRST to LAST.
/// The large weights follow the colours of a grey card from warm to cool light.
/// Fitted to what stock Android on the Galaxy A52 answers to random scenes, see docs/own-control.md.
#[rustfmt::skip]
const WEIGHTS: [[f32; 14]; 14] = [
    [1.1, 1.0, 0.8, 0.7, 0.5, 0.4, 0.2, 0.2, 0.2, 0.2, 0.4, 0.7, 0.9, 1.2],
    [1.0, 0.9, 0.7, 0.6, 0.5, 0.4, 0.3, 0.3, 0.4, 0.6, 0.9, 1.1, 1.0, 0.8],
    [0.9, 0.8, 0.7, 0.6, 0.5, 0.4, 0.4, 0.5, 1.0, 2.6, 2.2, 1.7, 1.0, 0.6],
    [0.8, 0.7, 0.6, 0.6, 0.6, 0.8, 1.0, 2.0, 6.3, 14.3, 3.3, 1.4, 0.7, 0.5],
    [0.7, 0.8, 0.8, 0.9, 1.0, 2.0, 6.4, 23.8, 41.7, 12.5, 1.8, 0.7, 0.5, 0.4],
    [0.6, 0.8, 1.2, 1.5, 2.1, 5.4, 25.6, 51.7, 19.6, 2.5, 0.6, 0.4, 0.4, 0.5],
    [0.7, 1.1, 1.7, 2.3, 3.3, 6.9, 16.8, 13.0, 1.8, 0.5, 0.3, 0.3, 0.4, 0.5],
    [1.1, 1.7, 2.4, 2.1, 2.9, 4.8, 6.2, 2.5, 0.5, 0.2, 0.2, 0.3, 0.4, 0.6],
    [1.5, 2.2, 2.1, 1.3, 3.0, 4.3, 3.5, 1.3, 0.4, 0.2, 0.2, 0.3, 0.5, 0.8],
    [1.4, 2.1, 1.4, 1.8, 3.4, 2.4, 2.1, 1.2, 0.5, 0.3, 0.3, 0.4, 0.6, 0.9],
    [1.4, 2.1, 3.1, 2.9, 1.9, 2.3, 2.0, 1.2, 0.7, 0.5, 0.4, 0.5, 0.7, 0.9],
    [0.6, 1.8, 1.5, 1.0, 1.4, 1.5, 1.3, 1.0, 0.8, 0.6, 0.5, 0.6, 0.7, 1.0],
    [0.6, 0.7, 0.8, 1.1, 1.2, 1.0, 0.8, 0.8, 0.7, 0.6, 0.6, 0.6, 0.8, 1.0],
    [0.7, 0.4, 0.4, 0.7, 0.6, 0.6, 0.6, 0.7, 0.6, 0.5, 0.5, 0.6, 0.8, 1.0],
];
const FIRST: [f32; 2] = [0.3, 0.16];
const LAST: [f32; 2] = [2.2, 1.3];
/// Colour and weight of what counts besides the picture, for pictures without any usual colour.
const USUAL: ([f32; 2], f32) = ([0.58, 0.56], 0.8);
/// Brighter parts can have clipped pixels.
const BRIGHTEST: f32 = 0.85;

/// Red and blue against green of a grey card in this light, or `None` with too little to see.
fn light(cells: &Cells, response: [f32; 2]) -> Option<[f32; 2]> {
    let usual = USUAL.0.map(f32::ln);
    let (mut sum, mut weights, mut seen) = ([0.0; 2], 0.0, 0);
    for &[r, g, b] in &cells.rgb {
        if r.max(g).max(b) >= BRIGHTEST || r.min(b) <= 0.0 || g < GreyWorld::DARKEST {
            continue;
        }
        let colour = [(r / g / response[0]).ln(), (b / g / response[1]).ln()];
        let at: [f32; 2] = std::array::from_fn(|i| {
            let [first, last] = [FIRST[i].ln(), LAST[i].ln()];
            ((colour[i] - first) / (last - first) * 13.0).clamp(0.0, 12.999)
        });
        let [(row, v), (column, u)] = at.map(|a| (a as usize, a.fract()));
        let between = |row: usize| WEIGHTS[row][column] * (1.0 - u) + WEIGHTS[row][column + 1] * u;
        let weight = between(row) * (1.0 - v) + between(row + 1) * v;
        (0..2).for_each(|i| sum[i] += weight * colour[i]);
        weights += weight;
        seen += 1;
    }
    let extra = USUAL.1 * cells.rgb.len() as f32;
    (seen * 10 > cells.rgb.len())
        .then(|| std::array::from_fn(|i| ((sum[i] + extra * usual[i]) / (weights + extra)).exp() * response[i]))
}

impl AutoWhiteBalance for GreyWorld {
    fn update(&mut self, stats: &FrameStats) -> WhiteBalance {
        let light = self.response.filter(|_| !stats.cells.rgb.is_empty()).map(|r| light(&stats.cells, r));
        let mean = light.map_or(stats.mean_rgb, |l| l.map_or([0.0; 3], |[r, b]| [r, 1.0, b]));
        if mean.iter().all(|m| m.is_finite() && *m >= Self::DARKEST) {
            let want = mean.map(|m| mean[1] / m);
            // Otherwise clipped highlights would turn pink.
            let least = want.into_iter().fold(f32::INFINITY, f32::min);
            let want = want.map(|g| (g / least).min(Self::LARGEST));
            self.gains = Some(match self.gains {
                Some(old) => std::array::from_fn(|i| old[i] + (want[i] - old[i]) * Self::SPEED),
                None => want,
            });
        }
        WhiteBalance { gains: self.gains.unwrap_or([1.0; 3]), temperature_k: None }
    }
}

/// Android leaves the light of lamps a little warm.
#[derive(Clone, Copy)]
pub(crate) struct Warmth {
    pub amount: f32,
    pub response: [f32; 2],
}

impl Warmth {
    /// Stops of blue for a stop of red.
    const BLUE: f32 = -0.7;

    /// From the gains that make grey things grey.
    pub fn keep(&self, [red, green, blue]: [f32; 3]) -> [f32; 3] {
        let warmer = (blue * self.response[1] / (red * self.response[0])).log2().max(0.0);
        let stops = self.amount * warmer;
        [red * stops.exp2(), green, blue * (Self::BLUE * stops).exp2()]
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LightLine {
    gains: [[f32; 2]; 2],
    matrices: [[[f32; 3]; 3]; 2],
}

impl LightLine {
    pub fn new(c: &[crate::Calibration; 2]) -> Self {
        Self { gains: [c[0].gains, c[1].gains], matrices: [c[0].matrix, c[1].matrix] }
    }

    // Orthogonal projection in log chromaticity removes the scale of the exposure.
    pub fn position(&self, [r, g, b]: [f32; 3]) -> f32 {
        let [a, b0] = self.gains.map(|p| p.map(f32::ln));
        let [u, v] = [b0[0] - a[0], b0[1] - a[1]];
        ((((r / g).ln() - a[0]) * u + ((b / g).ln() - a[1]) * v) / (u * u + v * v)).clamp(0., 1.)
    }

    pub fn balance(&self, gains: [f32; 3]) -> [f32; 3] {
        let t = self.position(gains);
        let [a, b] = self.gains;
        let gain = |i: usize| a[i] * (b[i] / a[i]).powf(t);
        let rgb = [gain(0), 1., gain(1)];
        let least = rgb.into_iter().fold(1., f32::min);
        rgb.map(|g| g / least)
    }

    pub fn matrix(&self, t: f32) -> [[f32; 3]; 3] {
        let [a, b] = self.matrices;
        std::array::from_fn(|i| std::array::from_fn(|j| a[i][j] + t * (b[i][j] - a[i][j])))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn stats(mean_rgb: [f32; 3]) -> FrameStats {
        FrameStats { sequence: 0, luma_histogram: vec![], mean_rgb, sharpness: 0.0, cells: Default::default() }
    }

    #[test]
    fn makes_the_mean_grey() {
        let mut awb = GreyWorld::default();
        assert_eq!(awb.update(&stats([0.1, 0.2, 0.125])).gains, [2.0, 1.0, 1.6]);
        let warm = [0.3, 0.2, 0.05];
        let gains = (0..60).map(|_| awb.update(&stats(warm)).gains).last().unwrap();
        for (gain, want) in gains.iter().zip([1.0, 1.5, 4.0]) {
            assert!((gain - want).abs() < 0.01, "{gains:?}");
        }
    }

    #[test]
    fn a_coloured_thing_is_not_the_light() {
        let wall = [0.6 * 0.3, 0.3, 0.55 * 0.3];
        let grass = [0.35 * 0.3, 0.3, 0.2 * 0.3];
        let rgb: Vec<_> = (0..100).map(|i| if i < 50 { wall } else { grass }).collect();
        let mean_rgb = std::array::from_fn(|c| rgb.iter().map(|p| p[c]).sum::<f32>() / 100.0);
        let seen = FrameStats { cells: Cells { columns: 10, rgb }, ..stats(mean_rgb) };
        let grey = GreyWorld::default().update(&seen).gains;
        let with = |response| GreyWorld { response: Some(response), ..Default::default() }.update(&seen).gains;
        let off = |gains: [f32; 3]| (gains[0] * 0.6 - 1.0).abs().max((gains[2] * 0.55 - 1.0).abs());
        assert!(off(with([1.0; 2])) < 0.05 && off(grey) > 0.2, "{:?} {grey:?}", with([1.0; 2]));
        // Another sensor sees the same with other colours.
        let other = GreyWorld { response: Some([0.5, 2.0]), ..Default::default() }.update(&FrameStats {
            cells: Cells { columns: 10, rgb: seen.cells.rgb.iter().map(|[r, g, b]| [r * 0.5, *g, b * 2.0]).collect() },
            ..seen.clone()
        });
        assert!((other.gains[0] / other.gains[1] / (with([1.0; 2])[0] * 2.0) - 1.0).abs() < 0.01, "{other:?}");
        // All clipped: no answer.
        let white = FrameStats { cells: Cells { columns: 1, rgb: vec![[1.0; 3]; 9] }, ..stats([0.9; 3]) };
        assert_eq!(GreyWorld { response: Some([1.0; 2]), ..Default::default() }.update(&white).gains, [1.0; 3]);
    }

    #[test]
    fn only_warm_light_stays_warm() {
        let warmth = Warmth { amount: 0.2, response: [0.8, 1.0] };
        for daylight in [[2.0, 1.0, 1.6], [2.4, 1.0, 1.5]] {
            assert_eq!(warmth.keep(daylight), daylight);
        }
        // Two stops warmer than daylight.
        let [red, green, blue] = warmth.keep([1.25, 1.0, 4.0]);
        assert!((red / 1.25 - 0.4f32.exp2()).abs() < 1e-4 && (blue / 4.0 - (-0.28f32).exp2()).abs() < 1e-4);
        assert_eq!(green, 1.0);
    }

    #[test]
    fn darkness_changes_nothing() {
        let mut awb = GreyWorld::default();
        assert_eq!(awb.update(&stats([0.0, 0.001, 0.0])).gains, [1.0; 3]);
        let before = awb.update(&stats([0.1, 0.2, 0.1])).gains;
        assert_eq!(awb.update(&stats([0.0, 0.0, f32::NAN])).gains, before);
    }
}

#[test]
fn computed_light_line_rejects_a_green_cast() {
    let line = LightLine { gains: [[1., 4.], [4., 1.]], matrices: [[[1.; 3]; 3], [[3.; 3]; 3]] };
    let t = line.position([3., 1., 3.]);
    assert!((t - 0.5).abs() < 0.0001);
    assert_eq!(line.balance([3., 1., 3.]), [2., 1., 2.]);
    assert_eq!(line.matrix(t), [[2.; 3]; 3]);
    assert_eq!(line.balance([1., 1., 8.]), [1., 1., 4.]);
}
