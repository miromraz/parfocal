use crate::white_balance::{LightLine, Warmth};
use crate::{
    light_index, AutoFocus, AutoWhiteBalance, ContrastFocus, Decision, Exposure, ExposureLimits, FocusState,
    FrameStats, GainModel, GreyWorld, Light, MeanLumaExposure, Touch, Tuning,
};
use std::collections::VecDeque;

/// In the driver's units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SensorRange {
    pub height: u32,
    pub line_ns: f64,
    pub min_exposure_lines: i32,
    pub exposure_step: i32,
    pub exposure_margin: i32,
    pub vblank: (i32, i32),
    pub vblank_step: i32,
    pub gain_code: (i32, i32),
    pub gain_step: i32,
    /// The codes for no digital gain and for the most, if the sensor has that.
    pub digital_gain: Option<(i32, i32)>,
    /// Lowest, highest and default lens position, for use with the range in the tuning file.
    pub focus: Option<(i32, i32, i32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub vblank: i32,
    pub exposure_lines: i32,
    pub gain_code: i32,
    /// Our own control leaves this gain to the ISP, which has no delay.
    pub digital_gain: Option<i32>,
    pub focus: Option<i32>,
    /// See [`Decision::merge`]. The sensor takes only this then.
    pub merge: Option<[u16; 20]>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Processing {
    pub exposure: Exposure,
    pub focus: Option<i32>,
    pub digital_gain: f32,
    pub white_balance: [f32; 3],
    pub shading_mix: f32,
    pub colour_matrix: [[f32; 3]; 3],
    pub light: Option<Light>,
    pub decided_from: Option<u32>,
    pub series: Option<u8>,
    view: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reached {
    pub exposure: Exposure,
    pub white_balance: Option<[f32; 3]>,
    pub focus: Option<(i32, bool)>,
    /// See [`ControlLoop::wide`].
    pub wide: bool,
    pub settled: bool,
}

impl From<Exposure> for Reached {
    fn from(exposure: Exposure) -> Self {
        Self { exposure, white_balance: None, focus: None, wide: false, settled: true }
    }
}

/// Which part of the picture counts for the exposure. Only a control service knows these.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Metering {
    /// That of the stream's kind.
    #[default]
    Auto,
    Matrix,
    Centre,
    Spot,
}

/// `None` leaves the value to the automatic control.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Manual {
    pub exposure_us: Option<u32>,
    pub gain: Option<f32>,
    /// In stops.
    pub exposure_compensation: f32,
    pub white_balance: Option<[f32; 3]>,
    /// Factors for red and blue on top of the automatic white balance.
    pub white_shift: Option<[f32; 2]>,
    pub focus: Option<i32>,
    pub lock_time: bool,
    pub lock_gain: bool,
    pub lock_white: bool,
    /// The caller has to give the ISP the position of the spot.
    pub spot: bool,
    pub focus_once: bool,
    pub flat: bool,
    pub metering: Metering,
}

/// Runs exposure, white balance and focus for one stream.
///
/// For every finished frame, call `frame_done` and write what it returns at once, then `processing`,
/// then `measured`. `since_ns` is the time since the finished frame started: settings that arrive
/// after the start of the next frame show a frame later.
pub struct ControlLoop {
    range: SensorRange,
    model: GainModel,
    delays: (u32, u32),
    /// How long before the next frame the sensor takes new settings.
    early_ns: f64,
    line: Option<LightLine>,
    /// White balance, temperature and colour matrix while they are locked.
    white: Option<([f32; 3], f32, Option<[f32; 9]>)>,
    matrix: [[f32; 3]; 3],
    warmth: Option<Warmth>,
    exposure: MeanLumaExposure,
    white_balance: GreyWorld,
    focus: Option<ContrastFocus>,
    manual: Manual,
    want: Exposure,
    want_focus: Option<i32>,
    whole: bool,
    view: u32,
    steady: u32,
    /// For how many more decisions a touch counts as changed, see CHANGED_NS.
    changed: u32,
    /// The last frame that the control service measured before the latest touch.
    untouched: Option<u32>,
    every: u32,
    measured: u32,
    /// Separate, so that a driver adjustment does not cause a retry.
    requested: Option<Settings>,
    written: VecDeque<Written>,
    coming: VecDeque<Decision>,
    decision: Option<Decision>,
    series: VecDeque<(u8, Decision)>,
    special: Option<(u8, Decision)>,
    halves: bool,
    most_lines: i32,
    guided: Option<FocusState>,
    lens: Option<(f64, i32)>,
    wide: bool,
    settled: bool,
}

#[derive(Debug, Clone, Copy)]
struct Written {
    after: i64,
    /// In frames from the start of frame 0.
    at: f64,
    settings: Settings,
    decision: Option<Decision>,
    series: Option<u8>,
}

impl ControlLoop {
    /// Most sensors here need two frames. Measure others with `parfocal-ctl measure-delays`.
    const DEFAULT_DELAY: u8 = 2;
    /// Up to this gain, a short frame time is worth more than less noise.
    const FAST_GAIN: f32 = 8.0;
    const DIGITAL_GAIN: f32 = 4.0;
    const TARGET: f32 = 0.16;
    const FOCUS_AFTER: u32 = 4;
    /// The five raw frames that wait for a photo, and the delay of a sensor.
    const SETTLED_AFTER: u32 = 7;
    /// For a lens move. Measured on a Galaxy A52 at 240 frames a second: nothing after 4 ms, all after 12 ms.
    const LENS_NS: f64 = 12e6;
    /// The same with 240 frames a second.
    const LENS_FRAMES: u32 = 3;
    /// The middle of a picture is exposed that long after its start, in frames.
    const MIDDLE: f64 = 0.3;
    const WRITE_NS: f64 = 1e6;
    const CHANGED_NS: f64 = 0.5e9;
    const HIGHEST_GAIN: f32 = 256.0;
    /// Parts of the picture that make a scene wide. Three quarters of each keep it so. Measured on a Galaxy
    /// A52: at least 1.3 % and 15 % with large white parts in dark surroundings, and at most 0.7 % white without.
    const WHITE_CELLS: f32 = 0.01;
    const DARK_CELLS: f32 = 0.1;

    /// Meter only ISP gain and white balance. One whole frame is the exposure unit.
    /// No settings from this loop go to the sensor.
    pub fn software(frame_ns: f64) -> Option<Self> {
        let fixed = SensorRange {
            height: 1,
            line_ns: frame_ns,
            min_exposure_lines: 1,
            exposure_step: 1,
            exposure_margin: 0,
            vblank: (0, 0),
            vblank_step: 1,
            gain_code: (0, 0),
            gain_step: 1,
            digital_gain: None,
            focus: None,
        };
        Self::new(fixed, None, (frame_ns, frame_ns), Some(Exposure { lines: 1, gain: 1. }.into()))
    }

    /// The usual and the longest frame time: in the dark the frame rate drops.
    pub fn new(
        mut range: SensorRange,
        tuning: Option<&Tuning>,
        frame_ns: (f64, f64),
        start: Option<Reached>,
    ) -> Option<Self> {
        range.focus = range
            .focus
            .zip(tuning.and_then(|t| t.lens))
            .map(|(driver, lens)| (lens.min.max(driver.0), lens.max.min(driver.1), lens.default));
        if range.height == 0
            || !range.line_ns.is_finite()
            || range.line_ns <= 0.0
            || !frame_ns.0.is_finite()
            || !frame_ns.1.is_finite()
            || frame_ns.0 <= 0.0
            || frame_ns.1 < frame_ns.0
            || range.min_exposure_lines < 1
            || range.exposure_margin < 0
            || range.vblank.0 < 0
            || range.vblank.0 > range.vblank.1
            || range.digital_gain.is_some_and(|(unity, max)| unity <= 0 || unity > max)
            || range.focus.is_some_and(|(min, max, default)| !(min..=max).contains(&default))
        {
            return None;
        }
        range.exposure_step = range.exposure_step.max(1);
        range.vblank_step = range.vblank_step.max(1);
        range.gain_step = range.gain_step.max(1);
        range.vblank.1 -= (range.vblank.1 - range.vblank.0) % range.vblank_step;
        let model = tuning.map_or(GainModel { m0: 0, c0: 1, m1: 0, c1: 1 }, |t| t.gain);
        let limits = Self::limits(&range, frame_ns, model.range(range.gain_code)?)?;
        let mut exposure = MeanLumaExposure::new(limits, Self::TARGET)?;
        if let Some(plan) = tuning.and_then(|t| t.exposure.clone()) {
            exposure.follow(plan, range.line_ns);
        }
        let delay = |d: Option<u8>| u32::from(d.unwrap_or(Self::DEFAULT_DELAY));
        let delays = (delay(tuning.and_then(|t| t.exposure_delay)), delay(tuning.and_then(|t| t.gain_delay)));
        if delays.0 == 0 || delays.1 == 0 {
            return None;
        }
        let identity = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let matrix = tuning.and_then(Tuning::matrix).unwrap_or(identity);
        let first = Exposure { lines: limits.fast_lines / 3, gain: limits.min_gain * 2.0 };
        let want = start.map_or(limits.nearest(first), |s| exposure.split(limits.nearest(s.exposure).total()));
        let mut focus = match range.focus {
            Some((min, max, default)) => Some(ContrastFocus::new((min, max), default)?),
            None => None,
        };
        let mut want_focus = range.focus.map(|f| f.2);
        if let (Some(focus), Some((position, found))) = (&mut focus, start.and_then(|s| s.focus)) {
            focus.resume((position, found));
            want_focus = focus.settled().map(|f| f.0);
        }
        let gains = start.and_then(|s| s.white_balance);
        let mut new = Self {
            range,
            model,
            delays,
            early_ns: if tuning.is_some_and(|t| t.takes_settings_early) {
                f64::from(range.vblank.0) * range.line_ns
            } else {
                0.0
            },
            white: None,
            line: tuning.and_then(|t| t.calibration.as_ref()).map(LightLine::new),
            matrix,
            warmth: tuning.and_then(Tuning::warmth),
            exposure,
            white_balance: GreyWorld { gains, response: tuning.and_then(|t| t.colour_response) },
            focus,
            manual: Manual::default(),
            want,
            want_focus,
            whole: gains.is_some(),
            view: 0,
            steady: 0,
            changed: 0,
            untouched: None,
            every: ((1e9 / 30.0 / frame_ns.0).round() as u32).max(1),
            measured: 0,
            requested: None,
            written: VecDeque::new(),
            coming: VecDeque::new(),
            series: VecDeque::new(),
            special: None,
            decision: None,
            halves: false,
            most_lines: limits.max_lines as i32,
            guided: None,
            lens: None,
            wide: start.is_some_and(|s| s.wide),
            settled: start.is_some_and(|s| s.settled),
        };
        let settings = new.settings();
        new.written.push_back(Written { after: i64::MIN / 2, at: f64::MIN, settings, decision: None, series: None });
        Some(new)
    }

