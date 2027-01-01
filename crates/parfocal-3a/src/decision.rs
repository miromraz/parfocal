/// What a service outside decided, see `ControlLoop::follow`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    pub sequence: u32,
    pub frame: u32,
    /// For the sensor driver, in its units.
    pub frame_lines: u32,
    pub exposure_lines: u32,
    pub gain_code: u32,
    pub digital_gain_code: u32,
    pub exposure_ns: u64,
    /// Gain of the sensor, analogue and digital together.
    pub gain: f32,
    pub isp_gain: f32,
    /// A further gain after the statistics, on the way to a new exposure.
    pub predictive: f32,
    pub white_balance: [f32; 3],
    pub light: Light,
    pub settled: bool,
    /// Cells above 120 of 255, in a grid of 16 by 16, and their mean. `None` during changes.
    pub bright: Option<(u32, u32)>,
    pub touch: Touch,
    /// For a sensor that merges exposures. The numbers above are then those of the shortest one.
    pub merge: Option<[u16; 20]>,
}

/// How far the exposure for a chosen part of the picture is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Touch {
    #[default]
    None,
    Converging,
    Done,
    /// The scene under it is another one.
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Light {
    pub gain: f32,
    /// See [`light_index`](crate::light_index).
    pub lux: f32,
    pub temperature_k: f32,
    /// How many times longer the shadows are exposed than the highlights.
    pub contrast: f32,
    /// White-balanced sensor RGB to sRGB, row by row.
    pub matrix: Option<[f32; 9]>,
    /// The first tone curve: 64 factors in 1/4096, then the slopes between them, as Titan 170 takes them.
    pub tones: Option<[u32; 128]>,
    pub notes: Option<[f32; 16]>,
    /// How many times brighter the phone's lamp makes the scene, or 0 without it.
    pub led: f32,
}
