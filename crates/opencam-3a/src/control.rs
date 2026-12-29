use crate::{
    AutoExposure, AutoFocus, AutoWhiteBalance, ContrastFocus, Exposure, ExposureLimits, FrameStats, GainModel,
    GreyWorld, MeanLumaExposure, Tuning,
};
use std::collections::VecDeque;

/// What one sensor mode allows, in the driver's units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SensorRange {
    pub height: u32,
    pub line_ns: f64,
    pub min_exposure_lines: i32,
    /// Lines by which the exposure has to stay below the frame length.
    pub exposure_margin: i32,
    pub vblank: (i32, i32),
    pub gain_code: (i32, i32),
    /// Lowest, highest and default lens position. `None` means fixed focus.
    pub focus: Option<(i32, i32, i32)>,
}

/// Values for the sensor and lens drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub vblank: i32,
    pub exposure_lines: i32,
    pub gain_code: i32,
    pub focus: Option<i32>,
}

/// What the ISP has to apply to one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Processing {
    pub digital_gain: f32,
    pub white_balance: [f32; 3],
    pub colour_matrix: [[f32; 3]; 3],
}

/// User settings. `None` leaves the value to the automatic control.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Manual {
    /// Setting the time or the gain turns automatic exposure off. The other one then
    /// keeps its last value.
    pub exposure_us: Option<u32>,
    pub gain: Option<f32>,
    /// Brightness correction for automatic exposure, in stops.
    pub exposure_compensation: f32,
    pub white_balance: Option<[f32; 3]>,
    pub focus: Option<i32>,
}

/// Runs exposure, white balance and focus for one stream.
///
/// For every finished frame, call `frame_done` and write what it returns at once, then
/// process the frame with `processing`, then hand its statistics to `measured`. Writing
/// at a fixed point in the frame keeps the sensor's delay constant.
pub struct ControlLoop {
    range: SensorRange,
    model: GainModel,
    delays: (u32, u32),
    matrix: [[f32; 3]; 3],
    exposure: MeanLumaExposure,
    white_balance: GreyWorld,
    focus: Option<ContrastFocus>,
    manual: Manual,
    want: Exposure,
    want_focus: Option<i32>,
    gains: [f32; 3],
    /// Frames for which the exposure has been right.
    steady: u32,
    /// Settings and the frame after which they were written, oldest first.
    written: VecDeque<(i64, Settings)>,
}

impl ControlLoop {
    /// Most sensors here need two frames. Measure others with `opencam-ctl measure-delays`.
    const DEFAULT_DELAY: u8 = 2;
    /// Gain up to which a short frame time is worth more than less noise.
    const FAST_GAIN: f32 = 8.0;
    /// Largest gain the ISP adds when the sensor cannot do more.
    const DIGITAL_GAIN: f32 = 4.0;
    /// Linear mean brightness of the picture.
    const TARGET: f32 = 0.16;
    /// Focus starts when the exposure was right for this many frames, or in any case
    /// after `FOCUS_ANYWAY` frames.
    const FOCUS_AFTER: u32 = 4;

    /// `frame_ns` is the usual and the longest frame time. In the dark the frame rate
    /// drops from one to the other. `start` is a good guess from an earlier stream.
    /// Returns `None` when the ranges make no sense.
    pub fn new(
        range: SensorRange,
        tuning: Option<&Tuning>,
        frame_ns: (f64, f64),
        start: Option<Exposure>,
    ) -> Option<Self> {
        // Without a gain formula only the lowest gain is certain. Its real value does not matter.
        let model = tuning.map_or(GainModel { m0: 0, c0: 1, m1: 0, c1: 1 }, |t| t.gain);
        let (gain_a, gain_b) = (model.gain(range.gain_code.0), model.gain(range.gain_code.1));
        let limits = Self::limits(&range, frame_ns, (gain_a.min(gain_b), gain_a.max(gain_b)))?;
        let delay = |d: Option<u8>| u32::from(d.unwrap_or(Self::DEFAULT_DELAY));
        let matrices = tuning.map_or(&[][..], |t| &t.colour_matrix);
        // Without a temperature estimate, take the one for medium light.
        let identity = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let matrix = matrices.get(matrices.len() / 2).map_or(identity, |m| m.rows);
        let want =
            limits.nearest(start.unwrap_or(Exposure { lines: limits.fast_lines / 3, gain: limits.min_gain * 2.0 }));
        let focus = range.focus.and_then(|(min, max, default)| ContrastFocus::new((min, max), default));
        let mut new = Self {
            range,
            model,
            delays: (delay(tuning.and_then(|t| t.exposure_delay)), delay(tuning.and_then(|t| t.gain_delay))),
            matrix,
            exposure: MeanLumaExposure::new(limits, Self::TARGET)?,
            white_balance: GreyWorld::default(),
            focus,
            manual: Manual::default(),
            want,
            want_focus: range.focus.map(|f| f.2),
            gains: [1.0; 3],
            steady: 0,
            written: VecDeque::new(),
        };
        // Written before the stream starts, so every frame has them.
        new.written.push_back((i64::MIN / 2, new.settings()));
        Some(new)
    }