    /// Expose for whole flashes of lamps at this mains frequency. Call it before `initial`.
    pub fn avoid_bands(&mut self, mains_hz: u32) {
        self.exposure.avoid_bands(mains_hz, self.range.line_ns);
        self.want = self.exposure.split(self.want.total());
        self.start_over();
    }

    /// Needs a decision from outside, our own control does not make use of it.
    pub fn allow(&mut self, exposure_us: f64) {
        self.most_lines = self.lines(exposure_us).max(self.exposure.limits().max_lines as i32);
        if self.requested.is_none() {
            self.start_over();
        }
    }

    pub fn share(&mut self, halves: bool) {
        self.halves = halves;
    }

    pub fn shares(&self) -> bool {
        self.halves
    }

    fn limits(range: &SensorRange, frame_ns: (f64, f64), gain: (f32, f32)) -> Option<ExposureLimits> {
        let height = i32::try_from(range.height).ok()?;
        let lines = |ns: f64| {
            let blank =
                ((ns / range.line_ns).ceil() as i32).saturating_sub(height).clamp(range.vblank.0, range.vblank.1);
            u32::try_from(height.checked_add(blank)?.checked_sub(range.exposure_margin)?).ok()
        };
        Some(ExposureLimits {
            min_lines: range.min_exposure_lines as u32,
            fast_lines: lines(frame_ns.0)?,
            max_lines: lines(frame_ns.1)?,
            min_gain: gain.0,
            fast_gain: Self::FAST_GAIN.clamp(gain.0, gain.1),
            max_gain: gain.1 * Self::DIGITAL_GAIN,
        })
    }

    pub fn initial(&self) -> Settings {
        self.settings()
    }

    pub fn reached(&self) -> Reached {
        let found = |state| self.want_focus.map(|position| (position, state == FocusState::Focused));
        Reached {
            exposure: self.want,
            white_balance: self.white_balance.gains.filter(|_| self.whole),
            focus: self.guided.map_or_else(|| self.focus.as_ref().and_then(ContrastFocus::settled), found),
            wide: self.wide,
            settled: self.settled,
        }
    }

    fn gains(&self) -> [f32; 3] {
        let automatic = || self.white_balance.gains.map(|g| self.warmth.map_or(g, |w| w.keep(g)));
        self.manual_gains().or_else(automatic).unwrap_or([1.0; 3])
    }

    fn manual_gains(&self) -> Option<[f32; 3]> {
        let valid = |g: f32| if g.is_finite() { g.clamp(0.1, 8.0) } else { 1.0 };
        self.manual.white_balance.map(|m| m.map(valid))
    }

    /// Manual values still win. A decision before `initial` is in force from the start.
    pub fn follow(&mut self, mut decision: Decision) -> Decision {
        if self.manual.lock_white {
            let now = (decision.white_balance, decision.light.temperature_k, decision.light.matrix);
            (decision.white_balance, decision.light.temperature_k, decision.light.matrix) =
                *self.white.get_or_insert(now);
        } else {
            self.white = None;
        }
        self.changed = match decision.touch {
            Touch::Changed => (Self::CHANGED_NS / self.frame_ns(decision.sequence)).ceil() as u32,
            _ => self.changed.saturating_sub(1),
        };
        self.white_balance.gains = Some(decision.white_balance);
        self.whole = true;
        self.steady = if decision.settled { self.steady.saturating_add(1) } else { 0 };
        self.settled |= self.steady >= Self::SETTLED_AFTER;
        let held = self.held();
        if held.0.is_some() && held.1.is_some() && decision.merge.is_none() {
            let used = self.processing(decision.sequence);
            let light = |lines: u32, gain: f32| light_index(f64::from(lines) * self.range.line_ns, gain.into()) as f32;
            let mut corrected = decision;
            corrected.light.lux += light(used.exposure.lines, used.exposure.gain * used.digital_gain)
                - light(decision.exposure_lines, decision.gain * decision.isp_gain);
            let decision = self.by_hand(corrected).unwrap_or(corrected);
            self.decision = Some(decision);
            if self.requested.is_none() {
                self.start_over();
            }
            return decision;
        }
        if held != (None, None) && !self.halves && decision.merge.is_none() {
            self.decision = Some(decision);
            return decision;
        }
        let decision = self.by_hand(decision).unwrap_or(decision);
        let gain = decision.gain * decision.isp_gain;
        let want = self.exposure.limits().nearest(Exposure { lines: decision.exposure_lines, gain });
        self.want = Exposure {
            lines: held.0.map_or(want.lines, |_| self.want.lines),
            gain: held.1.map_or(want.gain, |_| self.want.gain),
        };
        if self.requested.is_none() {
            self.decision = Some(decision);
            self.start_over();
        } else {
            self.coming.push_back(decision);
        }
        decision
    }

    pub fn unfollow(&mut self) {
        self.coming.clear();
        self.decision = None;
        self.halves = false;
    }

    /// Lowest, highest and default. `None` means fixed focus.
    pub fn lens_range(&self) -> Option<(i32, i32, i32)> {
        self.range.focus
    }

    pub fn follow_focus(&mut self, position: Option<i32>, state: FocusState) {
        if let (Some(position), Some((min, max, _)), None) = (position, self.range.focus, self.manual.focus) {
            self.want_focus = Some(position.clamp(min, max));
        }
        self.guided = Some(state);
        if self.requested.is_none() {
            self.start_over();
        }
    }

    pub fn unfollow_focus(&mut self) {
        if let (Some(FocusState::Focused), Some(position), Some(focus)) =
            (self.guided.take(), self.want_focus, &mut self.focus)
        {
            focus.resume((position, true));
        }
    }

    /// Microseconds and gain. A lock of both is not included, the service sees to that.
    pub fn held(&self) -> (Option<f64>, Option<f32>) {
        let m = &self.manual;
        if m.exposure_us.is_none() && m.gain.is_none() && m.lock_time == m.lock_gain {
            return (None, None);
        }
        // The service holds the other half itself.
        if self.halves && m.lock_time && m.lock_gain && m.exposure_us.is_some() != m.gain.is_some() {
            return (m.exposure_us.map(f64::from), m.gain);
        }
        let now = f64::from(self.want.lines) * self.range.line_ns / 1000.0;
        let time = m.exposure_us.map(f64::from).or(m.lock_time.then_some(now));
        (time, m.gain.or(m.lock_gain.then_some(self.want.gain)))
    }

    /// In microseconds.
    pub fn longest_us(&self) -> f64 {
        f64::from(self.most_lines) * self.range.line_ns / 1000.0
    }

    fn outside(&self) -> Option<Decision> {
        let usual = || self.decision.and_then(|d| self.by_hand(d));
        self.special.map(|(_, decision)| decision).or_else(usual)
    }

    /// A longer time than the stream can have becomes gain. `None` for our own control.
    pub fn by_hand(&self, d: Decision) -> Option<Decision> {
        let (longest, over) = (self.longest_us(), d.exposure_lines as i32 > self.most_lines);
        match self.held() {
            (None, None) => Some(d),
            _ if d.merge.is_some() => Some(d),
            (Some(us), Some(gain)) if us > longest => {
                let gain = (f64::from(gain) * us / longest) as f32;
                Some(self.filled(d, longest, gain.min(Self::HIGHEST_GAIN)))
            }
            (Some(us), Some(gain)) => Some(self.filled(d, us, gain)),
            _ if !self.halves => None,
            (Some(us), None)
                if over
                    || self.lines(us.min(longest)).abs_diff(d.exposure_lines as i32) > 2 + d.exposure_lines / 100 =>
            {
                Some(self.stretched(d, us.min(longest)))
            }
            _ if over => Some(self.filled(d, longest, d.gain * d.isp_gain)),
            _ => Some(d),
        }
    }

    pub fn long(&self) -> Option<Decision> {
        let (us, gain) = self.held();
        let (us, d) = (us.filter(|us| self.lines(*us) > self.most_lines)?, self.decision?);
        match gain {
            Some(gain) => Some(self.filled(d, us, gain)),
            None => self.halves.then(|| self.stretched(d, us)),
        }
    }

    /// In microseconds.
    fn time(&self, d: &Decision) -> f64 {
        f64::from(d.exposure_lines) * self.range.line_ns / 1000.0
    }

    fn stretched(&self, d: Decision, exposure_us: f64) -> Decision {
        let gain = f64::from(d.gain * d.isp_gain) * self.time(&d) / exposure_us;
        let mut new = self.filled(d, exposure_us, gain as f32);
        new.light.gain = (d.light.gain * new.light.gain / (d.gain * d.isp_gain)).max(1.0);
        new
    }

    fn filled(&self, base: Decision, exposure_us: f64, gain: f32) -> Decision {
        let mut d = self.exposed(base, exposure_us, gain);
        let rest = gain / d.gain;
        if rest > 1.02 {
            d.isp_gain = rest.min(Self::DIGITAL_GAIN);
        }
        d.light.gain = d.gain * d.isp_gain;
        d
    }

