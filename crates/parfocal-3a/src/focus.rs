use crate::{AutoFocus, FrameStats};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusState {
    Scanning,
    Focused,
    Failed,
}

/// Searches again when the picture's contrast changes for good.
#[derive(Debug, Clone)]
pub struct ContrastFocus {
    range: (i32, i32),
    fallback: i32,
    lens: i32,
    state: State,
    wait: u32,
    pub(crate) once: bool,
}

#[derive(Debug, Clone)]
enum State {
    /// One position per frame. Frames show where the lens was, so nothing waits.
    Scan {
        positions: Vec<i32>,
        samples: Vec<(i32, f32)>,
        next: usize,
        settle: u32,
        fine: bool,
        again: bool,
    },
    Hold {
        position: i32,
        found: bool,
        settle: u32,
        reference: Option<f32>,
        changed: u32,
    },
}

impl State {
    fn scan(mut positions: Vec<i32>, lens: i32, fine: bool) -> Self {
        // Begin at the nearer end, since a long move takes the lens longer.
        if positions[0].abs_diff(lens) > positions[positions.len() - 1].abs_diff(lens) {
            positions.reverse();
        }
        State::Scan { positions, samples: vec![], next: 0, settle: ContrastFocus::SETTLE, fine, again: false }
    }

    fn hold(position: i32, found: bool, settle: u32) -> Self {
        State::Hold { position, found, settle, reference: None, changed: 0 }
    }
}

impl ContrastFocus {
    /// Flickering light may never give us steady exposure.
    const FOCUS_ANYWAY: u32 = 15;
    const FOCUS_SOON: u32 = 8;
    const COARSE_STEPS: i32 = 10;
    /// Frames to skip after a long move, from the first that shows most of it.
    const SETTLE: u32 = 1;
    /// Relative contrast that counts as a peak. In dim light most of the sharpness is noise.
    const PEAK: f32 = 0.03;
    /// The same in standard deviations of the noise. Noise alone spans three to five.
    const PEAK_OVER_NOISE: f32 = 6.0;
    /// Relative contrast of a peak that ends a scan early.
    const CLEAR: f32 = 0.25;
    /// Relative change that starts a new search when it lasts for `PATIENCE` frames.
    const CHANGE: f32 = 0.35;
    const PATIENCE: u32 = 15;

    /// `fallback` is used when no position is sharper than the others, as in the dark.
    pub fn new(range: (i32, i32), fallback: i32) -> Option<Self> {
        if range.1.checked_sub(range.0)? <= 0 {
            return None;
        }
        let fallback = fallback.clamp(range.0, range.1);
        Some(Self {
            range,
            fallback,
            lens: fallback,
            state: Self::coarse(range, fallback),
            wait: Self::FOCUS_ANYWAY,
            once: false,
        })
    }

    pub fn state(&self) -> FocusState {
        match self.state {
            State::Hold { found: true, settle: 0, .. } => FocusState::Focused,
            State::Hold { found: false, settle: 0, .. } => FocusState::Failed,
            _ => FocusState::Scanning,
        }
    }

    pub(crate) fn settled(&self) -> Option<(i32, bool)> {
        match self.state {
            State::Hold { position, found, .. } => Some((position, found)),
            State::Scan { .. } => None,
        }
    }

    pub(crate) fn resume(&mut self, (position, found): (i32, bool)) {
        self.lens = position.clamp(self.range.0, self.range.1);
        self.state = State::hold(self.lens, found, Self::SETTLE);
    }

    pub(crate) fn view_changed(&mut self) {
        match &mut self.state {
            State::Scan { .. } => self.state = Self::coarse(self.range, self.lens),
            State::Hold { reference, changed, .. } => (*reference, *changed) = (None, 0),
        }
    }

    pub(crate) fn ready(&mut self, steady: bool) -> bool {
        self.wait = if steady { 0 } else { self.wait.saturating_sub(1) };
        self.wait == 0
    }

