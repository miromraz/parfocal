use crate::{AutoFocus, FrameStats};

/// Steps the lens through its range and keeps the sharpest position. It searches again
/// when the picture's contrast changes for good.
#[derive(Debug, Clone)]
pub struct ContrastFocus {
    range: (i32, i32),
    fallback: i32,
    state: State,
    wait: u32,
}

#[derive(Debug, Clone)]
enum State {
    Scan { positions: Vec<i32>, sharpness: Vec<f32>, settle: u32, fine: bool },
    Hold { position: i32, settle: u32, reference: f32, changed: u32 },
}

impl ContrastFocus {
    /// Flickering light may never give us steady exposure.
    const FOCUS_ANYWAY: u32 = 15;
    const COARSE_STEPS: i32 = 10;
    /// Frames until the lens has moved and a frame was exposed at the new place.
    const SETTLE: u32 = 3;
    /// Relative contrast between the best and the worst position that counts as a peak.
    const PEAK: f32 = 0.1;
    /// Relative change that starts a new search when it lasts for `PATIENCE` frames.
    const CHANGE: f32 = 0.35;
    const PATIENCE: u32 = 15;

    /// `fallback` is used when no position is sharper than the others, as in the dark.
    /// Returns `None` for an empty range.
    pub fn new(range: (i32, i32), fallback: i32) -> Option<Self> {
        if range.1.checked_sub(range.0)? <= 0 {
            return None;
        }
        Some(Self {
            range,
            fallback: fallback.clamp(range.0, range.1),
            state: Self::coarse(range),
            wait: Self::FOCUS_ANYWAY,
        })
    }

    pub(crate) fn ready(&mut self, steady: bool) -> bool {
        self.wait = if steady { 0 } else { self.wait.saturating_sub(1) };
        self.wait == 0
    }

    fn coarse((min, max): (i32, i32)) -> State {
        let at = |i| min + (i64::from(max - min) * i64::from(i) / i64::from(Self::COARSE_STEPS)) as i32;
        State::Scan {
            positions: (0..=Self::COARSE_STEPS).map(at).collect(),
            sharpness: vec![],
            settle: Self::SETTLE,
            fine: false,
        }
    }

    fn hold(position: i32) -> State {
        State::Hold { position, settle: Self::SETTLE, reference: 0.0, changed: 0 }
    }

    /// What to do once every position of a scan is measured.
    fn evaluate(&self, positions: &[i32], sharpness: &[f32], fine: bool) -> State {
        let best = (0..positions.len()).max_by(|&a, &b| sharpness[a].total_cmp(&sharpness[b])).unwrap_or(0);
        let worst = sharpness.iter().copied().fold(f32::INFINITY, f32::min);
        let step = (self.range.1 - self.range.0) / Self::COARSE_STEPS;
        if !fine && sharpness[best] - worst <= sharpness[best] * Self::PEAK {
            return Self::hold(self.fallback);
        }
        if fine || step < 4 {
            return Self::hold(positions[best]);
        }
        let around = [-3, -2, -1, 0, 1, 2, 3].map(|i| positions[best].saturating_add(step * i / 4));
        State::Scan {
            positions: around.into_iter().filter(|p| (self.range.0..=self.range.1).contains(p)).collect(),
            sharpness: vec![],
            settle: Self::SETTLE,
            fine: true,
        }
    }
}

impl AutoFocus for ContrastFocus {
    fn update(&mut self, stats: &FrameStats, position: i32) -> Option<i32> {
        match &mut self.state {
            State::Scan { positions, sharpness, settle, fine } => {
                let target = positions[sharpness.len()];
                if position != target {
                    return Some(target);
                }
                if *settle > 0 {
                    *settle -= 1;
                    return None;
                }
                sharpness.push(stats.sharpness);
                *settle = Self::SETTLE;
                if let Some(next) = positions.get(sharpness.len()) {
                    return Some(*next);
                }
                let (positions, sharpness, fine) = (std::mem::take(positions), std::mem::take(sharpness), *fine);
                self.state = self.evaluate(&positions, &sharpness, fine);
                self.update(stats, position)
            }
            State::Hold { position: wanted, settle, reference, changed } => {
                if position != *wanted {
                    return Some(*wanted);
                }
                if *settle > 0 {
                    *settle -= 1;
                    *reference = stats.sharpness;
                    return None;
                }
                let steady = (stats.sharpness - *reference).abs() <= *reference * Self::CHANGE;
                *changed = if steady { 0 } else { *changed + 1 };
                if *changed >= Self::PATIENCE {
                    self.trigger();
                    self.wait = Self::FOCUS_ANYWAY;
                }
                None
            }
        }
    }

    fn trigger(&mut self) {
        self.state = Self::coarse(self.range);
        self.wait = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lens that arrives one frame after the command, and a scene with its peak at `best`.
    struct Bench {
        focus: ContrastFocus,
        lens: i32,
        commanded: i32,
        moves: usize,
    }

    impl Bench {
        fn new() -> Self {
            Self { focus: ContrastFocus::new((0, 1023), 300).unwrap(), lens: 0, commanded: 0, moves: 0 }
        }

        fn run(&mut self, frames: usize, sharpness: impl Fn(i32) -> f32) {
            for _ in 0..frames {
                let stats = FrameStats {
                    sequence: 0,
                    luma_histogram: vec![],
                    mean_rgb: [0.1; 3],
                    sharpness: sharpness(self.lens),
                };
                let command = self.focus.update(&stats, self.commanded);
                self.lens = self.commanded;
                if let Some(position) = command {
                    self.moves += usize::from(position != self.commanded);
                    self.commanded = position;
                }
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
            assert!((bench.lens - best).abs() <= 26, "peak {best}, lens {}", bench.lens);
            let moves = bench.moves;
            bench.run(200, peak(best));
            assert_eq!(bench.moves, moves, "moved without a reason");
        }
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
    }

    #[test]
    fn uses_the_fallback_without_contrast() {
        let mut bench = Bench::new();
        bench.run(100, |_| 0.01);
        assert_eq!(bench.lens, 300);
        assert!(ContrastFocus::new((5, 5), 5).is_none());
    }
}