    /// The exposure of now with so many stops more light, for a frame of a series. The gain changes first.
    pub fn stops(&self, stops: f32) -> Decision {
        let now = self.settings();
        let sensor = self.model.gain(now.gain_code);
        let base = self.outside().unwrap_or(Decision {
            sequence: 0,
            frame: 0,
            frame_lines: 0,
            exposure_lines: now.exposure_lines as u32,
            gain_code: now.gain_code as u32,
            digital_gain_code: 0,
            exposure_ns: 0,
            gain: sensor,
            isp_gain: 1.0,
            predictive: 1.0,
            white_balance: self.gains(),
            light: Light {
                gain: sensor,
                lux: 0.0,
                temperature_k: 4000.0,
                contrast: 1.0,
                matrix: None,
                tones: None,
                notes: None,
                led: 0.0,
            },
            settled: true,
            bright: None,
            touch: Touch::None,
            merge: None,
        });
        let light = self.time(&base) * f64::from(base.gain) * f64::from(stops).exp2();
        let gain = (base.gain * stops.exp2()).max(self.exposure.limits().min_gain);
        self.exposed(base, light / f64::from(gain), gain)
    }

    /// One frame each. If the caller is slow, some can be missing and others there twice.
    pub fn series(&mut self, exposures: impl IntoIterator<Item = (u8, Decision)>) {
        self.series = exposures.into_iter().collect();
    }

    fn lines(&self, exposure_us: f64) -> i32 {
        let r = &self.range;
        let most = (i64::from(r.height) + i64::from(r.vblank.1)) as i32 - r.exposure_margin;
        let wanted = (exposure_us * 1000.0 / r.line_ns).round() as i32;
        self.stepped(wanted.clamp(r.min_exposure_lines, most))
    }

    fn gain_code(&self, gain: f32) -> i32 {
        let (min, max) = self.range.gain_code;
        let step = f64::from(self.range.gain_step);
        let steps = ((self.model.raw_code(gain) - f64::from(min)) / step).round();
        let last = f64::from(max.abs_diff(min) / self.range.gain_step as u32);
        (f64::from(min) + steps.clamp(0.0, last) * step) as i32
    }

    pub fn exposed(&self, base: Decision, exposure_us: f64, gain: f32) -> Decision {
        let (r, lines) = (&self.range, self.lines(exposure_us));
        // A sensor that counts to 65535 divides longer frames by a power of two, but not its margin.
        let margin = r.exposure_margin * (1 + 2 * (lines >> 16));
        let blank = (self.exposure.limits().fast_lines as i32).max(lines) + margin - r.height as i32;
        let vblank = (blank + (r.vblank.0 - blank).rem_euclid(r.vblank_step)).min(r.vblank.1);
        let gain_code = self.gain_code(gain);
        let analogue = self.model.gain(gain_code);
        let last = r.gain_code.1.abs_diff(gain_code) < r.gain_step as u32;
        let missing = if last { (gain / analogue).max(1.0) } else { 1.0 };
        let (digital_code, digital) = r.digital_gain.map_or((0, 1.0), |(none, most)| {
            let code = ((none as f32 * missing).round() as i32).clamp(none, most);
            (code, code as f32 / none as f32)
        });
        Decision {
            frame_lines: (r.height as i32 + vblank) as u32,
            exposure_lines: lines as u32,
            gain_code: gain_code as u32,
            digital_gain_code: digital_code as u32,
            exposure_ns: (f64::from(lines) * r.line_ns) as u64,
            gain: analogue * digital,
            isp_gain: 1.0,
            predictive: 1.0,
            ..base
        }
    }

    fn start_over(&mut self) {
        (self.written[0].settings, self.written[0].decision) = (self.settings(), self.outside());
    }

    /// The ISP measures another part of the picture from the next frame on.
    pub fn view_changed(&mut self) {
        self.view = self.view.wrapping_add(1);
        self.steady = 0;
        if let Some(focus) = &mut self.focus {
            focus.view_changed();
        }
    }

    pub fn set_manual(&mut self, manual: Manual) {
        if let (Some(_), None, Some(focus)) = (self.manual.focus, manual.focus, &mut self.focus) {
            if let Some(result) = focus.settled() {
                focus.resume(result);
            }
        }
        self.manual = manual;
        let stops = if manual.exposure_compensation.is_finite() { manual.exposure_compensation } else { 0.0 };
        self.exposure.compensate(stops.clamp(-3.0, 3.0).exp2());
        self.steady = 0;
        let limits = self.exposure.limits();
        if let Some(us) = manual.exposure_us {
            self.want.lines = self.stepped((f64::from(us) * 1000.0 / self.range.line_ns) as i32) as u32;
        }
        if let Some(gain) = manual.gain {
            self.want.gain = gain;
        }
        self.want = limits.nearest(self.want);
        if let (Some(position), Some((min, max, _))) = (manual.focus, self.range.focus) {
            self.want_focus = Some(position.clamp(min, max));
        }
        if let Some(focus) = &mut self.focus {
            focus.once = manual.focus_once;
        }
        if self.requested.is_none() {
            self.start_over();
        }
    }

    /// Whether the exposure has once stayed the same since the first start of the camera.
    pub fn settled(&self) -> bool {
        self.settled
    }

    /// A control service starts with an exposure of its own.
    pub fn settle_again(&mut self) {
        (self.settled, self.steady) = (false, 0);
    }

    /// Whether the scene has more range than one exposure: white parts and dark ones.
    pub fn wide(&self) -> bool {
        self.wide
    }

    pub fn manual(&self) -> &Manual {
        &self.manual
    }

    pub fn focus_state(&self) -> Option<FocusState> {
        let own = self.focus.as_ref().filter(|_| self.manual.focus.is_none())?;
        Some(self.guided.unwrap_or_else(|| own.state()))
    }

    /// `Changed` lasts for some frames, so that readers that come only now and then see it.
    pub fn touch(&self) -> Touch {
        let Some(decision) = self.decision else { return Touch::None };
        let touch = decision.touch;
        if touch != Touch::None && self.untouched.is_some_and(|last| decision.sequence <= last) {
            return Touch::Converging;
        }
        if touch != Touch::None && self.changed > 0 {
            return Touch::Changed;
        }
        touch
    }

    pub fn touched(&mut self, last: Option<u32>) {
        (self.untouched, self.changed) = (last, 0);
    }

    pub fn trigger_focus(&mut self) {
        if let (Some(focus), None) = (&mut self.focus, self.guided) {
            focus.trigger();
        }
    }

    fn stepped(&self, lines: i32) -> i32 {
        lines - (lines - self.range.min_exposure_lines) % self.range.exposure_step
    }

    fn settings(&self) -> Settings {
        let r = &self.range;
        if let Some(d) = self.outside() {
            let vblank = (d.frame_lines as i32).saturating_sub(r.height as i32).clamp(r.vblank.0, r.vblank.1);
            let longest = (r.height as i32).saturating_add(vblank) - r.exposure_margin;
            return Settings {
                vblank,
                exposure_lines: (d.exposure_lines as i32).min(longest).max(r.min_exposure_lines),
                gain_code: (d.gain_code as i32).clamp(r.gain_code.0, r.gain_code.1),
                digital_gain: r.digital_gain.map(|(min, max)| (d.digital_gain_code as i32).clamp(min, max)),
                focus: self.want_focus,
                merge: d.merge,
            };
        }
        let limits = self.exposure.limits();
        let hold_gain = self.manual.gain.is_some() || (self.manual.lock_gain && !self.manual.lock_time);
        // A longer shutter can overexpose, so gain makes up for the rest.
        let nearest = if hold_gain && self.manual.exposure_us.is_none() { r.exposure_step / 2 } else { 0 };
        let lines = self.stepped((self.want.lines as i32 + nearest).min(limits.max_lines as i32));
        let frame = (limits.fast_lines as i32).max(lines) + r.exposure_margin;
        let blank = frame - r.height as i32;
        let vblank = blank + (r.vblank.0 - blank).rem_euclid(r.vblank_step);

        let max_gain = limits.max_gain / Self::DIGITAL_GAIN;
        let gain_code = if limits.min_gain == max_gain {
            r.gain_code.0
        } else {
            let filled = (self.want.total() / f64::from(lines)) as f32;
            let gain = if hold_gain { self.want.gain } else { filled };
            self.gain_code(gain.min(max_gain))
        };
        let digital_gain = r.digital_gain.map(|(none, _)| none);
        Settings { vblank, exposure_lines: lines, gain_code, digital_gain, focus: self.want_focus, merge: None }
    }

    /// `settings` are the values that the driver accepted. `since_ns` is 0 for `initial`.
    pub fn accepted(&mut self, settings: Settings, since_ns: f64) {
        let after = self.written.back().map_or(0, |w| w.after);
        let frame_ns = u32::try_from(after).map_or(1.0, |sequence| self.frame_ns(sequence));
        let passed = u32::try_from(after).map_or(0, |sequence| self.started(sequence, since_ns));
        if let Some(code) = settings.focus.filter(|code| self.lens.is_none_or(|(_, last)| last != *code)) {
            let frames = |sequence| f64::from(sequence) + since_ns / self.frame_ns(sequence);
            self.lens = Some((u32::try_from(after).map_or(-1.0, frames), code));
        }
        if self.requested.is_none() {
            self.requested = Some(self.settings());
        }
        if let Some(last) = self.written.back_mut() {
            last.settings = settings;
            last.at += since_ns / frame_ns;
            last.after += i64::from(passed);
        }
    }

    /// How many frames after `sequence` are too early for settings that arrive now.
    fn started(&self, sequence: u32, since_ns: f64) -> u32 {
        ((since_ns + self.early_ns) / self.frame_ns(sequence)) as u32
    }

    pub fn frame_ns(&self, sequence: u32) -> f64 {
        // The length of a frame changes one frame before the exposure.
        let blank = self.visible(sequence, self.delays.0 - 1).settings.vblank;
        (f64::from(self.range.height) + f64::from(blank)) * self.range.line_ns
    }

