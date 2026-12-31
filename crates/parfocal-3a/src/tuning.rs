use serde::Deserialize;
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
    /// For a service that corrects the lens shading: up to the first light index it counts nearly
    /// all of the picture, and from the second one only what is not too dark.
    pub shading_light: Option<(f32, f32)>,
    pub exposure: Option<ExposurePlan>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExposurePlan {
    /// Gain and microseconds, from bright to dark. In between only the value that differs changes.
    pub steps: Vec<(f32, f32)>,
    /// Mean brightness from 0 to 1 between two values of [`light_index`].
    pub brightness: Vec<(f32, f32, f32)>,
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
            ("colour_matrix", tuning.is_none_or(|t| t.colour_matrix.is_empty())),
            ("lens_shading", tuning.is_none_or(|t| t.lens_shading.is_none())),
        ];
        let names: Vec<_> = missing.into_iter().filter_map(|(name, absent)| absent.then_some(name)).collect();
        (!names.is_empty()).then(|| format!("uncalibrated fields: {}", names.join(", ")))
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
        if let Some(s) = &t.lens_shading {
            let cells = s.columns.checked_mul(s.rows).filter(|_| s.columns >= 2 && s.rows >= 2);
            for grid in [&s.r, &s.gr, &s.gb, &s.b] {
                if Some(grid.len()) != cells || grid.iter().any(|v| !(v.is_finite() && *v > 0.0)) {
                    return fail("each lens_shading grid needs columns * rows positive gains");
                }
            }
        }
        if let Some(e) = &t.exposure {
            let steps = e.steps.iter().all(|(gain, us)| gain.is_finite() && us.is_finite() && *gain > 0.0 && *us > 0.0);
            if !steps || e.steps.is_empty() || !e.steps.is_sorted_by(|a, b| a.0 <= b.0 && a.1 <= b.1) {
                return fail("exposure.steps have to rise");
            }
            let ranges = e.brightness.iter().all(|(from, to, mean)| from <= to && *mean > 0.0 && *mean < 1.0);
            if !ranges || e.brightness.is_empty() || !e.brightness.is_sorted_by(|a, b| a.1 <= b.0) {
                return fail("exposure.brightness needs ranges in order and values between 0 and 1");
            }
        }
        Ok(t)
    }
}

impl ExposurePlan {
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
            format!("{MINIMAL}[lens_shading]\ncolumns = 2\nrows = 2\nr = [1.0]\ngr = []\ngb = []\nb = []\n"),
        ];
        for text in bad {
            assert!(Tuning::parse(&text).is_err(), "accepted:\n{text}");
        }
    }
}
