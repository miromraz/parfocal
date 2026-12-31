/// What a service outside decided about exposure and white balance, see `ControlLoop::follow`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    /// The frame whose statistics led to it.
    pub sequence: u32,
    /// The first frame that should show it.
    pub frame: u32,
    /// For the sensor driver, in its units.
    pub frame_lines: u32,
    pub exposure_lines: u32,
    pub gain_code: u32,
    pub digital_gain_code: u32,
    pub exposure_ns: u64,
    /// Gain of the sensor, analogue and digital together.
    pub gain: f32,
    /// Gain that the image processor adds.
    pub isp_gain: f32,
    /// A further gain after the statistics, on the way to a new exposure.
    pub predictive: f32,
    pub white_balance: [f32; 3],
    pub light: Light,
    /// The exposure fits the scene.
    pub settled: bool,
    /// How many cells of a grid of 16 by 16 are brighter than 120 of 255, and their mean
    /// brightness. `None` while the exposure changes, or if the service does not tell.
    pub bright: Option<(u32, u32)>,
    /// For a sensor that merges several exposures itself: all of them in the driver's own form. The
    /// numbers above are then those of the shortest one, for the image processor.
    pub merge: Option<[u16; 20]>,
}

/// What the image processor's own settings depend on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Light {
    /// The gain that noise filters should count with.
    pub gain: f32,
    /// See [`light_index`](crate::light_index).
    pub lux: f32,
    pub temperature_k: f32,
    /// How many times longer the shadows are exposed than the highlights.
    pub contrast: f32,
    /// White-balanced sensor RGB to sRGB, row by row, in place of that in the tuning.
    pub matrix: Option<[f32; 9]>,
    /// The tone curve before all others, in place of that in the tuning: 64 factors in 1/4096,
    /// then the slopes between them, as the image processor of Titan 170 takes them.
    pub tones: Option<[u32; 128]>,
    /// What the service leaves for programs that make photos of raw frames. Nobody here reads it.
    pub notes: Option<[f32; 16]>,
    /// How many times brighter the phone's lamp makes the scene, or 0 without it.
    pub led: f32,
}