    pub fn longest_frame_ns(&self) -> f64 {
        let blank = self.written.iter().map(|w| w.settings.vblank).max().unwrap_or(0);
        (f64::from(self.range.height) + f64::from(blank)) * self.range.line_ns
    }

    /// Where the lens was sent last, and when, in frames from the start of frame 0. That is
    /// before 0 when nothing moved it since the stream started.
    pub fn lens(&self) -> Option<(f64, i32)> {
        self.lens
    }

    fn visible(&self, sequence: u32, delay: u32) -> Written {
        let visible = |w: &&Written| w.after + i64::from(delay) <= i64::from(sequence);
        *self.written.iter().rev().find(visible).unwrap_or(&self.written[0])
    }

    /// Where the lens was in a frame. Settings often arrive at the border of two frames.
    fn lens_in(&self, sequence: u32) -> Option<i32> {
        let lag = Self::LENS_NS / self.frame_ns(sequence) - Self::MIDDLE;
        let there = |w: &&Written| w.at + lag <= f64::from(sequence);
        self.written.iter().rev().find(there).unwrap_or(&self.written[0]).settings.focus
    }

    fn used(&self, sequence: u32) -> Exposure {
        Exposure {
            lines: self.visible(sequence, self.delays.0).settings.exposure_lines as u32,
            gain: self.model.gain(self.visible(sequence, self.delays.1).settings.gain_code),
        }
    }

    pub fn applied(&self, sequence: u32) -> Settings {
        let gain_code = self.visible(sequence, self.delays.1).settings.gain_code;
        let focus = self.lens_in(sequence);
        Settings { gain_code, focus, ..self.visible(sequence, self.delays.0).settings }
    }

    pub fn frame_done(&mut self, sequence: u32, since_ns: f64) -> Option<Settings> {
        let started = self.started(sequence, since_ns + Self::WRITE_NS);
        let shows = sequence + started + self.delays.0;
        while let Some(next) = self.coming.front().copied().filter(|d| d.frame <= shows) {
            self.decision = Some(next);
            self.coming.pop_front();
        }
        self.special = self.series.pop_front();
        let (new, decision, series) = (self.settings(), self.outside(), self.special.map(|(number, _)| number));
        let previous = self.requested.replace(new).unwrap_or(self.written[0].settings);
        if previous == new && self.written.back().is_some_and(|w| (w.decision, w.series) == (decision, series)) {
            return None;
        }
        let settings = if previous == new { self.written.back().map_or(new, |w| w.settings) } else { new };
        // Only a sensor write gets its time corrected in accepted().
        let after = if previous == new { sequence + started } else { sequence };
        self.written.push_back(Written { after: after.into(), at: after.into(), settings, decision, series });
        if self.written.len() > self.delays.0.max(self.delays.1).max(Self::LENS_FRAMES) as usize + 4 + 1 {
            self.written.pop_front();
        }
        Some(new).filter(|_| previous != new)
    }

    pub fn processing(&self, sequence: u32) -> Processing {
        let focus = self.lens_in(sequence);
        let exposure = self.used(sequence);
        let Written { decision, series, .. } = self.visible(sequence, self.delays.0);
        let mut white_balance = decision
            .map_or_else(|| self.gains(), |d| self.manual_gains().unwrap_or(d.white_balance).map(|g| g * d.predictive));
        let shading_mix = self.line.map_or(0., |l| l.position(white_balance));
        if let (Some([red, blue]), None) = (self.manual.white_shift, self.manual.white_balance) {
            white_balance[0] *= red;
            white_balance[2] *= blue;
        }
        let colour_matrix = self.line.map_or(self.matrix, |l| l.matrix(shading_mix));
        if let Some(d) = decision {
            return Processing {
                exposure: Exposure { gain: d.gain, ..exposure },
                focus,
                digital_gain: d.isp_gain,
                white_balance,
                shading_mix,
                colour_matrix,
                light: Some(d.light),
                decided_from: Some(d.sequence),
                series,
                view: self.view,
            };
        }
        let missing = match self.manual.gain {
            Some(_) => self.want.gain / exposure.gain,
            None => (self.want.total() / exposure.total()) as f32,
        };
        Processing {
            exposure,
            focus,
            digital_gain: missing.clamp(1.0, Self::DIGITAL_GAIN),
            white_balance,
            shading_mix,
            colour_matrix,
            light: None,
            decided_from: None,
            series,
            view: self.view,
        }
    }

    pub fn measured(&mut self, stats: &FrameStats, used: &Processing) {
        if stats.mean_luma().is_none() {
            return;
        }
        if used.view != self.view || used.series.is_some() {
            return;
        }
        self.measured = self.measured.wrapping_add(1);
        if self.measured % self.every != 0 {
            return;
        }
        let part = |is: fn(&[f32; 3]) -> bool| {
            stats.cells.rgb.iter().filter(|cell| is(cell)).count() as f32 / stats.cells.rgb.len().max(1) as f32
        };
        let (white, dark) = (part(|c| c.iter().any(|v| *v > 0.9)), part(|c| c.iter().sum::<f32>() < 0.06));
        let enough = if self.wide { 0.75 } else { 1.0 };
        self.wide = white >= enough * Self::WHITE_CELLS && dark >= enough * Self::DARK_CELLS;
        if self.outside().is_none() {
            self.expose(stats, used);
        }
        if self.decision.is_none() && (!self.manual.spot || !self.whole) {
            if !(self.manual.lock_white && self.whole) {
                self.white_balance.update(stats);
            }
            if let Some(line) = self.line {
                self.white_balance.gains = self.white_balance.gains.map(|g| line.balance(g));
            }
            self.whole |= !self.manual.spot && self.white_balance.gains.is_some();
        }
        let written = self.requested.map_or(self.written[0].settings.focus, |r| r.focus);
        let own = self.manual.focus.is_none() && self.guided.is_none();
        if let (Some(focus), Some(position), true) = (&mut self.focus, used.focus, own) {
            if focus.ready(self.steady >= Self::FOCUS_AFTER) {
                self.want_focus = focus.update(stats, position, written.unwrap_or(position)).or(self.want_focus);
            }
        }
    }

