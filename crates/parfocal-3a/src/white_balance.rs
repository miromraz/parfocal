use crate::{AutoWhiteBalance, FrameStats, WhiteBalance};

/// Assumes that the picture averages to grey. That needs no calibration. A scene with
/// one dominant colour loses some of it.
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
            // No channel goes below 1. Otherwise clipped highlights would turn pink.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(mean_rgb: [f32; 3]) -> FrameStats {
        FrameStats { sequence: 0, luma_histogram: vec![], mean_rgb, sharpness: 0.0 }
    }

    #[test]
    fn makes_the_mean_grey() {
        let mut awb = GreyWorld::default();
        // Daylight on a typical sensor: green is strongest. The first frame counts in full.
        assert_eq!(awb.update(&stats([0.1, 0.2, 0.125])).gains, [2.0, 1.0, 1.6]);
        // Then the light turns warm, and red is stronger than green.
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
