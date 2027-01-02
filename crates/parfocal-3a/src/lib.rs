//! Exposure, white balance and focus control: arithmetic only, no devices.

mod control;
mod decision;
mod exposure;
mod focus;
mod tuning;
mod white_balance;

pub use control::{ControlLoop, Manual, Metering, Processing, Reached, SensorRange, Settings};
pub use decision::{Decision, Light, Touch};
pub use exposure::{Exposure, ExposureLimits, MeanLumaExposure};
pub use focus::{ContrastFocus, FocusState};
pub use tuning::{
    light_index, AllPixels, Calibration, ColourMatrix, ExposurePlan, GainModel, LensRange, LensShading, Noise,
    NoiseModel, Processor, Strength, Tones, Tuning, TuningError,
};
pub use white_balance::GreyWorld;

/// After black level subtraction and before any gain.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameStats {
    pub sequence: u32,
    /// Pixel count per brightness step, from black to the sensor's white level.
    pub luma_histogram: Vec<u32>,
    /// Linear, from 0 to 1.
    pub mean_rgb: [f32; 3],
    pub sharpness: f32,
    pub cells: Cells,
}

/// Parts of the metered area row by row, linear from 0 to 1. Empty if the hardware does not measure them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cells {
    pub columns: usize,
    pub rgb: Vec<[f32; 3]>,
}

impl FrameStats {
    /// From 0 to 1, or `None` for an empty histogram.
    pub fn mean_luma(&self) -> Option<f32> {
        let last = self.luma_histogram.len().checked_sub(1).filter(|&n| n > 0)?;
        let (mut pixels, mut sum) = (0f64, 0f64);
        for (step, &count) in self.luma_histogram.iter().enumerate() {
            pixels += f64::from(count);
            sum += f64::from(count) * step as f64;
        }
        (pixels > 0.0).then(|| (sum / pixels / last as f64) as f32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WhiteBalance {
    pub gains: [f32; 3],
    pub temperature_k: Option<f32>,
}

pub trait AutoExposure: Send {
    /// `used` is the exposure `stats` was captured with, not the latest one requested.
    fn update(&mut self, stats: &FrameStats, used: Exposure) -> Exposure;
}

pub trait AutoWhiteBalance: Send {
    fn update(&mut self, stats: &FrameStats) -> WhiteBalance;
}

pub trait AutoFocus: Send {
    /// `position` is where the lens was for this frame, and `written` where it was sent last.
    fn update(&mut self, stats: &FrameStats, position: i32, written: i32) -> Option<i32>;
    fn trigger(&mut self);
}
