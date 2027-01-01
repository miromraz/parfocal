use crate::{light_index, AutoExposure, Cells, ExposurePlan, FrameStats};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Exposure {
    pub lines: u32,
    pub gain: f32,
}

impl Exposure {
    /// In units of one line at gain 1.
    pub(crate) fn total(self) -> f64 {
        f64::from(self.lines) * f64::from(self.gain)
    }
}

/// The driver's control ranges. They change with the sensor mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExposureLimits {
    pub min_lines: u32,
    pub fast_lines: u32,
    pub max_lines: u32,
    pub min_gain: f32,
    pub fast_gain: f32,
    pub max_gain: f32,
}

impl ExposureLimits {
    /// As little gain as possible, since gain adds noise. A lower frame rate comes after `fast_gain`.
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

/// Each answer counts from the exposure that produced the measured frame, so a late sensor
/// gets the same one several times and does not oscillate.
#[derive(Debug, Clone)]
pub struct MeanLumaExposure {
    limits: ExposureLimits,
    target: f32,
    compensation: f32,
    /// With the time of a line in nanoseconds.
    plan: Option<(ExposurePlan, f64)>,
    /// Lines in one flash of the lamps.
    flash: Option<f64>,
}

impl MeanLumaExposure {
    /// Clipped and black frames say which way to go but not how far.
    const MAX_STEP: f32 = 8.0;
    const TOLERANCE: f64 = 0.05;
    /// Below this error in stops only a part of it is corrected at once, down to this share.
    /// Otherwise a wobble of the light shows as jumps of the picture.
    const NEAR: f64 = 0.5;
    const GENTLY: f64 = 0.2;
    /// Cells count by exp(-(distance / RADIUS)^2) and a little everywhere, in parts of the picture.
    /// These and BRIGHTEST fitted to what stock Android on the Galaxy A52 answers to random scenes, see docs/own-control.md.
    const RADIUS: f32 = 0.24;
    const MIDDLE: f32 = 0.02;
    const EVERYWHERE: f32 = 0.01;
    /// Share of the cells that shows how bright the highlights are.
    const BRIGHTEST: f32 = 0.04;

    /// `target` is the wanted linear mean, between 0 and 1. 0.18 is mid-grey.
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

    pub(crate) fn follow(&mut self, plan: ExposurePlan, line_ns: f64) {
        self.plan = Some((plan, line_ns));
    }

    /// Lamps flash twice in a period of the mains. An exposure of whole flashes shows no bands.
    pub(crate) fn avoid_bands(&mut self, mains_hz: u32, line_ns: f64) {
        self.flash = Some(1e9 / f64::from(2 * mains_hz) / line_ns);
    }

    pub(crate) fn compensate(&mut self, factor: f32) {
        self.compensation = factor;
    }

    fn target(&self, total: f64, contrast: f32) -> f32 {
        let target = self.plan.as_ref().map_or(self.target, |(plan, line_ns)| {
            plan.brightness_at(light_index(total * line_ns, 1.0) as f32) * plan.contrast_at(contrast)
        });
        (target * self.compensation).min(0.9)
    }

    /// Brightness, and how many stops the highlights are above it.
    fn meter(&self, stats: &FrameStats) -> Option<(f32, f32)> {
        let Cells { columns, rgb } = &stats.cells;
        let plan = self.plan.as_ref().map(|(plan, _)| plan).filter(|plan| !plan.contrast.is_empty());
        let Some(plan) = plan.filter(|_| !rgb.is_empty()) else {
            return stats.mean_luma().map(|mean| (mean, 0.0));
        };
        let rows = rgb.len().div_ceil(*columns);
        let place = |i: usize, n: usize| (i as f32 + 0.5) / n as f32 - 0.5;
        let mut levels: Vec<f32> = rgb.iter().map(|[r, g, b]| 0.299 * r + 0.587 * g + 0.114 * b).collect();
        let (mut sum, mut weights) = (0.0, 0.0);
        for (i, level) in levels.iter().enumerate() {
            let (x, y) = (place(i % columns, *columns), place(i / columns, rows) - Self::MIDDLE);
            let middle = (-(x * x + y * y) / (Self::RADIUS * Self::RADIUS)).exp();
            let weight = if plan.even { 1.0 } else { Self::EVERYWHERE + middle };
            sum += weight * level;
            weights += weight;
        }
        let mean = sum / weights;
        levels.sort_by(|a, b| b.total_cmp(a));
        let brightest = &levels[..((levels.len() as f32 * Self::BRIGHTEST) as usize).max(1)];
        let highlights = brightest.iter().sum::<f32>() / brightest.len() as f32;
        Some((mean, (highlights.max(1e-6) / mean.max(1e-6)).log2()))
    }