    fn coarse((min, max): (i32, i32), lens: i32) -> State {
        let at = |i| min + (i64::from(max - min) * i64::from(i) / i64::from(Self::COARSE_STEPS)) as i32;
        State::scan((0..=Self::COARSE_STEPS).map(at).collect(), lens, false)
    }

    fn noise(samples: &[(i32, f32)]) -> f32 {
        let mut bends: Vec<f32> = samples.windows(3).map(|w| (w[0].1 - 2.0 * w[1].1 + w[2].1).abs()).collect();
        bends.sort_by(f32::total_cmp);
        // The median ignores the peak. For normal noise it is 1.65 standard deviations.
        bends.get(bends.len() / 2).map_or(0.0, |m| m / 1.65)
    }

    /// The last samples of a scan are far below an earlier peak.
    fn passed(samples: &[(i32, f32)]) -> bool {
        let Some((end, start)) = samples.split_last_chunk::<3>().map(|(a, b)| (b, a)) else { return false };
        let most = start.iter().map(|s| s.1).fold(0.0, f32::max);
        let least = samples.iter().map(|s| s.1).fold(f32::INFINITY, f32::min);
        most - least > most * Self::CLEAR && end.iter().all(|s| s.1 < (most + least) / 2.0)
    }

    /// The top of a parabola through the best sample and its neighbours.
    fn between(samples: &[(i32, f32)], best: usize, value: impl Fn(usize) -> f32) -> i32 {
        let at = samples[best].0;
        if best == 0 || best + 1 >= samples.len() {
            return at;
        }
        let [a, b, c] = [best - 1, best, best + 1].map(value);
        let (bend, step) = (a - 2.0 * b + c, (samples[best + 1].0 - samples[best - 1].0) as f32 / 2.0);
        if bend >= 0.0 {
            return at;
        }
        at + (((a - c) / bend / 2.0).clamp(-0.5, 0.5) * step).round() as i32
    }

    fn evaluate(&self, samples: &[(i32, f32)], fine: bool) -> State {
        let value = |i: usize| match samples[i.saturating_sub(1)..].get(..3) {
            Some([a, b, c]) if fine && i > 0 => (a.1 + 2.0 * b.1 + c.1) / 4.0,
            _ => samples[i].1,
        };
        let Some(best) = (0..samples.len()).max_by(|&a, &b| value(a).total_cmp(&value(b))) else {
            return State::hold(self.fallback, false, Self::SETTLE);
        };
        let (best, sharpest) = samples[best];
        let contrast = sharpest - samples.iter().map(|s| s.1).fold(f32::INFINITY, f32::min);
        let step = (self.range.1 - self.range.0) / Self::COARSE_STEPS;
        let least = (sharpest * Self::PEAK).max(Self::noise(samples) * Self::PEAK_OVER_NOISE);
        // A scan that ended early had a clear peak, and too few samples to tell the noise.
        let whole = samples.len() as i32 > Self::COARSE_STEPS;
        if !fine && contrast <= if whole { least } else { sharpest * Self::PEAK } {
            return State::hold(self.fallback, false, Self::SETTLE);
        }
        if fine || step < 4 {
            let at = samples.iter().position(|s| s.0 == best).unwrap_or(0);
            return State::hold(Self::between(samples, at, value), true, Self::SETTLE);
        }
        let around = [-3, -2, -1, 0, 1, 2, 3].map(|i| best.saturating_add(step * i / 4));
        let inside = around.into_iter().filter(|p| (self.range.0..=self.range.1).contains(p));
        State::scan(inside.collect(), self.lens, true)
    }
}

