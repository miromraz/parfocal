use crate::{AutoExposure, FrameStats};

/// What the sensor is set to: exposure time in lines, and total gain as a factor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Exposure {
    pub lines: u32,
    pub gain: f32,
}

impl Exposure {
    /// Light collected, in units of one line at gain 1.
    pub(crate) fn total(self) -> f64 {
        f64::from(self.lines) * f64::from(self.gain)
    }
}

/// Read these from the driver's control ranges. They change with the sensor mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExposureLimits {
    pub min_lines: u32,
    /// Longest exposure at the usual frame rate.
    pub fast_lines: u32,
    /// Longest exposure at the lowest frame rate.
    pub max_lines: u32,
    pub min_gain: f32,
    /// Gain to use before the frame rate drops.
    pub fast_gain: f32,
    pub max_gain: f32,
}

impl ExposureLimits {
    /// Reach `total` with as little gain as possible, since gain adds noise. A lower
    /// frame rate comes after `fast_gain`.
    fn split(&self, total: f64) -> Exposure {
        let lines = if total <= f64::from(self.fast_lines) * f64::from(self.fast_gain) {
            (total / f64::from(self.min_gain)).clamp(self.min_lines.into(), self.fast_lines.into())
        } else {
            (total / f64::from(self.fast_gain)).clamp(self.fast_lines.into(), self.max_lines.into())
        };
        let lines = lines.floor() as u32;
        let gain = (total / f64::from(lines)) as f32;
        Exposure { lines, gain: gain.clamp(self.min_gain, self.max_gain) }
    }

    pub(crate) fn nearest(&self, e: Exposure) -> Exposure {
        let gain = if e.gain.is_finite() { e.gain } else { self.min_gain };
        Exposure {
            lines: e.lines.clamp(self.min_lines, self.max_lines),
            gain: gain.clamp(self.min_gain, self.max_gain),
        }
    }
}

/// Holds the mean brightness at a target.
///
/// Each step starts from the exposure that produced the measured frame. A sensor
/// that applies settings a few frames late therefore gets the same answer several
/// times instead of a correction on top of a correction, and does not oscillate.
#[derive(Debug, Clone)]
pub struct MeanLumaExposure {
    limits: ExposureLimits,
    target: f32,
}

impl MeanLumaExposure {
    /// Largest change per frame. Clipped and black frames say which way to go but
    /// not how far.
    const MAX_STEP: f32 = 8.0;
    /// Relative error that is left alone, so that noise does not cause flicker.
    const TOLERANCE: f32 = 0.05;

    /// `target` is the wanted linear mean, between 0 and 1. 0.18 is mid-grey.
    /// Returns `None` when the target or the limits make no sense.
    pub fn new(limits: ExposureLimits, target: f32) -> Option<Self> {
        let ExposureLimits { min_lines, fast_lines, max_lines, min_gain, fast_gain, max_gain } = limits;
        let valid = min_lines >= 1
            && (min_lines..=max_lines).contains(&fast_lines)
            && min_gain > 0.0
            && (min_gain..=max_gain).contains(&fast_gain)
            && max_gain.is_finite()
            && target > 0.0
            && target < 1.0;
        valid.then_some(Self { limits, target })
    }

    pub(crate) fn limits(&self) -> ExposureLimits {
        self.limits
    }

    /// Ignores a target outside 0 to 1.
    pub fn set_target(&mut self, target: f32) {
        if let Some(new) = Self::new(self.limits, target) {
            *self = new;
        }
    }

    /// The same control, but it may not change the values given here.
    pub(crate) fn holding(&self, lines: Option<u32>, gain: Option<f32>) -> Self {
        let mut held = self.clone();
        let l = &mut held.limits;
        if let Some(lines) = lines {
            (l.min_lines, l.fast_lines, l.max_lines) = (lines, lines, lines);
        }
        if let Some(gain) = gain {
            (l.min_gain, l.fast_gain, l.max_gain) = (gain, gain, gain);
        }
        held
    }

    pub(crate) fn update_mean(&self, mean: f32, used: Exposure) -> Exposure {
        // A black frame gives infinity here, and the clamp turns it into one full step.
        let ratio = (self.target / mean).clamp(1.0 / Self::MAX_STEP, Self::MAX_STEP);
        if (ratio - 1.0).abs() <= Self::TOLERANCE {
            return if self.limits.nearest(used) == used { used } else { self.limits.split(used.total()) };
        }
        self.limits.split(used.total() * f64::from(ratio))
    }
}