    pub(crate) fn split(&self, total: f64) -> Exposure {
        let e = self.split_with_bands(total);
        let (Some(flash), l) = (self.flash, &self.limits) else { return e };
        // Like stock Android on the Galaxy A52, but without slower frames only for this.
        let longest = if e.lines <= l.fast_lines { l.fast_lines } else { l.max_lines };
        let flashes = f64::from(e.lines) / flash;
        let whole = [flashes.round(), flashes.floor()].map(|n| {
            let lines = (n * flash).round() as u32;
            Exposure { lines, gain: ((total / f64::from(lines)) as f32).min(self.most_gain()) }
        });
        let fits =
            |e: &Exposure| (l.min_lines..=longest).contains(&e.lines) && (l.min_gain..=l.max_gain).contains(&e.gain);
        whole.into_iter().find(fits).unwrap_or(e)
    }

    fn most_gain(&self) -> f32 {
        let most = self.plan.as_ref().and_then(|(plan, _)| plan.most_gain);
        most.map_or(f32::INFINITY, |gain| gain.max(self.limits.min_gain))
    }

    fn split_with_bands(&self, total: f64) -> Exposure {
        let l = &self.limits;
        let Some((plan, line_ns)) = &self.plan else { return l.split(total) };
        let steps = plan.steps.iter().map(|&(gain, us)| (f64::from(gain), f64::from(us) * 1000.0 / line_ns));
        let last = [(f64::from(l.min_gain), l.max_lines.into()), (f64::from(l.max_gain), l.max_lines.into())];
        let total = total.min(f64::from(l.max_lines) * f64::from(self.most_gain()));
        let (mut gain, mut lines) = (f64::from(l.min_gain), f64::from(l.min_lines));
        for (most_gain, most_lines) in steps.chain(last) {
            let longest = most_lines.clamp(lines, l.max_lines.into());
            lines = (total / gain).clamp(lines, longest);
            gain = (total / lines).clamp(gain, most_gain.clamp(gain, l.max_gain.into()));
            if gain * lines >= total {
                break;
            }
        }
        let lines = lines.floor() as u32;
        l.nearest(Exposure { lines, gain: (total / f64::from(lines)) as f32 })
    }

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

