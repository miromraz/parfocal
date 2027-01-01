use crate::{AutoWhiteBalance, FrameStats, WhiteBalance};

#[derive(Debug, Clone, Default)]
pub struct GreyWorld {
    pub(crate) gains: Option<[f32; 3]>,
}

impl GreyWorld {
    /// Part of the remaining error that is corrected per frame, about half a second in total.
    const SPEED: f32 = 0.15;
    /// Below this, sensor noise and black level errors decide the colour.
    const DARKEST: f32 = 0.002;
    const LARGEST: f32 = 4.0;
}

impl AutoWhiteBalance for GreyWorld {
    fn update(&mut self, stats: &FrameStats) -> WhiteBalance {
        let mean = stats.mean_rgb;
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
        FrameStats { sequence: 0, luma_histogram: vec![], mean_rgb, sharpness: 0.0 }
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