    fn limits(range: &SensorRange, frame_ns: (f64, f64), gain: (f32, f32)) -> Option<ExposureLimits> {
        let height = i32::try_from(range.height).ok()?;
        let lines = |ns: f64| {
            let blank = ((ns / range.line_ns) as i32).saturating_sub(height).clamp(range.vblank.0, range.vblank.1);
            u32::try_from(height.checked_add(blank)?.checked_sub(range.exposure_margin)?).ok()
        };
        Some(ExposureLimits {
            min_lines: u32::try_from(range.min_exposure_lines).ok()?.max(1),
            fast_lines: lines(frame_ns.0)?,
            max_lines: lines(frame_ns.1.max(frame_ns.0))?,
            min_gain: gain.0,
            fast_gain: Self::FAST_GAIN.clamp(gain.0, gain.1),
            max_gain: gain.1 * Self::DIGITAL_GAIN,
        })
    }

    /// Settings to write before the stream starts.
    pub fn initial(&self) -> Settings {
        self.settings()
    }

    /// Current exposure, for starting the next stream with it.
    pub fn exposure(&self) -> Exposure {
        self.want
    }

    pub fn focus(&self) -> Option<i32> {
        self.want_focus
    }

    /// Red, green and blue gains.
    pub fn white_balance(&self) -> [f32; 3] {
        self.gains
    }

    pub fn set_manual(&mut self, manual: Manual) {
        self.manual = manual;
        // More than three stops only makes sense with manual exposure.
        let stops = if manual.exposure_compensation.is_finite() { manual.exposure_compensation } else { 0.0 };
        self.exposure.set_target((Self::TARGET * stops.clamp(-3.0, 3.0).exp2()).min(0.9));
        self.steady = 0;
        let limits = self.exposure.limits();
        if let Some(us) = manual.exposure_us {
            self.want.lines = (f64::from(us) * 1000.0 / self.range.line_ns) as u32;
        }
        if let Some(gain) = manual.gain {
            self.want.gain = gain;
        }
        self.want = limits.nearest(self.want);
        if let (Some(position), Some((min, max, _))) = (manual.focus, self.range.focus) {
            self.want_focus = Some(position.clamp(min, max));
        }
    }

    /// Search for the best focus again.
    pub fn trigger_focus(&mut self) {
        if let Some(focus) = &mut self.focus {
            focus.trigger();
        }
    }

    fn settings(&self) -> Settings {
        let r = &self.range;
        let limits = self.exposure.limits();
        let lines = self.want.lines as i32;
        let frame = (limits.fast_lines as i32).max(lines) + r.exposure_margin;
        Settings {
            vblank: (frame - r.height as i32).clamp(r.vblank.0, r.vblank.1),
            exposure_lines: lines,
            gain_code: self.model.code(self.want.gain).clamp(r.gain_code.0, r.gain_code.1),
            focus: self.want_focus,
        }
    }

    /// The newest settings that frame `sequence` can show, for a setting with `delay`.
    fn shown(&self, sequence: u32, delay: u32) -> Settings {
        let visible = |&&(at, _): &&(i64, Settings)| at + i64::from(delay) <= i64::from(sequence);
        self.written.iter().rev().find(visible).or(self.written.front()).map_or_else(|| self.settings(), |w| w.1)
    }

    /// The exposure that frame `sequence` was taken with.
    pub fn used(&self, sequence: u32) -> Exposure {
        Exposure {
            lines: self.shown(sequence, self.delays.0).exposure_lines as u32,
            gain: self.model.gain(self.shown(sequence, self.delays.1).gain_code),
        }
    }

