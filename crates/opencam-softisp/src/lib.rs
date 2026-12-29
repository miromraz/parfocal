//! The interface of the GPU image processor. Phase 1 fixes the interface.
//! The Vulkan implementation follows in phase 3.

use opencam_3a::FrameStats;
use opencam_v4l2::{BayerOrder, DmaBuf, PixelFormat};
use std::os::fd::BorrowedFd;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Demosaic {
    /// Fast enough for every preview frame.
    Bilinear,
    /// Malvar-He-Cutler, for stills.
    Malvar,
}

/// Everything that can change from one frame to the next.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IspParams {
    /// R, Gr, Gb and B, as a fraction of full scale.
    pub black_level: [f32; 4],
    pub digital_gain: f32,
    pub white_balance: [f32; 3],
    /// White-balanced sensor RGB to linear sRGB.
    pub colour_matrix: [[f32; 3]; 3],
    pub demosaic: Demosaic,
}

/// Turns raw frames into images without copying pixels through the CPU.
///
/// Buffers are imported once per stream and then named by their index.
pub trait SoftIsp: Send {
    type Error: std::error::Error;

    fn import_raw(&mut self, buffers: &[DmaBuf], format: PixelFormat, bayer: BayerOrder) -> Result<(), Self::Error>;

    /// Buffers that the consumer allocated: NV12, YUYV or ARGB8888.
    fn import_output(&mut self, buffers: &[DmaBuf], format: PixelFormat) -> Result<(), Self::Error>;

    /// Start processing. Leave both buffers alone until [`SoftIsp::finish`] returns.
    fn submit(&mut self, sequence: u32, raw: u32, output: u32, params: &IspParams) -> Result<(), Self::Error>;

    /// Becomes readable when the submitted frame is done.
    fn poll_fd(&self) -> Option<BorrowedFd<'_>>;

    /// The finished frame's statistics, or `None` if the GPU is still busy.
    fn finish(&mut self) -> Result<Option<FrameStats>, Self::Error>;
}