    /// From `stats` captured with `used` follows the right exposure. `last` was asked for and moves towards it.
    pub(crate) fn next(&self, stats: &FrameStats, used: Exposure, last: Exposure) -> Option<Exposure> {
        let (mean, contrast) = self.meter(stats)?;
        let mut ratio = 1.0;
        // The target changes with the exposure. It does so slowly, hence a few rounds are enough.
        for _ in 0..4 {
            // A black frame gives infinity here, and the clamp turns it into one full step.
            ratio = (self.target(used.total() * f64::from(ratio), contrast) / mean)
                .clamp(1.0 / Self::MAX_STEP, Self::MAX_STEP);
        }
        let left = used.total() * f64::from(ratio) / last.total();
        if (left - 1.0).abs() <= Self::TOLERANCE {
            return Some(if self.limits.nearest(last) == last { last } else { self.split(last.total()) });
        }
        let share = (left.log2().abs() / Self::NEAR).clamp(Self::GENTLY, 1.0);
        Some(self.split(last.total() * left.powf(share)))
    }
}

impl AutoExposure for MeanLumaExposure {
    fn update(&mut self, stats: &FrameStats, used: Exposure) -> Exposure {
        self.next(stats, used, used).unwrap_or(used)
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

    fn measure(scene: f64, e: Exposure) -> FrameStats {
        let mut luma_histogram = vec![0; 256];
        luma_histogram[(scene * e.total() * 255.0).round().min(255.0) as usize] = 1000;
        FrameStats { sequence: 0, luma_histogram, mean_rgb: [0.0; 3], sharpness: 0.0, cells: Default::default() }
    }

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
                    assert!(settled <= 8 * (delay + 1), "{case}: took {settled} frames");
                    assert!(used[settled..].iter().all(|e| error(e) < 0.1), "{case}: left the target again");
                    assert_eq!(used[58], used[59], "{case}: still moving");
                }
            }
        }
    }

    #[test]
    fn a_wobble_of_the_light_makes_no_jumps() {
        let ae = MeanLumaExposure::new(LIMITS, TARGET).unwrap();
        let mut asked = vec![Exposure { lines: 1800, gain: 1.0 }; 4];
        for frame in 0..200 {
            let used = asked[asked.len() - 4];
            let light = 1e-4 * [1.0, 1.06, 0.92, 1.09, 0.95, 0.9, 1.03][frame % 7];
            asked.push(ae.next(&measure(light, used), used, asked[asked.len() - 1]).unwrap());
        }
        let jump = asked.windows(2).map(|w| (w[1].total() / w[0].total()).log2().abs()).fold(0.0, f64::max);
        assert!(jump < 0.1, "{jump}");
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
        let plan = ExposurePlan {
            steps: vec![(1.0, 10_000.0), (3.0, 10_000.0), (3.0, 20_000.0), (6.0, 20_000.0)],
            brightness: vec![(0.0, 200.0, 0.2), (300.0, 400.0, 0.1)],
            contrast: vec![],
            even: false,
            most_gain: None,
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
        assert_eq!(split(&ae, 30_000.0), (5000, 6.0));
        assert_eq!(split(&ae, 48_000.0), (6000, 8.0));
        assert_eq!(split(&ae.holding(None, Some(2.0)), 9000.0), (4500, 2.0));
        assert_eq!(split(&ae.holding(Some(700), None), 2800.0), (700, 4.0));
        ae.limits.max_lines = 1500;
        ae.limits.fast_lines = 1500;
        assert_eq!(split(&ae, 6000.0), (1500, 4.0));
        assert_eq!(split(&ae, 12_000.0), (1500, 8.0));

        let plan = &ae.plan.as_ref().unwrap().0;
        assert_eq!([0.0, 200.0, 250.0, 300.0, 999.0].map(|i| plan.brightness_at(i)), [0.2, 0.2, 0.15, 0.1, 0.1]);
        assert!((light_index(2e7, 3.0) - light_index(1e7, 3.0) - 23.45).abs() < 0.01);
    }

    #[test]
    fn meters_the_middle_and_spares_highlights() {
        let mut ae = MeanLumaExposure::new(LIMITS, TARGET).unwrap();
        let plan = |contrast| ExposurePlan {
            steps: vec![(1.0, 30_000.0)],
            most_gain: Some(4.0),
            brightness: vec![(0.0, 999.0, 0.2)],
            contrast,
            even: false,
        };
        let used = Exposure { lines: 1000, gain: 1.0 };
        let picture = |lit: fn(usize, usize) -> bool, bright: f32| {
            let rgb = (0..48 * 64).map(|i| [if lit(i % 64, i / 64) { bright } else { 0.1 }; 3]).collect();
            FrameStats { cells: Cells { columns: 64, rgb }, ..measure(0.0001, used) }
        };
        let next = |ae: &MeanLumaExposure, stats: &FrameStats| ae.next(stats, used, used).unwrap().total();
        ae.follow(plan(vec![(0.0, 1.0), (1.0, 1.0)]), 10_000.0);
        let even = next(&ae, &picture(|_, _| false, 0.1));
        assert!((even - 2000.0).abs() < 2.0, "{even}");
        let corner = next(&ae, &picture(|x, y| x < 16 && y < 12, 0.4));
        let middle = next(&ae, &picture(|x, y| (24..40).contains(&x) && (18..30).contains(&y), 0.4));
        assert!(corner > 0.9 * even && middle < 0.6 * even, "{corner} {middle}");
        ae.follow(ExposurePlan { even: true, ..plan(vec![(0.0, 1.0), (1.0, 1.0)]) }, 10_000.0);
        let whole = next(&ae, &picture(|x, y| x < 16 && y < 12, 0.4));
        assert!((whole / even - 0.84).abs() < 0.01, "a sixteenth is four times as bright: {whole}");
        ae.follow(plan(vec![(0.0, 1.0), (1.0, 0.25)]), 10_000.0);
        let spared = next(&ae, &picture(|x, y| x < 16 && y < 12, 0.4));
        assert!((spared / corner - 0.25).abs() < 0.01, "{spared} {corner}");
        assert_eq!(ae.split(1e6), Exposure { lines: 6000, gain: 4.0 });
        ae.avoid_bands(50, 10_000.0);
        ae.limits.max_lines = 5500;
        assert_eq!(ae.split(1e6), Exposure { lines: 5000, gain: 4.0 });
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
            (1700.0, (1000, 1.7)),
            (2900.0, (2000, 1.45)),
            (9000.0, (3000, 3.0)),
            (18_000.0, (5000, 3.6)),
            (48_000.0, (6000, 8.0)),
        ] {
            assert_eq!(split(&ae, total), wanted, "{total}");
        }
        assert_eq!(split(&ae.holding(None, Some(2.0)), 2900.0), (1450, 2.0));
        assert_eq!(split(&ae.holding(Some(700), None), 2800.0), (700, 4.0));
        ae.avoid_bands(60, 10_000.0);
        assert_eq!(split(&ae, 9000.0), (2500, 3.6));
    }

    /// PARFOCAL_EXPOSURES has a line for each result of stock's library: lowest frame rate, mains
    /// frequency or 0, exposure in nanoseconds and gain.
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
        let empty = FrameStats {
            sequence: 0,
            luma_histogram: vec![0; 256],
            mean_rgb: [0.0; 3],
            sharpness: 0.0,
            cells: Default::default(),
        };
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
