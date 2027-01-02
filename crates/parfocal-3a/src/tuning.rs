use crate::white_balance::Warmth;
use serde::{Deserialize, Deserializer};
use std::fmt;

/// Leave out what has not been measured.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tuning {
    pub bit_depth: u8,
    /// For the R, Gr, Gb and B pixels.
    pub black_level: Option<[u16; 4]>,
    pub gain: GainModel,
    /// Frames from the one that the sensor sends during the change until a new
    /// `V4L2_CID_EXPOSURE` value shows.
    pub exposure_delay: Option<u8>,
    pub gain_delay: Option<u8>,
    /// The deadline for new settings is before the next frame's start, by the shortest pause of two frames.
    #[serde(default)]
    pub takes_settings_early: bool,
    /// Positions that the module is calibrated for. Drivers know only what the motor's chip accepts,
    /// and the lens can hit its stops there. Without this, nothing moves the lens.
    pub lens: Option<LensRange>,
    /// Sorted by temperature.
    #[serde(default)]
    pub colour_matrix: Vec<ColourMatrix>,
    pub lens_shading: Option<LensShading>,
    /// Instead of a measured grid: `[a, b]` for the gain 1 + a r² + b r⁴ in all colours, r = 1 in the corners
    /// of a sensor of 4:3.
    #[serde(default, deserialize_with = "falloff")]
    pub lens_falloff: Option<LensShading>,
    /// Instead of a measured `colour_matrix`: one matrix for all lights.
    pub colours: Option<[[f32; 3]; 3]>,
    /// Without it, light is shown with the sRGB curve alone.
    pub tones: Option<Tones>,
    pub calibration: Option<[Calibration; 2]>,
    pub noise: Option<NoiseModel>,
    /// For a service that corrects the lens shading: up to the first light index it counts nearly
    /// all of the picture, and from the second one only what is not too dark.
    pub shading_light: Option<(f32, f32)>,
    pub exposure: Option<ExposurePlan>,
    /// Instead of `exposure` for videos.
    pub video_exposure: Option<ExposurePlan>,
    /// How strongly the sensor sees red and blue against green, compared with the Samsung GW1P.
    /// With this, white balance looks for the colours of usual lights. Without it, it makes the mean grey.
    pub colour_response: Option<[f32; 2]>,
    /// How many stops of red automatic white balance leaves in the picture for each stop that red is stronger
    /// against blue than in daylight. Needs `colour_response`. Not used with measured matrices.
    pub warmth: Option<f32>,
    /// For the image processors of Titan 170, where the manufacturer's tuning is missing.
    pub processor: Option<Processor>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExposurePlan {
    /// Gain and microseconds, from bright to dark. In between only the value that differs changes.
    pub steps: Vec<(f32, f32)>,
    /// Above this gain, the picture stays dark.
    pub most_gain: Option<f32>,
    /// Mean brightness from 0 to 1 between two values of [`light_index`].
    pub brightness: Vec<(f32, f32, f32)>,
    /// Factor for the brightness by how many stops the brightest parts are above the middle of the picture.
    /// Without it, the whole picture counts evenly.
    #[serde(default)]
    pub contrast: Vec<(f32, f32)>,
    /// With `contrast`, the edges count as much as the middle.
    #[serde(default)]
    pub even: bool,
}

/// Qualcomm's measure of the light. It is higher in the dark, by 23.4 for half the light.
/// The constant was measured on the Galaxy A52's main camera.
pub fn light_index(exposure_ns: f64, gain: f64) -> f64 {
    ((exposure_ns * gain).ln() / 1.03f64.ln() - 285.0).clamp(1.0, 999.0)
}

/// Converts the driver's analogue gain code: `gain = (m0 * code + c0) / (m1 * code + c1)`.
/// This is the formula from the MIPI CCS specification.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GainModel {
    pub m0: i32,
    pub c0: i32,
    pub m1: i32,
    pub c1: i32,
}

/// In the driver's units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LensRange {
    pub min: i32,
    pub max: i32,
    pub default: i32,
}

/// White-balanced sensor RGB to linear sRGB, for one light temperature.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColourMatrix {
    pub temperature_k: u32,
    pub rows: [[f32; 3]; 3],
}