    /// Frame `sequence` is complete. Write the returned settings now.
    pub fn frame_done(&mut self, sequence: u32) -> Option<Settings> {
        let new = self.settings();
        if self.written.back().is_some_and(|w| w.1 == new) {
            return None;
        }
        self.written.push_back((sequence.into(), new));
        // Longer than any delay plus the frames that wait for the ISP.
        if self.written.len() > 16 {
            self.written.pop_front();
        }
        Some(new)
    }

    pub fn processing(&self, sequence: u32) -> Processing {
        // Fills in for whatever the sensor does not provide yet or cannot provide.
        let missing = (self.want.total() / self.used(sequence).total()) as f32;
        Processing {
            digital_gain: missing.clamp(1.0, Self::DIGITAL_GAIN),
            white_balance: self.gains,
            colour_matrix: self.matrix,
        }
    }

    pub fn measured(&mut self, stats: &FrameStats) {
        let used = self.used(stats.sequence);
        if self.manual.exposure_us.is_none() && self.manual.gain.is_none() {
            let new = self.exposure.update(stats, used);
            let change = (new.total() / self.want.total() - 1.0).abs();
            self.steady = if change < 0.1 { self.steady + 1 } else { 0 };
            // `used` can mix settings of two writes while their delays differ, so do not
            // adopt it without need.
            if change > 0.05 {
                self.want = new;
            }
        } else {
            self.steady += 1;
        }
        self.gains = match self.manual.white_balance {
            Some(gains) => gains.map(|g| if g.is_finite() { g.clamp(0.1, 8.0) } else { 1.0 }),
            None => self.white_balance.update(stats).gains,
        };
        let position = self.shown(stats.sequence, 1).focus;
        if let (Some(focus), Some(position), None) = (&mut self.focus, position, self.manual.focus) {
            if self.steady >= Self::FOCUS_AFTER {
                self.want_focus = focus.update(stats, position).or(self.want_focus);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Pixel 4a's rear preview mode.
    const RANGE: SensorRange = SensorRange {
        height: 1136,
        line_ns: 6775.86,
        min_exposure_lines: 4,
        exposure_margin: 10,
        vblank: (92, 64389),
        gain_code: (0, 448),
        focus: Some((0, 4095, 1817)),
    };
    const FRAME_NS: (f64, f64) = (1e9 / 30.0, 1e9 / 15.0);

    fn tuning(exposure_delay: u32, gain_delay: u32) -> Tuning {
        Tuning::parse(&format!(
            "bit_depth = 10\nblack_level = [64, 64, 64, 64]\ngain = {{ m0 = 0, c0 = 512, m1 = -1, c1 = 512 }}\n\
             exposure_delay = {exposure_delay}\ngain_delay = {gain_delay}\n"
        ))
        .unwrap()
    }

    /// A sensor that applies settings late, in front of an even scene.
    struct Sensor {
        delays: (usize, usize),
        history: Vec<Settings>,
    }

    impl Sensor {
        fn settings(&self, delay: usize) -> Settings {
            self.history[(self.history.len() - 1).saturating_sub(delay)]
        }

        /// Raw brightness and the vblank of the current frame.
        fn expose(&self, scene: f64, model: GainModel) -> f64 {
            let lines = self.settings(self.delays.0).exposure_lines;
            let gain = model.gain(self.settings(self.delays.1).gain_code);
            (scene * f64::from(lines) * f64::from(gain)).min(1.0)
        }
    }

    /// Picture brightness after the ISP for each frame. Statistics arrive one frame late.
    fn run(control: &mut ControlLoop, sensor: &mut Sensor, scenes: impl Iterator<Item = f64>) -> Vec<f64> {
        let model = control.model;
        let mut late: Option<FrameStats> = None;
        let start = sensor.history.len() as u32;
        let shown = scenes.zip(start..).map(|(scene, sequence)| {
            let raw = sensor.expose(scene, model);
            // `history` gains one entry per frame, so an entry pushed now shows `delay` frames later.
            let next = control.frame_done(sequence).unwrap_or(*sensor.history.last().unwrap());
            sensor.history.push(next);
            let output = raw * f64::from(control.processing(sequence).digital_gain);
            let mut luma_histogram = vec![0; 1024];
            luma_histogram[(raw * 1023.0).round() as usize] = 1000;
            let stats = FrameStats { sequence, luma_histogram, mean_rgb: [0.1, 0.2, 0.1], sharpness: 0.1 };
            if let Some(stats) = late.replace(stats) {
                control.measured(&stats);
            }
            output
        });
        shown.collect()
    }

    #[test]
    fn exposure_converges_for_real_delays() {
        // Bright sun to a dim room, relative to one line at gain 1.
        for (exposure_delay, gain_delay) in [(2, 2), (3, 3), (2, 1), (1, 1)] {
            let tuning = tuning(exposure_delay, gain_delay);
            for scene in [2e-2, 1e-3, 1e-4, 1e-5] {
                let range = SensorRange { focus: None, ..RANGE };
                let mut control = ControlLoop::new(range, Some(&tuning), FRAME_NS, None).unwrap();
                let delays = (exposure_delay as usize - 1, gain_delay as usize - 1);
                let mut sensor = Sensor { delays, history: vec![control.initial()] };
                let seen = run(&mut control, &mut sensor, std::iter::repeat_n(scene, 60));
                let good = |v: &f64| (v / f64::from(ControlLoop::TARGET) - 1.0).abs() < 0.12;
                let settled = seen.iter().position(good).unwrap_or(99);
                let case = format!("delays {exposure_delay}/{gain_delay}, scene {scene}: {seen:.3?}");
                assert!(settled < 25, "{case}");
                assert!(seen[30..].iter().all(good), "{case}");
                assert!(control.frame_done(1000).is_none(), "still moving, {case}");
            }
        }
    }

    #[test]
    fn a_light_change_does_not_make_it_swing() {
        let tuning = tuning(2, 2);
        let mut control = ControlLoop::new(RANGE, Some(&tuning), FRAME_NS, None).unwrap();
        let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
        run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 40));
        let seen = run(&mut control, &mut sensor, std::iter::repeat_n(3e-4, 40));
        // Too bright at first. It may come down in steps, but not undershoot.
        assert!(seen[0] > 0.4, "{seen:.3?}");
        assert!(seen.iter().all(|v| *v > 0.14), "{seen:.3?}");
        assert!(seen[20..].iter().all(|v| (0.14..0.18).contains(v)), "{seen:.3?}");
    }

    #[test]
    fn frame_rate_drops_only_when_gain_runs_out() {
        let tuning = tuning(2, 2);
        let frame = |scene: f64| {
            let mut control = ControlLoop::new(RANGE, Some(&tuning), FRAME_NS, None).unwrap();
            let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
            run(&mut control, &mut sensor, std::iter::repeat_n(scene, 60));
            let s = control.initial();
            assert!(s.exposure_lines + RANGE.exposure_margin <= s.vblank + RANGE.height as i32);
            (f64::from(s.vblank + RANGE.height as i32) * RANGE.line_ns / 1e6, s.gain_code)
        };
        let (bright_ms, code) = frame(1e-4);
        assert!((bright_ms - 33.3).abs() < 0.1 && code == 0, "{bright_ms} ms, {code}");
        let (dim_ms, code) = frame(6e-6);
        assert!((dim_ms - 33.3).abs() < 0.1 && code > 400, "{dim_ms} ms, {code}");
        let (dark_ms, code) = frame(1e-7);
        assert!((dark_ms - 66.6).abs() < 0.2 && code == 448, "{dark_ms} ms, {code}");
    }

    #[test]
    fn manual_values_win() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        control.set_manual(Manual {
            exposure_us: Some(10_000),
            gain: Some(2.0),
            white_balance: Some([2.0, 1.0, f32::NAN]),
            focus: Some(99_999),
            ..Default::default()
        });
        let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
        run(&mut control, &mut sensor, std::iter::repeat_n(1e-7, 20));
        let s = control.initial();
        assert_eq!((s.exposure_lines, s.gain_code, s.focus), (1475, 256, Some(4095)));
        assert_eq!(control.processing(25).white_balance, [2.0, 1.0, 1.0]);
        // Back to automatic.
        control.set_manual(Manual { exposure_compensation: 1.0, ..Default::default() });
        let seen = run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 60));
        assert!((seen[59] / 0.32 - 1.0).abs() < 0.12, "{seen:.3?}");
    }

    #[test]
    fn works_without_tuning_and_without_a_lens() {
        let range = SensorRange { focus: None, ..RANGE };
        let mut control = ControlLoop::new(range, None, FRAME_NS, None).unwrap();
        let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
        let seen = run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 40));
        assert!((seen[39] / 0.16 - 1.0).abs() < 0.12, "{seen:.3?}");
        assert_eq!((control.initial().gain_code, control.initial().focus), (0, None));
        assert!(ControlLoop::new(SensorRange { exposure_margin: 99_999, ..RANGE }, None, FRAME_NS, None).is_none());
    }
}