    fn expose(&mut self, stats: &FrameStats, used: &Processing) {
        let manual = &self.manual;
        let hold_time = manual.lock_time || manual.exposure_us.is_some();
        let hold_gain = manual.lock_gain || manual.gain.is_some();
        if hold_time && hold_gain {
            self.steady = self.steady.saturating_add(1);
        } else {
            let control =
                self.exposure.holding(hold_time.then_some(self.want.lines), hold_gain.then_some(self.want.gain));
            let Some(new) = control.next(stats, used.exposure, self.want) else { return };
            let change = (new.total() / self.want.total() - 1.0).abs();
            self.steady = if change < 0.1 { self.steady.saturating_add(1) } else { 0 };
            // `used` can mix settings of two writes while their delays differ.
            if change > 0.01 {
                self.want = new;
            }
        }
        self.settled |= self.steady >= Self::SETTLED_AFTER;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cells;

    const RANGE: SensorRange = SensorRange {
        height: 1136,
        line_ns: 6775.86,
        min_exposure_lines: 4,
        exposure_step: 1,
        vblank_step: 1,
        gain_step: 1,
        digital_gain: None,
        exposure_margin: 10,
        vblank: (92, 64389),
        gain_code: (0, 448),
        focus: Some((0, 4095, 1817)),
    };
    const FRAME_NS: (f64, f64) = (1e9 / 30.0, 1e9 / 15.0);

    fn tuning(exposure_delay: u32, gain_delay: u32) -> Tuning {
        Tuning::parse(&format!(
            "bit_depth = 10\nblack_level = [64, 64, 64, 64]\ngain = {{ m0 = 0, c0 = 512, m1 = -1, c1 = 512 }}\n\
             exposure_delay = {exposure_delay}\ngain_delay = {gain_delay}\n\
             lens = {{ min = 0, max = 4095, default = 1817 }}\n"
        ))
        .unwrap()
    }

    struct Sensor {
        delays: (usize, usize),
        history: Vec<Settings>,
    }

    impl Sensor {
        fn settings(&self, delay: usize) -> Settings {
            self.history[(self.history.len() - 1).saturating_sub(delay)]
        }

        fn expose(&self, scene: f64, model: GainModel) -> f64 {
            let lines = self.settings(self.delays.0).exposure_lines;
            let gain = model.gain(self.settings(self.delays.1).gain_code);
            (scene * f64::from(lines) * f64::from(gain)).min(1.0)
        }
    }

    fn run(control: &mut ControlLoop, sensor: &mut Sensor, scenes: impl Iterator<Item = f64>) -> Vec<f64> {
        let model = control.model;
        let mut late: Option<(FrameStats, Processing)> = None;
        let start = sensor.history.len() as u32;
        let shown = scenes.zip(start..).map(|(scene, sequence)| {
            let raw = sensor.expose(scene, model);
            let next = control.frame_done(sequence, 0.0).unwrap_or(*sensor.history.last().unwrap());
            sensor.history.push(next);
            let used = control.processing(sequence);
            let output = raw * f64::from(used.digital_gain);
            let mut luma_histogram = vec![0; 1024];
            luma_histogram[(raw * 1023.0).round() as usize] = 1000;
            let stats = FrameStats {
                sequence,
                luma_histogram,
                mean_rgb: [0.1, 0.2, 0.1],
                sharpness: 0.1,
                cells: Default::default(),
            };
            if let Some((stats, used)) = late.replace((stats, used)) {
                control.measured(&stats, &used);
            }
            output
        });
        shown.collect()
    }

    #[test]
    fn white_and_dark_parts_together_are_a_wide_range() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        let used = control.processing(0);
        let black = FrameStats {
            sequence: 0,
            luma_histogram: vec![],
            mean_rgb: [0.16; 3],
            sharpness: 0.0,
            cells: Cells::default(),
        };
        let mut wide = |white: usize, dark: usize| {
            let cell = |i| {
                if i < white {
                    [0.95; 3]
                } else if i < white + dark {
                    [0.01; 3]
                } else {
                    [0.16; 3]
                }
            };
            let cells = Cells { columns: 40, rgb: (0..1000).map(cell).collect() };
            for _ in 0..control.every {
                let stats = FrameStats { luma_histogram: vec![0, 1, 0], cells: cells.clone(), ..black.clone() };
                control.measured(&stats, &used);
            }
            control.wide()
        };
        assert!(!wide(300, 0) && !wide(0, 300) && !wide(8, 300) && !wide(300, 90));
        assert!(wide(12, 120) && wide(8, 120) && wide(12, 80), "flips near the limits");
        assert!(!wide(6, 120) && !wide(8, 120) && !wide(12, 80));
        assert!(wide(12, 120));
        let again = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, Some(control.reached())).unwrap();
        assert!(again.wide(), "a restart forgets it");
    }

    #[test]
    fn exposure_converges_for_real_delays() {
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
                assert!(control.frame_done(1000, 0.0).is_none(), "still moving, {case}");
            }
        }
    }

    /// Frames of the Galaxy A52 can follow each other almost without a pause.
    #[test]
    fn exposure_is_steady_when_settings_arrive_too_late() {
        let range = SensorRange { focus: None, height: 4428, vblank: (40, 64389), ..RANGE };
        let mut control = ControlLoop::new(range, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        let done = f64::from(range.height) * range.line_ns;
        let (read, written) = (done + 3e6, done + 4e6);
        let mut frames = vec![control.initial(); 4];
        let mut seen = vec![];
        let (mut late, mut short) = (None, false);
        for n in 0..80 {
            let used = control.processing(n as u32);
            if let Some(next) = control.frame_done(n as u32, read) {
                control.accepted(next, written);
                let length = f64::from(range.height as i32 + frames[n + 1].vblank) * range.line_ns;
                let first = n + if written < length { 2 } else { 3 };
                short |= written >= length;
                frames.truncate(first);
                frames.push(next);
            }
            let last = frames[frames.len() - 1];
            frames.resize(n + 5, last);
            let real =
                Exposure { lines: frames[n].exposure_lines as u32, gain: control.model.gain(frames[n].gain_code) };
            assert_eq!(used.exposure, real, "frame {n}");
            let raw = if n < 40 { 2.2e-6 } else { 3e-6 } * real.total();
            let mut luma_histogram = vec![0; 1024];
            luma_histogram[(raw.min(1.0) * 1023.0).round() as usize] = 1;
            let stats = FrameStats {
                sequence: n as u32,
                luma_histogram,
                mean_rgb: [0.1, 0.2, 0.1],
                sharpness: 0.1,
                cells: Default::default(),
            };
            seen.push(raw * f64::from(used.digital_gain));
            if let Some((stats, used)) = late.replace((stats, used)) {
                control.measured(&stats, &used);
            }
        }
        assert!(short && frames[79].vblank > range.vblank.0 + 1000, "the scene does not have both kinds of frames");
        assert!(
            seen[30..40].iter().chain(&seen[60..]).all(|v| (v / f64::from(ControlLoop::TARGET) - 1.0).abs() < 0.12),
            "{seen:.3?}"
        );
    }

    #[test]
    fn a_light_change_does_not_make_it_swing() {
        let tuning = tuning(2, 2);
        let mut control = ControlLoop::new(RANGE, Some(&tuning), FRAME_NS, None).unwrap();
        let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
        run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 40));
        let seen = run(&mut control, &mut sensor, std::iter::repeat_n(3e-4, 40));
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
        control.set_manual(Manual { exposure_compensation: 1.0, ..Default::default() });
        let seen = run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 60));
        assert!((seen[59] / 0.32 - 1.0).abs() < 0.12, "{seen:.3?}");
    }

    #[test]
    fn a_lock_and_a_chosen_spot_hold_exposure_and_colour() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
        run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 40));
        let (exposure, gains) = (control.want, control.gains());
        control.set_manual(Manual { lock_time: true, lock_gain: true, ..Default::default() });
        run(&mut control, &mut sensor, std::iter::repeat_n(5e-4, 20));
        assert_eq!(control.want, exposure);

        control.set_manual(Manual { spot: true, ..Default::default() });
        control.white_balance.gains = Some(gains);
        let seen = run(&mut control, &mut sensor, std::iter::repeat_n(5e-4, 40));
        assert!((seen[39] / f64::from(ControlLoop::TARGET) - 1.0).abs() < 0.12, "{seen:.3?}");
        assert_eq!(control.gains(), gains, "one object changed the white balance");
    }

    #[test]
    fn only_our_automatic_white_balance_leaves_lamps_warm() {
        let (day, lamp) = ([2.0, 1.0, 1.6], [1.0, 1.0, 2.8]);
        let warm = Tuning { colour_response: Some([1.0; 2]), warmth: Some(0.2), ..tuning(2, 2) };
        let started = |tuning: &Tuning, gains| {
            let start = Reached { white_balance: Some(gains), ..Exposure { lines: 1000, gain: 2.0 }.into() };
            ControlLoop::new(RANGE, Some(tuning), FRAME_NS, Some(start)).unwrap()
        };
        let used = |control: &ControlLoop| control.processing(9).white_balance;
        assert_eq!(used(&started(&warm, day)), day);

        let mut control = started(&warm, lamp);
        let shown = used(&control);
        assert!(shown[0] > 1.1 && shown[2] < 2.6, "{shown:?}");
        assert_eq!(control.reached().white_balance, Some(lamp), "the next stream would be warmer");
        for lock_white in [true, false] {
            control.set_manual(Manual { lock_white, ..Default::default() });
            assert_eq!(used(&control), shown);
        }
        // A colour that the user chose, and one that an app read back.
        for gains in [lamp, shown] {
            control.set_manual(Manual { white_balance: Some(gains), ..Default::default() });
            assert_eq!(used(&control), gains);
        }

        let measured =
            crate::ColourMatrix { temperature_k: 4000, rows: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]] };
        assert_eq!(used(&started(&Tuning { colour_matrix: vec![measured], ..warm.clone() }, lamp)), lamp);
        let mut control = started(&warm, lamp);
        control.follow(Decision { white_balance: lamp, predictive: 1.0, ..decision(0, 1000) });
        assert_eq!(control.processing(0).white_balance, lamp, "the service decides itself");
    }

    #[test]
    fn a_shift_changes_only_automatic_white_balance() {
        let gains = [2.0, 1.0, 1.5];
        let start = Reached { white_balance: Some(gains), ..Exposure { lines: 1000, gain: 2.0 }.into() };
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, Some(start)).unwrap();
        let shift = Manual { white_shift: Some([1.1, 0.9]), ..Default::default() };
        let shifted = [gains[0] * 1.1, 1.0, gains[2] * 0.9];
        control.set_manual(shift);
        assert_eq!(control.processing(9).white_balance, shifted);
        assert_eq!(control.reached().white_balance, Some(gains), "the next stream would shift it again");
        control.set_manual(Manual { white_balance: Some(gains), ..shift });
        assert_eq!(control.processing(9).white_balance, gains);
        control.set_manual(shift);
        control.follow(Decision { white_balance: gains, predictive: 1.0, ..decision(0, 1000) });
        assert_eq!(control.processing(0).white_balance, shifted);
        control.set_manual(Manual::default());
        assert_eq!(control.processing(0).white_balance, gains);
    }

    #[test]
    fn one_manual_value_leaves_the_other_automatic() {
        let tuning = tuning(2, 2);
        for manual in [
            Manual { exposure_us: Some(5_000), ..Default::default() },
            Manual { gain: Some(3.0), ..Default::default() },
        ] {
            let mut control = ControlLoop::new(RANGE, Some(&tuning), FRAME_NS, None).unwrap();
            let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
            run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 40));
            control.set_manual(manual);
            for scene in [1e-4, 2e-4, 7e-5] {
                let seen = run(&mut control, &mut sensor, std::iter::repeat_n(scene, 40));
                assert!((seen[39] / 0.16 - 1.0).abs() < 0.12, "{manual:?} {scene}: {seen:.3?}");
            }
            assert!(manual.exposure_us.is_none() || control.want.lines == 737, "{:?}", control.want);
            assert!(manual.gain.is_none() || control.want.gain == 3.0, "{:?}", control.want);
        }
    }

    #[test]
    fn the_next_stream_starts_where_the_last_one_ended() {
        let tuning = tuning(2, 2);
        let mut control = ControlLoop::new(RANGE, Some(&tuning), FRAME_NS, None).unwrap();
        let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
        run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 120));
        assert_eq!(control.gains(), [2.0, 1.0, 2.0]);
        assert_eq!(control.reached().focus, Some((1817, false)));
        let focus = Some((1234, true));
        let start = Reached { focus, ..control.reached() };
        let mut control = ControlLoop::new(RANGE, Some(&tuning), FRAME_NS, Some(start)).unwrap();
        control.set_manual(Manual { spot: true, focus_once: true, ..Default::default() });
        let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
        assert_eq!((control.initial().focus, control.focus_state()), (Some(1234), Some(FocusState::Scanning)));
        run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 60));
        assert_eq!((control.reached().focus, control.gains()), (focus, [2.0, 1.0, 2.0]));
        assert_eq!(control.focus_state(), Some(FocusState::Focused));
        control.set_manual(Manual { white_balance: Some([3.0; 3]), spot: true, ..Default::default() });
        assert_eq!(control.gains(), [3.0; 3]);
        control.set_manual(Manual { spot: true, ..Default::default() });
        assert_eq!(control.gains(), [2.0, 1.0, 2.0]);
    }

    #[test]
    fn a_spot_from_the_first_frame_on_has_some_white_balance() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        control.set_manual(Manual { spot: true, ..Default::default() });
        let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
        run(&mut control, &mut sensor, std::iter::repeat_n(1e-4, 20));
        assert_eq!(control.gains(), [2.0, 1.0, 2.0]);
        assert_eq!(control.reached().white_balance, None, "the next picture may show something else");
    }

    #[test]
    fn measurements_from_before_a_tap_do_not_count() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        control.set_manual(Manual { spot: true, ..Default::default() });
        let (before, start) = (control.processing(0), control.want);
        control.view_changed();
        control.measured(&stats(0, 1), &before);
        assert_eq!(control.want, start);
        control.measured(&stats(1, 1), &control.processing(1));
        assert_ne!(control.want, start);
    }

    #[test]
    fn the_lens_stays_in_the_range_of_the_module() {
        let tuning = Tuning::parse(include_str!("../../../data/tuning/samsung,s5kgw1p.toml")).unwrap();
        let range = SensorRange { gain_code: (32, 1024), focus: Some((0, 1023, 0)), ..RANGE };
        let mut control = ControlLoop::new(range, Some(&tuning), FRAME_NS, None).unwrap();
        for sequence in 0..200 {
            let lens = control.initial().focus.unwrap();
            assert!((187..=759).contains(&lens), "lens at {lens}");
            let used = control.processing(sequence);
            control.frame_done(sequence, 0.0);
            let sharpness = used.focus.unwrap() as f32;
            control.measured(&FrameStats { sharpness, ..stats(sequence, 16) }, &used);
        }
        assert_eq!(control.reached().focus, Some((759, true)));
        for (asked, set) in [(0, 187), (1023, 759)] {
            control.set_manual(Manual { focus: Some(asked), ..Default::default() });
            assert_eq!(control.initial().focus, Some(set));
        }
        // Without a calibrated range, the lens stays where it is.
        for tuning in [None, Some(&Tuning { lens: None, ..tuning.clone() })] {
            let mut control = ControlLoop::new(range, tuning, FRAME_NS, None).unwrap();
            control.set_manual(Manual { focus: Some(500), ..Default::default() });
            control.trigger_focus();
            control.measured(&stats(0, 16), &control.processing(0));
            assert_eq!((control.initial().focus, control.focus_state()), (None, None));
        }
    }

    #[test]
    fn stepped_shutters_keep_the_brightness_with_one_manual_value() {
        let range = SensorRange { exposure_step: 4, ..RANGE };
        for (manual, scene) in [
            (Manual { exposure_us: Some(45), ..Default::default() }, 0.04),
            (Manual { gain: Some(1.0), ..Default::default() }, 0.16 / 7.8),
        ] {
            let mut control = ControlLoop::new(range, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
            control.set_manual(manual);
            let mut sensor = Sensor { delays: (1, 1), history: vec![control.initial()] };
            let seen = run(&mut control, &mut sensor, std::iter::repeat_n(scene, 40));
            assert!((seen[39] / 0.16 - 1.0).abs() < 0.1, "{manual:?}: {seen:.3?}");
        }
    }

    #[test]
    fn a_manual_gain_stays_when_the_shutter_has_steps() {
        let range = SensorRange { exposure_step: 4, ..RANGE };
        let mut control = ControlLoop::new(range, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        control.set_manual(Manual { exposure_us: Some(50), gain: Some(1.0), ..Default::default() });
        assert_eq!((control.initial().exposure_lines, control.initial().gain_code), (4, 0));
        assert_eq!(control.processing(0).digital_gain, 1.0);
    }

    #[test]
    fn a_slow_isp_does_not_change_what_a_frame_used() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        let used = control.processing(0);
        for sequence in 0..20 {
            control.set_manual(Manual { gain: Some(8.0 - sequence as f32 * 0.3), ..Default::default() });
            control.frame_done(sequence, 0.0);
        }
        control.set_manual(Manual::default());
        (0..10).for_each(|_| control.measured(&stats(0, 16), &used));
        assert!((control.want.total() / used.exposure.total() - 1.0).abs() < 0.06, "{:?}", control.want);
    }

    #[test]
    fn isp_only_adjusts_gain_without_sensor_writes() {
        let mut control = ControlLoop::software(1e9 / 30.).unwrap();
        let initial = control.processing(0);
        assert_eq!(initial.digital_gain, 1.);
        control.measured(&stats(0, 4), &initial);
        assert_eq!(control.frame_done(1, 0.), None);
        let dark = control.processing(1);
        assert!(dark.digital_gain > 1. && dark.digital_gain <= 4.);
        assert_eq!(dark.exposure, initial.exposure);
        control.measured(&stats(1, 80), &dark);
        assert_eq!(control.processing(2).digital_gain, 1.);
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

    fn stats(sequence: u32, percent: u32) -> FrameStats {
        FrameStats {
            sequence,
            luma_histogram: vec![100 - percent, percent],
            mean_rgb: [0.1, 0.2, 0.1],
            sharpness: 0.1,
            cells: Default::default(),
        }
    }

    #[test]
    fn gc5035_keeps_a_bright_scene_steady() {
        let tuning = Tuning::parse(include_str!("../../../data/tuning/galaxycore,gc5035.toml")).unwrap();
        let range = SensorRange {
            height: 720,
            line_ns: 1e9 / 60_000.0,
            exposure_step: 4,
            exposure_margin: 16,
            vblank: (2008 - 720, 16383 - 720),
            vblank_step: 4,
            gain_code: (256, 48 * 256),
            focus: None,
            ..RANGE
        };
        let mut control = ControlLoop::new(range, Some(&tuning), FRAME_NS, None).unwrap();
        let mut pending = VecDeque::from([control.initial(); 3]);
        let mut seen = Vec::new();
        for sequence in 0..80 {
            let s = pending.pop_front().unwrap();
            let next = control.frame_done(sequence, 13e6);
            next.into_iter().for_each(|next| control.accepted(next, 14e6));
            pending.push_back(next.unwrap_or(*pending.back().unwrap()));
            // V4L2 rounds shutter lines. The GC5035 truncates fine gain to 1/64 steps.
            let lines = (s.exposure_lines + 2) / 4 * 4;
            let steps = [256, 302, 358, 425, 502, 599, 717, 845, 998, 1203, 1434, 1710, 1997, 2355, 2816, 3318];
            let coarse = steps.into_iter().rev().find(|&v| v <= s.gain_code).unwrap();
            let fine = s.gain_code * 64 / coarse;
            let raw = (0.16 * f64::from(lines * coarse * fine) / (6.0 * 256.0 * 64.0)).min(1.0);
            let used = control.processing(sequence);
            seen.push(raw * f64::from(used.digital_gain));
            let mut luma_histogram = vec![0; 1024];
            luma_histogram[(raw * 1023.0).round() as usize] = 1000;
            control.measured(&FrameStats { luma_histogram, ..stats(sequence, 0) }, &used);
        }
        let tail = &seen[68..];
        assert!(tail.windows(2).all(|pair| (pair[0] - pair[1]).abs() < 0.001), "{tail:.6?}");
        assert!(tail.iter().all(|v| (v - 0.212).abs() < 0.005), "{tail:.6?}");
    }

    #[test]
    fn steps_start_at_each_controls_minimum() {
        let range = SensorRange {
            min_exposure_lines: 5,
            exposure_step: 4,
            vblank: (93, 3902),
            vblank_step: 8,
            gain_code: (1, 448),
            gain_step: 4,
            ..RANGE
        };
        let mut control = ControlLoop::new(range, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        control.set_manual(Manual { exposure_us: Some(34_056), gain: Some(2.0), ..Default::default() });
        let s = control.initial();
        assert_eq!((s.exposure_lines, s.vblank, s.gain_code), (5025, 3901, 257));
        control.set_manual(Manual { gain: Some(512.0 / (512.0 - 254.75)), ..Default::default() });
        assert_eq!(control.initial().gain_code, 253);
    }

    #[test]
    fn rejects_invalid_ranges() {
        for range in [
            SensorRange { line_ns: 0.0, ..RANGE },
            SensorRange { line_ns: f64::NAN, ..RANGE },
            SensorRange { vblank: (20, 10), ..RANGE },
            SensorRange { gain_code: (448, 0), ..RANGE },
            SensorRange { gain_code: (0, 512), ..RANGE },
            SensorRange { gain_code: (0, 960), ..RANGE },
            SensorRange { focus: Some((100, 0, 50)), ..RANGE },
            SensorRange { vblank: (0, 0), exposure_margin: 1134, ..RANGE },
        ] {
            assert!(ControlLoop::new(range, Some(&tuning(2, 2)), FRAME_NS, None).is_none(), "{range:?}");
        }
    }

    #[test]
    fn rejects_negative_gain_before_clamping() {
        let mut t = tuning(2, 2);
        t.gain = GainModel { m0: 1, c0: -1024, m1: 0, c1: 32 };
        assert!(ControlLoop::new(RANGE, Some(&t), FRAME_NS, None).is_none());
    }

    #[test]
    fn manual_start_and_live_change() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        control.set_manual(Manual {
            exposure_us: Some(30_000),
            gain: Some(4.0),
            white_balance: Some([2.0, f32::NAN, 3.0]),
            ..Default::default()
        });
        let initial = control.initial();
        assert_eq!(control.used(0), Exposure { lines: initial.exposure_lines as u32, gain: 4.0 });
        assert_eq!(control.processing(0).digital_gain, 1.0);
        assert_eq!(control.processing(0).white_balance, [2.0, 1.0, 3.0]);
        assert_eq!(control.frame_done(0, 0.0), None);
        control.set_manual(Manual { gain: Some(2.0), ..Default::default() });
        assert!(control.frame_done(7, 0.0).is_some());
        assert_eq!(control.used(8).gain, 4.0);
        assert_eq!(control.used(9).gain, 2.0);
    }

    #[test]
    fn accepted_values_correct_history_without_retries() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(3, 2)), FRAME_NS, None).unwrap();
        control.accepted(Settings { gain_code: 0, ..control.initial() }, 0.0);
        assert_eq!(control.used(0).gain, 1.0);
        assert_eq!(control.frame_done(0, 0.0), None);
        control.set_manual(Manual { gain: Some(4.0), ..Default::default() });
        let request = control.frame_done(7, 0.0).unwrap();
        control.accepted(Settings { exposure_lines: 1000, gain_code: 256, ..request }, 0.0);
        assert_eq!(control.used(8).gain, 1.0);
        assert_eq!(control.used(9), Exposure { lines: request.exposure_lines as u32, gain: 2.0 });
        assert_eq!(control.used(10), Exposure { lines: 1000, gain: 2.0 });
        assert_eq!(control.frame_done(13, 0.0), None);
    }

    #[test]
    fn the_time_of_a_lens_move_is_known() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(3, 2)), FRAME_NS, None).unwrap();
        control.accepted(control.initial(), 0.0);
        assert_eq!(control.lens(), Some((-1.0, 1817)));
        control.follow_focus(Some(2000), FocusState::Scanning);
        let since = control.frame_ns(7) * 1.25;
        let asked = control.frame_done(7, since).unwrap();
        control.accepted(asked, since);
        assert_eq!(control.lens(), Some((8.25, 2000)));
        assert_eq!([8, 9].map(|frame| control.processing(frame).focus), [Some(1817), Some(2000)]);
        control.set_manual(Manual { gain: Some(4.0), ..Default::default() });
        let asked = control.frame_done(9, 0.0).unwrap();
        control.accepted(asked, 0.0);
        assert_eq!(control.lens(), Some((8.25, 2000)));
    }

    #[test]
    fn empty_stats_keep_pending_exposure() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        let start = control.want;
        control.measured(&stats(0, 0), &control.processing(0));
        let dark = control.want;
        assert!(dark.total() > start.total());
        control.frame_done(1, 0.0);
        control.measured(&FrameStats { luma_histogram: vec![0; 256], ..stats(1, 0) }, &control.processing(1));
        assert_eq!(control.want, dark);
    }

    #[test]
    fn an_exposure_settles_once_for_each_start() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        for settled in [false, true] {
            assert!(!control.settled());
            for n in 0..7 {
                control.follow(Decision { settled, ..decision(n, 1000) });
            }
        }
        control.follow(Decision { settled: false, ..decision(7, 1000) });
        assert!(control.settled() && control.reached().settled);
        control.settle_again();
        assert!(!control.settled());
    }

    #[test]
    fn history_covers_long_delays_and_pending_frames() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 20)), FRAME_NS, None).unwrap();
        let start = control.used(0);
        for sequence in 0..=23 {
            control.frame_done(sequence, 0.0);
            control.set_manual(Manual { gain: Some(3.0 + sequence as f32 / 10.0), ..Default::default() });
        }
        assert_eq!(control.used(20).gain, start.gain);
        assert!((control.used(21).gain - 3.0).abs() < 0.01);
    }

    #[test]
    fn triggered_focus_waits_only_for_the_exposure() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        control.trigger_focus();
        for sequence in 0..8 {
            assert_eq!(control.initial().focus, Some(1817), "frame {sequence}");
            let percent = if sequence % 2 == 0 { 8 } else { 40 };
            control.measured(&stats(sequence, percent), &control.processing(sequence));
        }
        assert_eq!(control.initial().focus, Some(0));
    }

    #[test]
    fn automatic_focus_starts_under_flicker() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        for sequence in 0..20 {
            control.frame_done(sequence, 0.0);
            let used = control.processing(sequence);
            control.measured(&stats(sequence, if sequence % 2 == 0 { 12 } else { 24 }), &used);
        }
        assert_ne!(control.initial().focus, Some(1817));
    }

    fn decision(sequence: u32, lines: u32) -> Decision {
        Decision {
            sequence,
            frame: sequence + 4,
            frame_lines: 5000,
            exposure_lines: lines,
            gain_code: 256,
            digital_gain_code: 0,
            exposure_ns: 0,
            gain: 2.0,
            isp_gain: 1.5,
            predictive: 1.1,
            white_balance: [1.8, 1.0, 2.2],
            light: Light {
                gain: 1.7,
                lux: 250.0,
                temperature_k: 4000.0,
                contrast: 1.2,
                matrix: None,
                tones: None,
                notes: None,
                led: 0.0,
            },
            settled: true,
            bright: None,
            touch: Touch::None,
            merge: None,
        }
    }

    #[test]
    fn a_locked_white_balance_ignores_later_decisions() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        let first = control.follow(decision(1, 1500));
        control.set_manual(Manual { lock_white: true, ..Default::default() });
        control.follow(decision(2, 1500));
        let mut other = Decision { white_balance: [3.0, 1.0, 1.1], ..decision(3, 1200) };
        other.light.temperature_k = 2000.0;
        let held = control.follow(other);
        assert_eq!((held.white_balance, held.light.temperature_k), (first.white_balance, first.light.temperature_k));
        assert_eq!(held.exposure_lines, 1200);
        control.set_manual(Manual::default());
        assert_eq!(control.follow(other).white_balance, other.white_balance);
    }

    #[test]
    fn a_change_under_a_touch_stays_visible_for_a_while() {
        for (frame_lines, frames) in [(5000, 15), (14_760, 5)] {
            let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
            let mut seen = |sequence, touch| {
                control.follow(Decision { touch, frame_lines, ..decision(sequence, 1500) });
                control.touch()
            };
            assert_eq!(seen(1, Touch::Done), Touch::Done);
            assert_eq!(seen(2, Touch::Changed), Touch::Changed);
            assert_eq!(seen(3, Touch::None), Touch::None);
            let held = (4..60).take_while(|n| seen(*n, Touch::Done) == Touch::Changed).count();
            assert_eq!(held, frames - 2, "{frame_lines}");
        }
    }

    #[test]
    fn what_a_service_said_before_a_touch_does_not_count_for_it() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        let seen = |control: &mut ControlLoop, sequence, touch| {
            control.follow(Decision { touch, ..decision(sequence, 1500) });
            control.touch()
        };
        seen(&mut control, 1, Touch::Done);
        seen(&mut control, 2, Touch::Changed);
        control.touched(Some(3));
        assert_eq!(control.touch(), Touch::Converging);
        assert_eq!(seen(&mut control, 3, Touch::Done), Touch::Converging);
        assert_eq!(seen(&mut control, 4, Touch::Done), Touch::Done);
    }

    #[test]
    fn merged_exposures_reach_the_sensor_whatever_is_held() {
        let mut control = by_hand(false, Some(10_000), Some(4.0));
        let merge = |first| Some(std::array::from_fn(|i| first + i as u16));
        let followed = control.follow(Decision { merge: merge(1), ..decision(1, 1500) });
        assert_eq!((followed.exposure_lines, control.initial().merge), (1500, merge(1)));
        control.accepted(control.initial(), 0.0);
        control.follow(Decision { merge: merge(2), ..decision(2, 1500) });
        let written = (3..9).find_map(|sequence| Some((sequence, control.frame_done(sequence, 0.0)?.merge)));
        assert_eq!(written, Some((4, merge(2))), "two frames before the one that shows it");
    }

    #[test]
    fn decisions_from_outside_show_in_their_frame() {
        for delay in [2, 3] {
            let mut control = ControlLoop::new(RANGE, Some(&tuning(delay, delay)), FRAME_NS, None).unwrap();
            control.follow(decision(0, 100));
            let mut frames = vec![control.initial().exposure_lines; 40];
            assert_eq!(frames[0], 100);
            for n in 0..30 {
                match n {
                    0 => {}
                    6 => (1..6).for_each(|s| {
                        control.follow(decision(s, 1000 + s));
                    }),
                    _ if n > 6 => {
                        control.follow(decision(n - 1, 1000 + n - 1));
                    }
                    _ => {}
                }
                if let Some(next) = control.frame_done(n, 0.0) {
                    assert_eq!((next.vblank, next.gain_code), (5000 - 1136, 256));
                    frames[(n + delay) as usize..].fill(next.exposure_lines);
                }
                let used = control.processing(n);
                assert_eq!((used.exposure.lines as i32, n), (frames[n as usize], n));
                let applied = control.applied(n);
                assert_eq!((applied.exposure_lines, applied.gain_code), (frames[n as usize], 256));
                assert_eq!((used.exposure.gain, used.digital_gain, used.light), (2.0, 1.5, Some(decision(0, 1).light)));
                control.measured(&stats(n, 90), &used);
            }
            assert_eq!(frames[5], 100);
            assert!((12..30).all(|n| frames[n] == 1000 + n as i32 - 4), "delay {delay}: {frames:?}");
        }
    }

    #[test]
    fn isp_only_decisions_wait_for_their_frame() {
        for blank in [25e6, 0.5e6] {
            let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
            control.follow(decision(0, 1000));
            control.accepted(control.initial(), 0.0);
            control.follow(Decision { isp_gain: 2.0, ..decision(1, 1000) });
            for n in 2..=3 {
                assert_eq!(control.frame_done(n, control.frame_ns(n) - blank), None);
            }
            assert_eq!(control.processing(4).digital_gain, 1.5);
            assert_eq!(control.processing(5).digital_gain, 2.0);
        }
    }

    #[test]
    fn a_series_shows_its_exposures_once_and_then_the_usual_one() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        control.follow(decision(0, 1000));
        for n in 0..12 {
            if n == 3 {
                control.series([(0, decision(0, 1000)), (0, decision(0, 1000)), (1, decision(0, 250))]);
            }
            control.frame_done(n, 0.0);
            let used = control.processing(n);
            let expected = match n {
                5 | 6 => (Some(0), 1000),
                7 => (Some(1), 250),
                _ => (None, 1000),
            };
            assert_eq!((used.series, used.exposure.lines), expected, "frame {n}");
        }
    }

    #[test]
    fn exposures_for_a_program_stay_in_the_range_of_the_sensor() {
        let control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        let base = decision(0, 1000);
        let us = |lines: u32| f64::from(lines) * RANGE.line_ns / 1000.0;
        let d = control.exposed(base, us(3000), 4.0);
        assert_eq!((d.exposure_lines, d.white_balance, d.isp_gain), (3000, base.white_balance, 1.0));
        assert!((d.gain - 4.0).abs() < 0.1 && d.frame_lines >= 3000 + RANGE.exposure_margin as u32, "{d:?}");
        assert!(f64::from(control.exposed(base, 100.0, 1.0).frame_lines) * RANGE.line_ns > 0.99 * FRAME_NS.0);
        let longest = control.exposed(base, 1e9, 1e6);
        assert_eq!(longest.frame_lines, RANGE.height + RANGE.vblank.1 as u32);
        assert_eq!(longest.gain_code, RANGE.gain_code.1 as u32);
        let main = by_hand(false, None, None);
        let bright = main.exposed(base, 1000.0, 1e9);
        assert_eq!((bright.gain_code, bright.digital_gain_code), (1024, 4095));
    }

    /// The Galaxy A52's main sensor, and a service that chose 1000 lines at a gain of 3.
    fn by_hand(halves: bool, time: Option<u32>, gain: Option<f32>) -> ControlLoop {
        let range = SensorRange {
            height: 3468,
            line_ns: 9481.0,
            exposure_margin: 4,
            vblank: (44, 2_093_652),
            gain_code: (32, 1024),
            digital_gain: Some((256, 4095)),
            ..RANGE
        };
        let gain_model = GainModel { m0: 1, c0: 0, m1: 0, c1: 32 };
        let mut control =
            ControlLoop::new(range, Some(&Tuning { gain: gain_model, ..tuning(2, 2) }), FRAME_NS, None).unwrap();
        control.allow(100_000.0);
        control.share(halves);
        control.set_manual(Manual { exposure_us: time, gain, ..Default::default() });
        control.follow(decision(0, 1000));
        control
    }

    #[test]
    fn a_darker_frame_has_less_gain_and_then_less_time() {
        let mut control = by_hand(false, Some(30_000), Some(4.0));
        for follows in [true, false] {
            if !follows {
                control.unfollow();
            }
            let taken = |stops| (control.stops(stops).exposure_ns as f64 / 1e6, control.stops(stops).gain);
            let [(one, less), (half, least)] = [-1.0, -3.0].map(taken);
            assert!((one - 30.0).abs() < 0.1 && less == 2.0, "{one} {less}");
            assert!((half - 15.0).abs() < 0.1 && least == 1.0, "{half} {least}");
        }
    }

    fn shown(control: &ControlLoop) -> (f64, f32, f32) {
        let used = control.processing(0);
        ((f64::from(used.exposure.lines) * 0.09481).round() / 10.0, used.exposure.gain, used.digital_gain)
    }

    #[test]
    fn service_controls_stay_within_the_sensor_limits() {
        let mut control = by_hand(false, None, None);
        let mut outside = decision(0, 5000);
        outside.digital_gain_code = 10_000;
        control.follow(outside);
        let settings = control.initial();
        assert_eq!((settings.exposure_lines, settings.digital_gain), (4996, Some(4095)));
    }

    #[test]
    fn both_by_hand_keep_the_light_that_a_service_measures() {
        let control = by_hand(false, Some(20_000), Some(121.5));
        let (time, gain, rest) = shown(&control);
        assert_eq!((time, rest), (20.0, 1.0));
        let codes = control.initial();
        assert!((gain - 121.5).abs() < 0.1 && (codes.gain_code, codes.digital_gain) == (1024, Some(972)), "{codes:?}");
        let light = control.processing(0).light.unwrap();
        assert_eq!((light.gain, light.temperature_k), (gain, 4000.0));
        let more = 23.45 * (20.0f32 * 121.5 / (9.481 * 3.0)).log2();
        assert!((light.lux - 250.0 - more).abs() < 0.2, "{light:?}");
        assert_eq!(by_hand(false, Some(20_000), Some(7.59)).initial().digital_gain, Some(256));
        let mut control = control;
        control.set_manual(Manual::default());
        assert_eq!(shown(&control).0, 20.0);
    }

    #[test]
    fn a_service_sees_to_the_other_half() {
        let control = by_hand(true, Some(4741), None);
        let (time, gain, _) = shown(&control);
        assert!(time == 4.7 && (gain - 6.0).abs() < 0.05, "{time} {gain}");
        assert_eq!(control.held(), (Some(4741.0), None));
        let mut control = by_hand(true, None, Some(2.0));
        assert_eq!(shown(&control), (9.5, 2.0, 1.5));
        control.follow(Decision { gain_code: 64, gain: 2.0, isp_gain: 1.0, ..decision(1, 1500) });
        assert_eq!((shown(&control), control.held()), ((14.2, 2.0, 1.0), (None, Some(2.0))));
        control.set_manual(Manual { lock_time: true, ..Default::default() });
        let before = control.held();
        control.follow(Decision { gain: 4.0, isp_gain: 1.0, ..decision(2, 1502) });
        assert_eq!((control.held(), shown(&control).1), (before, 4.0));
        for (time, gain, most) in [(Some(100_000), None, 4.0), (None, Some(2.0), 2.0)] {
            let mut control = by_hand(true, time, gain);
            control.follow(Decision { frame_lines: 13_000, gain: 2.0, isp_gain: 1.0, ..decision(1, 12_000) });
            let (time, gain, rest) = shown(&control);
            assert!(time == 100.0 && gain * rest <= most && gain * rest >= 2.0, "{time} {gain} {rest}");
            assert!(control.initial().vblank < 10_548 + 5 - 3468, "{:?}", control.initial());
        }
        for (exposure_us, gain) in [(Some(4741), None), (None, Some(2.0))] {
            let mut control = by_hand(true, exposure_us, gain);
            control.set_manual(Manual { lock_time: true, lock_gain: true, ..*control.manual() });
            assert_eq!(control.held(), (exposure_us.map(f64::from), gain), "the service holds the other half");
        }
        assert!(by_hand(false, Some(4741), None).processing(0).light.is_none());
    }

    #[test]
    fn only_a_photo_is_exposed_for_longer_than_the_stream_can_be() {
        for (halves, gain) in [(false, Some(1.9)), (true, None)] {
            let control = by_hand(halves, Some(500_000), gain);
            let long = control.long().unwrap();
            let (time, view, rest) = shown(&control);
            let photo = f64::from(long.exposure_lines) * 9481.0 / 1e6;
            assert!(time == 100.0 && (photo - 500.0).abs() < 0.01, "{time} {photo}");
            assert!(long.frame_lines >= long.exposure_lines + 4);
            let wanted = gain.unwrap_or(1.0);
            assert!((long.gain - wanted).abs() < 0.02 && long.isp_gain == 1.0, "{long:?}");
            assert!(long.light.gain >= 1.0, "tuning has nothing for less: {long:?}");
            let light = gain.map_or(9.481 * 3.0, |gain| 500.0 * gain);
            assert!((view * rest * 100.0 / light - 1.0).abs() < 0.02 || view == 1.0, "{view} {rest}");
        }
        let control = by_hand(false, Some(10_000_000), Some(121.5));
        let (time, gain, rest) = shown(&control);
        assert!(time == 100.0 && (gain * rest - ControlLoop::HIGHEST_GAIN).abs() < 0.1, "{gain} {rest}");
        let long = control.long().unwrap();
        assert_eq!(long.exposure_lines, (1e10 / 9481.0f64).round() as u32);
        assert!(long.frame_lines / 32 - 4 >= long.exposure_lines / 32, "{long:?}");
        assert!(by_hand(true, Some(100_000), None).long().is_none());
        let mut control = by_hand(false, Some(500_000), Some(2.0));
        control.unfollow();
        let settings = control.initial();
        assert!(control.long().is_none() && f64::from(settings.exposure_lines) * 9481.0 < FRAME_NS.1, "{settings:?}");
        control.set_manual(Manual::default());
        for sequence in 0..60 {
            control.frame_done(sequence, 0.0);
            control.measured(&stats(sequence, 0), &control.processing(sequence));
        }
        let night = control.initial();
        assert!(f64::from(night.exposure_lines) * 9481.0 < FRAME_NS.1, "{night:?}");
        assert!(f64::from(night.vblank + 3468) * 9481.0 < FRAME_NS.1 + 2e4, "{night:?}");
    }

    #[test]
    fn manual_values_and_our_control_replace_a_service() {
        let mut control = ControlLoop::new(RANGE, Some(&tuning(2, 2)), FRAME_NS, None).unwrap();
        control.follow(decision(0, 1000));
        control.follow_focus(Some(5000), FocusState::Scanning);
        assert_eq!((control.initial().focus, control.focus_state()), (Some(4095), Some(FocusState::Scanning)));
        control.set_manual(Manual { lock_time: true, lock_gain: true, ..Default::default() });
        assert!(control.processing(0).light.is_some());
        control.set_manual(Manual { gain: Some(4.0), white_balance: Some([2.0, 1.0, 3.0]), ..Default::default() });
        let used = control.processing(0);
        assert_eq!((used.exposure.gain, used.exposure.lines, used.light), (4.0, 1000, None));
        assert_eq!(used.white_balance, [2.0, 1.0, 3.0]);
        control.set_manual(Manual::default());
        assert_eq!(control.processing(0).exposure.gain, 2.0);
        control.unfollow();
        control.follow_focus(Some(1234), FocusState::Focused);
        assert_eq!(control.reached().focus, Some((1234, true)), "the next stream starts there");
        control.unfollow_focus();
        assert_eq!(control.focus_state(), Some(FocusState::Scanning), "no frame has shown it yet");
        let next = control.frame_done(1, 0.0).unwrap_or(control.initial());
        assert!((1000..=3010).contains(&next.exposure_lines) && next.focus == Some(1234), "{next:?}");
        assert_eq!(control.processing(9).white_balance, [1.8, 1.0, 2.2]);
        control.set_manual(Manual { gain: Some(4.0), ..Default::default() });
        control.follow_focus(Some(5000), FocusState::Focused);
        control.set_manual(Manual { focus: Some(77), ..Default::default() });
        control.follow_focus(Some(5000), FocusState::Focused);
        assert_eq!((control.initial().focus, control.focus_state()), (Some(77), None));
    }
}