/// Measured under one light. Gains are G/R and G/B on the grey patches.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Calibration {
    pub gains: [f32; 2],
    pub matrix: [[f32; 3]; 3],
    pub shading: LensShading,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoiseModel {
    pub readout: (u32, u32),
    pub samples: Vec<Noise>,
}

/// In sensor codes after black subtraction, variance = read + shot * signal.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Noise {
    pub gain: f32,
    pub black: [f32; 4],
    pub read: f32,
    pub shot: f32,
}

/// The contrast that the picture gets before the sRGB curve. Both light and result go from 0 to 1:
/// (1 + knee) light^contrast / (light^contrast + knee). A smaller knee makes the middle brighter.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tones {
    pub contrast: f64,
    pub knee: f64,
}

impl Tones {
    pub fn apply(&self, light: f64) -> f64 {
        let v = light.powf(self.contrast);
        (1.0 + self.knee) * v / (v + self.knee)
    }

    /// The opposite of `apply`.
    pub fn light(&self, shown: f64) -> f64 {
        (self.knee * shown / (1.0 + self.knee - shown)).powf(1.0 / self.contrast)
    }
}

/// The noise of one pixel in sensor codes, and how strong the filters are.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Processor {
    /// Standard deviation in the dark: a fixed part, and one that grows with the gain.
    pub read: [f64; 2],
    /// Variance for each code of signal and each step of gain.
    pub shot: f64,
    pub live: Strength,
    pub photo: Strength,
    pub all_pixels: Option<AllPixels>,
}

/// The same for the readout that does not join pixels of one colour. From `below_gain` on, a normal photo gets enlarged.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllPixels {
    pub read: [f64; 2],
    pub shot: f64,
    pub photo: Strength,
    pub below_gain: f64,
}

/// `luma` and `chroma`: differences up to this many standard deviations of the noise are smoothed.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Strength {
    pub luma: f64,
    pub chroma: f64,
    pub sharpness: f64,
}

impl NoiseModel {
    fn at(&self, size: (u32, u32), gain: f32) -> Option<Noise> {
        if self.readout != size {
            return None;
        }
        let samples = &self.samples;
        let i = samples.partition_point(|s| s.gain < gain);
        let a = *samples.get(i.saturating_sub(1))?;
        let Some(b) = samples.get(i).filter(|_| i > 0) else { return Some(a) };
        let t = (gain - a.gain) / (b.gain - a.gain);
        let mix = |x: f32, y: f32| x + t * (y - x);
        Some(Noise {
            gain,
            black: std::array::from_fn(|i| mix(a.black[i], b.black[i])),
            read: mix(a.read.sqrt(), b.read.sqrt()).powi(2),
            shot: mix(a.shot, b.shot),
        })
    }
}

/// Gain grids in row order, stretched over the full sensor area.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LensShading {
    pub columns: usize,
    pub rows: usize,
    pub r: Vec<f32>,
    pub gr: Vec<f32>,
    pub gb: Vec<f32>,
    pub b: Vec<f32>,
}

impl LensShading {
    pub fn at(&self, channel: usize, x: f32, y: f32) -> f32 {
        let plane = [&self.r, &self.gr, &self.gb, &self.b][channel];
        let (columns, rows) = (self.columns, self.rows);
        let split = |at: f32, points: usize| {
            let at = at.clamp(0.0, 1.0) * (points - 1) as f32;
            let first = (at as usize).min(points - 2);
            (first, at - first as f32)
        };
        let ((column, fx), (row, fy)) = (split(x, columns), split(y, rows));
        let line = |row: usize| {
            let i = row * columns + column;
            plane[i] + (plane[i + 1] - plane[i]) * fx
        };
        line(row) + (line(row + 1) - line(row)) * fy
    }
}