impl AutoExposure for MeanLumaExposure {
    fn update(&mut self, stats: &FrameStats, used: Exposure) -> Exposure {
        stats.mean_luma().map_or(used, |mean| self.update_mean(mean, used))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const LIMITS: ExposureLimits = ExposureLimits {
        min_lines: 4,
        fast_lines: 3000,
        max_lines: 6000,
        min_gain: 1.0,
        fast_gain: 4.0,
        max_gain: 8.0,
    };
    const TARGET: f32 = 0.18;

    /// Statistics of an evenly lit sensor that clips at white.
    fn measure(scene: f64, e: Exposure) -> FrameStats {
        let mut luma_histogram = vec![0; 256];
        luma_histogram[(scene * e.total() * 255.0).round().min(255.0) as usize] = 1000;
        FrameStats { sequence: 0, luma_histogram, mean_rgb: [0.0; 3], sharpness: 0.0 }
    }

    /// Run the loop with settings that take effect `delay` frames late.
    fn run(scene: f64, start: Exposure, delay: usize, frames: usize) -> Vec<Exposure> {
        let mut ae = MeanLumaExposure::new(LIMITS, TARGET).unwrap();
        let mut pending = VecDeque::from(vec![start; delay + 1]);
        let mut used = vec![];
        for _ in 0..frames {
            let now = pending.pop_front().unwrap();
            used.push(now);
            pending.push_back(ae.update(&measure(scene, now), now));
        }
        used
    }

    #[test]
    fn converges_without_oscillating_for_any_delay() {
        for delay in 0..=4 {
            for scene in [1e-4, 1e-3, 1e-2] {
                for start in [Exposure { lines: 4, gain: 1.0 }, Exposure { lines: 3000, gain: 8.0 }] {
                    let used = run(scene, start, delay, 60);
                    let case = format!("delay {delay}, scene {scene}, start {start:?}");
                    let error = |e: &Exposure| (scene * e.total() / f64::from(TARGET) - 1.0).abs();
                    let settled = used.iter().position(|e| error(e) < 0.1).expect(&case);
                    // Three steps of 8x cover the range, each one seen `delay` frames late.
                    assert!(settled <= 8 * (delay + 1), "{case}: took {settled} frames");
                    assert!(used[settled..].iter().all(|e| error(e) < 0.1), "{case}: left the target again");
                    assert_eq!(used[58], used[59], "{case}: still moving");
                }
            }
        }
    }

    #[test]
    fn stops_at_the_limits() {
        let night = *run(1e-9, Exposure { lines: 100, gain: 1.0 }, 2, 60).last().unwrap();
        assert_eq!(night, Exposure { lines: LIMITS.max_lines, gain: LIMITS.max_gain });
        let glare = *run(1.0, Exposure { lines: 100, gain: 4.0 }, 2, 60).last().unwrap();
        assert_eq!(glare, Exposure { lines: LIMITS.min_lines, gain: LIMITS.min_gain });
    }

    #[test]
    fn prefers_time_over_gain() {
        assert_eq!(LIMITS.split(1500.0), Exposure { lines: 1500, gain: 1.0 });
        assert_eq!(LIMITS.split(6000.0), Exposure { lines: 3000, gain: 2.0 });
        assert_eq!(LIMITS.split(20_000.0), Exposure { lines: 5000, gain: 4.0 });
        assert_eq!(LIMITS.split(36_000.0), Exposure { lines: 6000, gain: 6.0 });
    }

    #[test]
    fn holds_without_a_measurement() {
        let mut ae = MeanLumaExposure::new(LIMITS, TARGET).unwrap();
        let empty = FrameStats { sequence: 0, luma_histogram: vec![0; 256], mean_rgb: [0.0; 3], sharpness: 0.0 };
        let used = Exposure { lines: 77, gain: 1.5 };
        assert_eq!(ae.update(&empty, used), used);
    }

    #[test]
    fn rejects_impossible_settings() {
        assert!(MeanLumaExposure::new(LIMITS, 0.0).is_none());
        assert!(MeanLumaExposure::new(LIMITS, f32::NAN).is_none());
        assert!(MeanLumaExposure::new(ExposureLimits { min_lines: 0, ..LIMITS }, TARGET).is_none());
        assert!(MeanLumaExposure::new(ExposureLimits { min_gain: 9.0, ..LIMITS }, TARGET).is_none());
    }
}