impl AutoFocus for ContrastFocus {
    fn update(&mut self, stats: &FrameStats, position: i32, written: i32) -> Option<i32> {
        self.lens = written;
        match &mut self.state {
            State::Scan { positions, samples, next, settle, fine, again } => {
                if *settle > 0 {
                    *settle -= u32::from(position == positions[0]);
                    return Some(positions[0]);
                }
                match samples.last_mut() {
                    Some(last) if last.0 == position => last.1 = stats.sharpness,
                    _ if positions.contains(&position) => samples.push((position, stats.sharpness)),
                    _ => {}
                }
                if !*fine && !*again && Self::passed(samples) {
                    // Nothing is left to scan, the samples so far decide.
                    positions.truncate(1);
                    positions[0] = position;
                }
                if Some(&position) != positions.last() {
                    if written == positions[*next] && *next + 1 < positions.len() {
                        *next += 1;
                    }
                    return Some(positions[*next]);
                }
                samples.sort_by_key(|s| s.0);
                positions.retain(|p| !samples.iter().any(|s| s.0 == *p));
                if !positions.is_empty() && !*again {
                    (*next, *settle, *again) = (0, Self::SETTLE, true);
                    return Some(positions[0]);
                }
                let (samples, fine) = (std::mem::take(samples), *fine);
                self.state = self.evaluate(&samples, fine);
                self.update(stats, position, written)
            }
            State::Hold { position: wanted, settle, reference, changed, .. } => {
                if position != *wanted {
                    return Some(*wanted);
                }
                if *settle > 0 {
                    *settle -= 1;
                    return None;
                }
                let reference = *reference.get_or_insert(stats.sharpness);
                let steady = (stats.sharpness - reference).abs() <= reference * Self::CHANGE;
                *changed = if steady { 0 } else { *changed + 1 };
                if *changed >= Self::PATIENCE && !self.once {
                    self.trigger();
                    self.wait = Self::FOCUS_ANYWAY;
                }
                None
            }
        }
    }