fn falloff<'d, D: Deserializer<'d>>(from: D) -> Result<Option<LensShading>, D::Error> {
    const COLUMNS: usize = 17;
    const ROWS: usize = 13;
    let [a, b] = <[f32; 2]>::deserialize(from)?;
    let from_centre = |i: usize, count: usize| 2.0 * i as f32 / (count - 1) as f32 - 1.0;
    let gains = (0..COLUMNS * ROWS).map(|i| {
        let (x, y) = (from_centre(i % COLUMNS, COLUMNS), from_centre(i / COLUMNS, ROWS));
        let square = 0.64 * x * x + 0.36 * y * y;
        1.0 + a * square + b * square * square
    });
    let gains: Vec<f32> = gains.collect();
    let [r, gr, gb] = std::array::from_fn(|_| gains.clone());
    Ok(Some(LensShading { columns: COLUMNS, rows: ROWS, r, gr, gb, b: gains }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuningError(String);

impl fmt::Display for TuningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TuningError {}

impl Tuning {
    pub fn calibration_warning(tuning: Option<&Self>) -> Option<String> {
        let missing = [
            ("gain", tuning.is_none()),
            ("black_level", tuning.is_none_or(|t| t.black_level.is_none())),
            ("exposure_delay", tuning.is_none_or(|t| t.exposure_delay.is_none())),
            ("gain_delay", tuning.is_none_or(|t| t.gain_delay.is_none())),
            ("colour_matrix", tuning.is_none_or(|t| t.colour_matrix.is_empty() && t.calibration.is_none())),
            ("lens_shading", tuning.is_none_or(|t| t.measured_shading().is_none())),
        ];
        let names: Vec<_> = missing.into_iter().filter_map(|(name, absent)| absent.then_some(name)).collect();
        (!names.is_empty()).then(|| format!("uncalibrated fields: {}", names.join(", ")))
    }

    pub fn black_at(&self, size: (u32, u32), gain: f32) -> Option<[f32; 4]> {
        self.noise
            .as_ref()
            .and_then(|model| model.at(size, gain))
            .map(|n| n.black)
            .or_else(|| self.black_level.map(|b| b.map(f32::from)))
    }

    pub fn variance(&self, size: (u32, u32), gain: f32) -> [f32; 2] {
        let Some(n) = self.noise.as_ref().and_then(|model| model.at(size, gain)) else { return [0.; 2] };
        let span = ((1u32 << self.bit_depth) - 1) as f32 - n.black.iter().sum::<f32>() * 0.25;
        [n.read / (span * span), n.shot / span]
    }

    /// The matrix in use without `calibration`. Of the measured ones, that of the middle light.
    pub fn matrix(&self) -> Option<[[f32; 3]; 3]> {
        self.colour_matrix.get(self.colour_matrix.len() / 2).map(|m| m.rows).or(self.colours)
    }

    pub(crate) fn warmth(&self) -> Option<Warmth> {
        let measured = self.calibration.is_some() || !self.colour_matrix.is_empty();
        let amount = self.warmth.filter(|_| !measured)?;
        Some(Warmth { amount, response: self.colour_response? })
    }

    pub fn shading(&self) -> Option<&LensShading> {
        self.measured_shading().or(self.lens_falloff.as_ref())
    }

    pub fn measured_shading(&self) -> Option<&LensShading> {
        self.lens_shading.as_ref().or_else(|| self.calibration.as_ref().map(|c| &c[0].shading))
    }

    pub fn parse(text: &str) -> Result<Self, TuningError> {
        let t: Self = toml::from_str(text).map_err(|e| TuningError(e.to_string()))?;
        let fail = |why: &str| Err(TuningError(why.into()));
        if !(8..=16).contains(&t.bit_depth) {
            return fail("bit_depth has to be between 8 and 16");
        }
        if t.black_level.iter().flatten().any(|&b| u32::from(b) >= 1 << t.bit_depth) {
            return fail("black_level exceeds bit_depth");
        }
        if (t.gain.m0 == 0) == (t.gain.m1 == 0) {
            return fail("exactly one of gain.m0 and gain.m1 has to be zero");
        }
        if [t.exposure_delay, t.gain_delay].contains(&Some(0)) {
            return fail("exposure_delay and gain_delay must be at least one frame");
        }
        if t.lens.is_some_and(|l| l.min >= l.max || !(l.min..=l.max).contains(&l.default)) {
            return fail("lens needs min below max, and default between them");
        }
        if !t.colour_matrix.is_sorted_by(|a, b| a.temperature_k < b.temperature_k) {
            return fail("colour_matrix entries have to be sorted by temperature_k");
        }
        if t.colour_matrix.iter().flat_map(|m| m.rows.iter().flatten()).any(|v| !v.is_finite()) {
            return fail("colour_matrix has a value that is not finite");
        }
        let white = ((1u32 << t.bit_depth) - 1) as f32;
        if let Some(model) = &t.noise {
            if model.readout.0 == 0 || model.readout.1 == 0 || model.samples.is_empty() {
                return fail("noise needs a readout size and measured samples");
            }
            if !model.samples.is_sorted_by(|a, b| a.gain < b.gain)
                || model.samples.iter().any(|n| {
                    !n.gain.is_finite()
                        || n.gain <= 0.
                        || !n.read.is_finite()
                        || n.read < 0.
                        || !n.shot.is_finite()
                        || n.shot <= 0.
                        || n.black.iter().any(|b| !(0.0..white).contains(b))
                })
            {
                return fail(
                    "noise needs rising gains, black below white and finite non-negative variance with positive slope",
                );
            }
        }
        if let Some(p) = &t.processor {
            let strengths: Vec<Strength> = [p.live, p.photo].into_iter().chain(p.all_pixels.map(|a| a.photo)).collect();
            let whole = p.all_pixels.map(|a| [a.read[0], a.read[1], a.shot, a.below_gain]);
            let numbers = strengths.iter().flat_map(|s| [s.luma, s.chroma, s.sharpness]);
            let mut all = p.read.into_iter().chain([p.shot]).chain(numbers).chain(whole.into_iter().flatten());
            if !all.all(|v| (0.0..=100.0).contains(&v)) {
                return fail("processor has a value outside 0 to 100");
            }
            // More does not fit into the processor's fields.
            if strengths.iter().any(|s| s.sharpness > 2.0) {
                return fail("processor has a sharpness above 2");
            }
        }
        if t.tones.is_some_and(|t| !(0.5..=3.0).contains(&t.contrast) || !(0.01..=100.0).contains(&t.knee)) {
            return fail("tones needs a contrast of 0.5 to 3 and a knee of 0.01 to 100");
        }
        if t.colours.iter().flatten().any(|row| !(0.99..=1.01).contains(&row.iter().sum::<f32>())) {
            return fail("each row of colours needs the sum 1, so that grey stays grey");
        }
        if let Some([a, b]) = &t.calibration {
            if t.lens_shading.is_some() || !t.colour_matrix.is_empty() {
                return fail("calibration replaces colour_matrix and lens_shading");
            }
            if (a.shading.columns, a.shading.rows) != (b.shading.columns, b.shading.rows)
                || [a, b].iter().any(|c| {
                    c.gains.iter().any(|g| !(0.25..=8.).contains(g))
                        || c.matrix.iter().flatten().any(|x| !x.is_finite())
                })
                || 1.1 * a.gains[0] / a.gains[1] >= b.gains[0] / b.gains[1]
            {
                return fail("calibration needs warm then cool light with at least 10% change in B/R, finite matrices and matching grids");
            }
        }
        for s in t.lens_shading.iter().chain(&t.lens_falloff).chain(t.calibration.iter().flatten().map(|c| &c.shading))
        {
            let cells = s.columns.checked_mul(s.rows).filter(|_| s.columns >= 2 && s.rows >= 2);
            for grid in [&s.r, &s.gr, &s.gb, &s.b] {
                if Some(grid.len()) != cells || grid.iter().any(|v| !(v.is_finite() && *v > 0.0)) {
                    return fail("each lens_shading grid needs columns * rows positive gains");
                }
            }
        }
        if t.colour_response.iter().flatten().any(|c| !(0.25..=4.0).contains(c)) {
            return fail("colour_response needs factors around 1");
        }
        if t.warmth.is_some_and(|w| !(0.0..=0.5).contains(&w) || t.colour_response.is_none()) {
            return fail("warmth needs colour_response and 0 to 0.5 stops");
        }
        for e in t.exposure.iter().chain(&t.video_exposure) {
            let steps = e.steps.iter().all(|(gain, us)| gain.is_finite() && us.is_finite() && *gain > 0.0 && *us > 0.0);
            if !steps || e.steps.is_empty() || !e.steps.is_sorted_by(|a, b| a.0 <= b.0 && a.1 <= b.1) {
                return fail("exposure.steps have to rise");
            }
            if e.most_gain.is_some_and(|g| !(1.0..=1000.0).contains(&g)) {
                return fail("exposure.most_gain has to be at least 1");
            }
            let ranges = e.brightness.iter().all(|(from, to, mean)| from <= to && *mean > 0.0 && *mean < 1.0);
            if !ranges || e.brightness.is_empty() || !e.brightness.is_sorted_by(|a, b| a.1 <= b.0) {
                return fail("exposure.brightness needs ranges in order and values between 0 and 1");
            }
            if !e.contrast.is_sorted_by(|a, b| a.0 < b.0) || e.contrast.iter().any(|c| !(0.1..=2.0).contains(&c.1)) {
                return fail("exposure.contrast needs rising stops and factors around 1");
            }
        }
        Ok(t)
    }
}

impl ExposurePlan {
    pub(crate) fn contrast_at(&self, stops: f32) -> f32 {
        let after = self.contrast.partition_point(|c| c.0 < stops);
        match (after.checked_sub(1).map(|i| self.contrast[i]), self.contrast.get(after)) {
            (Some(a), Some(b)) => a.1 + (b.1 - a.1) * (stops - a.0) / (b.0 - a.0),
            (Some(a), None) => a.1,
            (None, b) => b.map_or(1.0, |b| b.1),
        }
    }

    pub(crate) fn brightness_at(&self, light: f32) -> f32 {
        let next = self.brightness.iter().position(|(_, to, _)| light <= *to);
        let Some(next) = next else { return self.brightness[self.brightness.len() - 1].2 };
        let (from, _, mean) = self.brightness[next];
        match next.checked_sub(1).map(|i| self.brightness[i]) {
            Some((_, end, before)) if light < from => before + (mean - before) * (light - end) / (from - end),
            _ => mean,
        }
    }
}

impl GainModel {
    /// `None` if the formula breaks in the range.
    pub fn range(&self, (min, max): (i32, i32)) -> Option<(f32, f32)> {
        // With no pole between the endpoints, the gain is monotone.
        let denominator = |code| i64::from(self.m1) * i64::from(code) + i64::from(self.c1);
        let (a, b) = (denominator(min), denominator(max));
        if min > max || a == 0 || a.signum() != b.signum() {
            return None;
        }
        let (a, b) = (self.gain(min), self.gain(max));
        (a.is_finite() && b.is_finite() && a > 0.0 && b > 0.0).then_some((a.min(b), a.max(b)))
    }

    pub fn gain(&self, code: i32) -> f32 {
        let at = |m: i32, c: i32| (i64::from(m) * i64::from(code) + i64::from(c)) as f32;
        at(self.m0, self.c0) / at(self.m1, self.c1)
    }

    pub fn code(&self, gain: f32) -> i32 {
        self.raw_code(gain).round() as i32
    }

    pub(crate) fn raw_code(&self, gain: f32) -> f64 {
        let [m0, c0, m1, c1] = [self.m0, self.c0, self.m1, self.c1].map(f64::from);
        let gain = f64::from(gain);
        (c0 - c1 * gain) / (m1 * gain - m0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str =
        "bit_depth = 10\nblack_level = [64, 64, 64, 64]\ngain = { m0 = 0, c0 = 512, m1 = -1, c1 = 512 }\n";

    #[test]
    fn shipped_files_parse() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/tuning");
        let mut count = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            Tuning::parse(&std::fs::read_to_string(&path).unwrap()).unwrap_or_else(|e| panic!("{path:?}: {e}"));
            count += 1;
        }
        assert!(count > 0);
    }

    #[test]
    fn sensor_profiles_report_missing_calibration() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/tuning");
        for (sensor, unity, twice, black) in [
            ("sony,imx219", 0, 128, Some(64)),
            ("sony,imx258", 0, 256, Some(64)),
            ("ovti,ov5693", 1, 2, Some(16)),
            ("ovti,ov13858", 128, 256, None),
        ] {
            let text = std::fs::read_to_string(format!("{dir}/{sensor}.toml")).unwrap();
            let tuning = Tuning::parse(&text).unwrap();
            assert_eq!((tuning.gain.code(1.), tuning.gain.code(2.)), (unity, twice));
            assert_eq!(tuning.black_level, black.map(|v| [v; 4]));
            assert_eq!((tuning.exposure_delay, tuning.gain_delay), (None, None));
            let warning = Tuning::calibration_warning(Some(&tuning)).unwrap();
            assert_eq!(warning.contains("black_level"), black.is_none());
            assert!(warning.contains("exposure_delay, gain_delay, colour_matrix, lens_shading"));
        }
    }

    #[test]
    fn falloff_becomes_a_grid() {
        let falloff = format!("{MINIMAL}\nlens_falloff = [3.0, 0.5]\n");
        let t = Tuning::parse(&falloff).unwrap();
        assert!(t.measured_shading().is_none());
        let gain = |x, y| t.shading().unwrap().at(0, x, y);
        assert_eq!((gain(0.5, 0.5), gain(0.0, 1.0)), (1.0, 4.5));
        assert!((gain(1.0, 0.5) - (1.0 + 3.0 * 0.64 + 0.5 * 0.64 * 0.64)).abs() < 1e-5);
        assert!(Tuning::parse(&falloff.replace("3.0", "-3.0")).is_err());
    }

    #[test]
    fn measured_matrices_come_first() {
        let fitted = "colours = [[1.5, -0.25, -0.25], [-0.5, 2.0, -0.5], [0.0, -1.0, 2.0]]";
        let measured = "[[colour_matrix]]\ntemperature_k = 4000\nrows = [[1, 0, 0], [0, 1, 0], [0, 0, 1]]";
        let matrix = |text: String| Tuning::parse(&format!("{MINIMAL}{text}")).unwrap().matrix().unwrap();
        assert_eq!(matrix(fitted.into())[1], [-0.5, 2.0, -0.5]);
        assert_eq!(matrix(format!("{fitted}\n{measured}"))[1], [0.0, 1.0, 0.0]);
    }

    #[test]
    fn computed_noise_model() {
        let mut t = Tuning::parse(MINIMAL).unwrap();
        let size = (4032, 3024);
        assert_eq!(t.variance(size, 1.), [0.; 2]);
        t.noise = Some(NoiseModel {
            readout: size,
            samples: vec![
                Noise { gain: 1., black: [63.; 4], read: 1., shot: 1. },
                Noise { gain: 3., black: [65.; 4], read: 9., shot: 3. },
            ],
        });
        assert_eq!(t.black_at(size, 2.), Some([64.; 4]));
        assert_eq!(t.variance(size, 2.), [4. / (959. * 959.), 2. / 959.]);
        assert_eq!(t.black_at(size, 0.), Some([63.; 4]));
        assert_eq!(t.black_at(size, 4.), Some([65.; 4]));
        for other in [(2016, 1512), (4032, 2272)] {
            assert_eq!(t.variance(other, 2.), [0.; 2]);
            assert_eq!(t.black_at(other, 4.), Some([64.; 4]));
        }
    }

    #[test]
    fn gain_codes_round_trip() {
        let sony = Tuning::parse(MINIMAL).unwrap().gain;
        assert_eq!((sony.gain(0), sony.gain(256), sony.gain(448)), (1.0, 2.0, 8.0));
        let samsung = GainModel { m0: 1, c0: 0, m1: 0, c1: 32 };
        assert_eq!((samsung.gain(32), samsung.gain(512)), (1.0, 16.0));
        for code in 32..448 {
            assert_eq!(sony.code(sony.gain(code)), code);
            assert_eq!(samsung.code(samsung.gain(code)), code);
        }
    }

    #[test]
    fn rejects_bad_files() {
        let bad = [
            MINIMAL.replace("64, 64]", "64, 1024]"),
            MINIMAL.replace("m0 = 0", "m0 = 1"),
            format!("{MINIMAL}exposure_delay = 0"),
            format!("{MINIMAL}gain_delay = 0"),
            format!("{MINIMAL}lens = {{ min = 9, max = 5, default = 7 }}"),
            format!("{MINIMAL}lens = {{ min = 5, max = 9, default = 0 }}"),
            MINIMAL.replace("bit_depth", "bit_dept"),
            format!("{MINIMAL}colours = [[1.5, 0, 0], [0, 1, 0], [0, 0, 1]]"),
            include_str!("../../../data/tuning/samsung,s5kgw1p.toml").replace("sharpness = 2.0", "sharpness = 2.1"),
            format!("{MINIMAL}warmth = 0.1"),
            format!("{MINIMAL}colour_response = [1, 1]\nwarmth = 1"),
            format!("{MINIMAL}[lens_shading]\ncolumns = 2\nrows = 2\nr = [1.0]\ngr = []\ngb = []\nb = []\n"),
        ];
        for text in bad {
            assert!(Tuning::parse(&text).is_err(), "accepted:\n{text}");
        }
    }
}
