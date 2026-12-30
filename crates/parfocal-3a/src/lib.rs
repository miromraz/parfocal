//! Exposure, white balance and focus control. This crate only does arithmetic:
//! it never opens a device, so every algorithm can be tested without hardware.

mod control;
mod decision;
mod exposure;
mod focus;
mod tuning;
mod white_balance;

pub use control::{ControlLoop, Manual, Processing, Reached, SensorRange, Settings};
pub use decision::{Decision, Light};
pub use exposure::{Exposure, ExposureLimits, MeanLumaExposure};
pub use focus::{ContrastFocus, FocusState};
pub use tuning::{light_index, ColourMatrix, ExposurePlan, GainModel, LensRange, LensShading, Tuning, TuningError};
pub use white_balance::GreyWorld;

/// Measurements of one frame, after black level subtraction and before any gain.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameStats {
    /// Which captured frame this describes.
    pub sequence: u32,
    /// Pixel count per brightness step, from black to the sensor's white level.
    pub luma_histogram: Vec<u32>,
    /// Mean linear red, green and blue, from 0 to 1.
    pub mean_rgb: [f32; 3],
    /// Contrast in the focus window. Only useful in comparison with other frames.
    pub sharpness: f32,
}

impl FrameStats {
    /// Mean brightness from 0 to 1, or `None` for an empty histogram.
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

/// Multipliers for the red, green and blue channels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WhiteBalance {
    pub gains: [f32; 3],
    /// Estimated light temperature, for choosing a colour matrix.
    pub temperature_k: Option<f32>,
}

pub trait AutoExposure: Send {
    /// `used` is the exposure `stats` was captured with, not the latest one requested.
    /// The caller tracks the sensor's delay to know it.
    fn update(&mut self, stats: &FrameStats, used: Exposure) -> Exposure;
}

pub trait AutoWhiteBalance: Send {
    fn update(&mut self, stats: &FrameStats) -> WhiteBalance;
}

/// Not created for cameras without a focus motor.
pub trait AutoFocus: Send {
    /// `position` is where the lens was for this frame, and `written` where it was sent
    /// last. `None` means it can stay there.
    fn update(&mut self, stats: &FrameStats, position: i32, written: i32) -> Option<i32>;
    /// Start a new search, for example after a tap.
    fn trigger(&mut self);
}
