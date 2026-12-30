use crate::{light_index, AutoExposure, ExposurePlan, FrameStats};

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
    /// Factor for the target.
    compensation: f32,
    /// With the time of a line in nanoseconds.
    plan: Option<(ExposurePlan, f64)>,
    /// Lines in one flash of the lamps.
    flash: Option<f64>,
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
        valid.then_some(Self { limits, target, compensation: 1.0, plan: None, flash: None })
    }

    pub(crate) fn limits(&self) -> ExposureLimits {
        self.limits
    }

    /// Take the target and the way to it from `plan`.
    pub(crate) fn follow(&mut self, plan: ExposurePlan, line_ns: f64) {
        self.plan = Some((plan, line_ns));
    }

    /// Lamps flash twice in a period of the mains. An exposure of whole flashes shows no bands.
    pub(crate) fn avoid_bands(&mut self, mains_hz: u32, line_ns: f64) {
        self.flash = Some(1e9 / f64::from(2 * mains_hz) / line_ns);
    }

    /// Make the picture brighter by this factor.
    pub(crate) fn compensate(&mut self, factor: f32) {
        self.compensation = factor;
    }

    fn target(&self, used: Exposure) -> f32 {
        let light = |line_ns| light_index(f64::from(used.lines) * line_ns, used.gain.into()) as f32;
        let target = self.plan.as_ref().map_or(self.target, |(plan, line_ns)| plan.brightness_at(light(*line_ns)));
        (target * self.compensation).min(0.9)
    }

    /// Time and gain that together collect `total`.
    pub(crate) fn split(&self, total: f64) -> Exposure {
        let e = self.split_with_bands(total);
        let (Some(flash), l) = (self.flash, &self.limits) else { return e };
        // The nearest number of flashes and the gain that goes with it, like stock Android on
        // the Galaxy A52. The rest is ours: the next lower number if the nearest one does not
        // fit, and no slower frames only for this.
        let longest = if e.lines <= l.fast_lines { l.fast_lines } else { l.max_lines };
        let flashes = f64::from(e.lines) / flash;
        let whole = [flashes.round(), flashes.floor()].map(|n| {
            let lines = (n * flash).round() as u32;
            Exposure { lines, gain: (total / f64::from(lines)) as f32 }
        });
        let fits =
            |e: &Exposure| (l.min_lines..=longest).contains(&e.lines) && (l.min_gain..=l.max_gain).contains(&e.gain);
        // In bright light the time is shorter than a flash, and bands stay.
        whole.into_iter().find(fits).unwrap_or(e)
    }

    fn split_with_bands(&self, total: f64) -> Exposure {
        let l = &self.limits;
        let Some((plan, line_ns)) = &self.plan else { return l.split(total) };
        let steps = plan.steps.iter().map(|&(gain, us)| (f64::from(gain), f64::from(us) * 1000.0 / line_ns));
        // After the last step, time comes before gain, as without a plan.
        let last = [(f64::from(l.min_gain), l.max_lines.into()), (f64::from(l.max_gain), l.max_lines.into())];
        let (mut gain, mut lines) = (f64::from(l.min_gain), f64::from(l.min_lines));
        for (most_gain, most_lines) in steps.chain(last) {
            let longest = most_lines.clamp(lines, l.max_lines.into());
            lines = (total / gain).clamp(lines, longest);
            gain = (total / lines).clamp(gain, most_gain.clamp(gain, l.max_gain.into()));
            if gain * lines >= total {
                break;
            }
        }
        // Whole lines. The gain makes up for the rest.
        let lines = lines.floor() as u32;
        l.nearest(Exposure { lines, gain: (total / f64::from(lines)) as f32 })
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
        let ratio = (self.target(used) / mean).clamp(1.0 / Self::MAX_STEP, Self::MAX_STEP);
        if (ratio - 1.0).abs() <= Self::TOLERANCE {
            return if self.limits.nearest(used) == used { used } else { self.split(used.total()) };
        }
        self.split(used.total() * f64::from(ratio))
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
    fn a_plan_decides_about_time_and_gain() {
        let mut ae = MeanLumaExposure::new(LIMITS, TARGET).unwrap();
        // With lines of 10 us.
        let plan = ExposurePlan {
            steps: vec![(1.0, 10_000.0), (3.0, 10_000.0), (3.0, 20_000.0), (6.0, 20_000.0)],
            brightness: vec![(0.0, 200.0, 0.2), (300.0, 400.0, 0.1)],
        };
        ae.follow(plan, 10_000.0);
        let split = |ae: &MeanLumaExposure, total| {
            let e = ae.split(total);
            assert!((e.total() / total - 1.0).abs() < 1e-3, "{e:?} for {total}");
            (e.lines, (e.gain * 10.0).round() / 10.0)
        };
        assert_eq!(split(&ae, 4.0), (4, 1.0));
        assert_eq!(split(&ae, 500.0), (500, 1.0));
        assert_eq!(split(&ae, 2000.0), (1000, 2.0));
        assert_eq!(split(&ae, 4500.0), (1500, 3.0));
        assert_eq!(split(&ae, 10_000.0), (2000, 5.0));
        // Beyond the plan.
        assert_eq!(split(&ae, 30_000.0), (5000, 6.0));
        assert_eq!(split(&ae, 48_000.0), (6000, 8.0));
        // The app holds one of them.
        assert_eq!(split(&ae.holding(None, Some(2.0)), 9000.0), (4500, 2.0));
        assert_eq!(split(&ae.holding(Some(700), None), 2800.0), (700, 4.0));
        // Frames may not take as long as the plan wants.
        ae.limits.max_lines = 1500;
        ae.limits.fast_lines = 1500;
        assert_eq!(split(&ae, 6000.0), (1500, 4.0));
        assert_eq!(split(&ae, 12_000.0), (1500, 8.0));

        let plan = &ae.plan.as_ref().unwrap().0;
        assert_eq!([0.0, 200.0, 250.0, 300.0, 999.0].map(|i| plan.brightness_at(i)), [0.2, 0.2, 0.15, 0.1, 0.1]);
        // Twice the exposure is half the light.
        assert!((light_index(2e7, 3.0) - light_index(1e7, 3.0) - 23.45).abs() < 0.01);
    }

    #[test]
    fn lamps_make_no_bands() {
        let mut ae = MeanLumaExposure::new(LIMITS, TARGET).unwrap();
        // With lines of 10 us, a flash takes 1000 of them.
        ae.avoid_bands(50, 10_000.0);
        let split = |ae: &MeanLumaExposure, total| {
            let e = ae.split(total);
            (e.lines, (e.gain * 100.0).round() / 100.0)
        };
        for (total, wanted) in [
            (900.0, (900, 1.0)),
            (1400.0, (1000, 1.4)),
            // Two flashes would be too bright.
            (1700.0, (1000, 1.7)),
            (2900.0, (2000, 1.45)),
            (9000.0, (3000, 3.0)),
            (18_000.0, (5000, 3.6)),
            // More light is not possible, and it matters more than bands.
            (48_000.0, (6000, 8.0)),
        ] {
            assert_eq!(split(&ae, total), wanted, "{total}");
        }
        // With another gain it would be too bright or too dark.
        assert_eq!(split(&ae.holding(None, Some(2.0)), 2900.0), (1450, 2.0));
        assert_eq!(split(&ae.holding(Some(700), None), 2800.0), (700, 4.0));
        ae.avoid_bands(60, 10_000.0);
        assert_eq!(split(&ae, 9000.0), (2500, 3.6));
    }

    /// PARFOCAL_TUNING is a tuning file with stock's table, PARFOCAL_EXPOSURES a text file with
    /// what stock's library made of it with the main camera of the Galaxy A52: lowest frame
    /// rate, mains frequency or 0, exposure in nanoseconds and gain.
    #[test]
    #[ignore = "needs stock's exposures"]
    fn time_and_gain_as_stock() {
        let text = |name: &str| std::fs::read_to_string(std::env::var(name).unwrap()).unwrap();
        let plan = crate::Tuning::parse(&text("PARFOCAL_TUNING")).unwrap().exposure.unwrap();
        let line_ns = 13_672.0 / 1.441_922_401;
        let (mut seen, mut wrong) = (0, vec![]);
        for exposure in text("PARFOCAL_EXPOSURES").lines() {
            let v: Vec<f64> = exposure.split_whitespace().map(|v| v.parse().unwrap()).collect();
            let [fps, mains, ns, gain] = v[..] else { panic!("{exposure}") };
            let lines = |ns: f64| (ns / line_ns).ceil() as u32;
            let (fast_lines, max_lines) = (lines(1e9 / 30.0), lines(1e9 / fps));
            // More than in the table, because rounding down takes more gain.
            let max_gain = 200.0;
            let limits =
                ExposureLimits { min_lines: 1, fast_lines, max_lines, min_gain: 1.0, fast_gain: 4.0, max_gain };
            let mut ae = MeanLumaExposure::new(limits, TARGET).unwrap();
            ae.follow(plan.clone(), line_ns);
            if mains > 0.0 {
                ae.avoid_bands(mains as u32, line_ns);
            }
            let e = ae.split(ns * gain / line_ns);
            let off = (f64::from(e.lines) - ns / line_ns).abs();
            // Stock counts in nanoseconds, we in whole lines.
            if off > 1.01 || (f64::from(e.gain) / gain - 1.0).abs() > 1.2 * line_ns / ns {
                wrong.push(format!("{exposure}: {e:?}"));
            }
            seen += 1;
        }
        println!("{} of {seen} exposures as stock, not {wrong:#?}", seen - wrong.len());
        assert!(seen > 0 && wrong.is_empty());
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