    fn trigger(&mut self) {
        self.state = Self::coarse(self.range, self.lens);
        self.wait = Self::FOCUS_SOON;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bench {
        focus: ContrastFocus,
        lens: i32,
        commands: [i32; 3],
        moves: usize,
    }

    impl Bench {
        fn new() -> Self {
            Self { focus: ContrastFocus::new((0, 1023), 300).unwrap(), lens: 0, commands: [0; 3], moves: 0 }
        }

        fn run(&mut self, frames: usize, sharpness: impl Fn(i32) -> f32) {
            for _ in 0..frames {
                let stats = FrameStats {
                    sequence: 0,
                    luma_histogram: vec![],
                    mean_rgb: [0.1; 3],
                    sharpness: sharpness(self.lens),
                    cells: Default::default(),
                };
                let [_, newer, newest] = self.commands;
                let command = self.focus.update(&stats, self.lens, newest).unwrap_or(newest);
                assert!((0..=1023).contains(&command));
                self.moves += usize::from(command != newest);
                self.lens = newer;
                self.commands = [newer, newest, command];
            }
        }
    }

    fn peak(best: i32) -> impl Fn(i32) -> f32 {
        move |lens| 0.02 + 0.2 / (1.0 + ((lens - best) as f32 / 80.0).powi(2))
    }

    #[test]
    fn finds_the_peak_and_stays() {
        for best in [0, 140, 517, 1023] {
            let mut bench = Bench::new();
            bench.run(100, peak(best));
            let most = if best % 1023 == 0 { 26 } else { 8 };
            assert!((bench.lens - best).abs() <= most, "peak {best}, lens {}", bench.lens);
            let moves = bench.moves;
            bench.run(200, peak(best));
            assert_eq!(bench.moves, moves, "moved without a reason");
        }
    }

    #[test]
    fn a_search_is_short_and_reports_its_end() {
        for best in [140, 800] {
            let mut bench = Bench::new();
            // Three seconds at 15 frames per second, of the five that apps wait.
            let frames = (1..45).find(|_| {
                bench.run(1, peak(best));
                bench.focus.state() != FocusState::Scanning
            });
            assert!(frames.is_some(), "still scanning");
            assert_eq!(Some((bench.lens, true)), bench.focus.settled(), "the lens still moves");
        }
    }

    #[test]
    fn a_lost_frame_does_not_hide_the_peak() {
        let narrow = |lens: i32| 0.1 + 0.18 * (-((lens - 511) as f32 / 40.0).powi(2)).exp();
        for lost in 0..45 {
            let mut bench = Bench::new();
            for frame in 0..90 {
                if frame == lost {
                    let [_, newer, newest] = bench.commands;
                    (bench.lens, bench.commands) = (newer, [newer, newest, newest]);
                } else {
                    bench.run(1, narrow);
                }
            }
            assert!((bench.lens - 511).abs() <= 26, "frame {lost} lost, lens {}", bench.lens);
        }
    }

    #[test]
    fn keeps_an_earlier_result_until_the_picture_changes() {
        let mut bench = Bench::new();
        bench.run(100, peak(140));
        let result = bench.focus.settled().unwrap();
        bench.focus = ContrastFocus::new((0, 1023), 300).unwrap();
        bench.focus.resume(result);
        bench.run(5, peak(140));
        assert_eq!(bench.focus.state(), FocusState::Focused);
        let moves = bench.moves;
        bench.run(50, peak(140));
        bench.focus.view_changed();
        bench.run(50, |lens| peak(140)(lens) * 3.0);
        assert_eq!(bench.moves, moves);
        bench.run(100, peak(800));
        assert!((bench.lens - 800).abs() <= 26, "lens {}", bench.lens);
    }

    #[test]
    fn a_change_of_the_view_restarts_a_search() {
        let mut bench = Bench::new();
        bench.run(8, |lens| 5.0 * peak(140)(lens));
        bench.focus.view_changed();
        bench.run(60, peak(800));
        assert!((bench.lens - 800).abs() <= 26, "lens {}", bench.lens);
    }

    #[test]
    fn searches_again_after_a_scene_change_or_a_tap() {
        let mut bench = Bench::new();
        bench.run(100, peak(140));
        bench.run(150, peak(800));
        assert!((bench.lens - 800).abs() <= 26, "lens {}", bench.lens);
        let moves = bench.moves;
        bench.focus.trigger();
        bench.run(100, peak(800));
        assert!(bench.moves > moves + 10);
        assert!((bench.lens - 800).abs() <= 26);
        assert_eq!(bench.focus.state(), FocusState::Focused);
        bench.focus.once = true;
        bench.run(100, peak(140));
        assert!((bench.lens - 800).abs() <= 26, "searched without a request, lens {}", bench.lens);
        bench.focus.trigger();
        assert_eq!(bench.focus.state(), FocusState::Scanning);
        bench.run(100, peak(140));
        assert!((bench.lens - 140).abs() <= 26, "lens {}", bench.lens);
    }

    #[test]
    fn tells_a_weak_peak_from_noise() {
        // Measured with the main camera of a Galaxy A52 in a dim room.
        let room = [145, 148, 144, 140, 138, 138, 137, 137, 140, 140, 139];
        let flat = [137, 139, 138, 136, 139, 137, 138, 140, 137, 138, 138];
        let focus = ContrastFocus::new((187, 759), 282).unwrap();
        let scan = |values: [u16; 11]| {
            let samples: Vec<_> = values.iter().zip(0..).map(|(&v, i)| (187 + 57 * i, f32::from(v) / 1000.0)).collect();
            focus.evaluate(&samples, false)
        };
        let State::Scan { positions, .. } = scan(room) else { panic!("missed the peak") };
        assert_eq!((positions[0], positions[positions.len() - 1]), (286, 202));
        assert!(matches!(scan(flat), State::Hold { found: false, position: 282, .. }));
    }

    #[test]
    fn uses_the_fallback_without_contrast() {
        let mut bench = Bench::new();
        bench.run(100, |_| 0.01);
        assert_eq!((bench.lens, bench.focus.state()), (300, FocusState::Failed));
        assert!(ContrastFocus::new((5, 5), 5).is_none());
    }
}
