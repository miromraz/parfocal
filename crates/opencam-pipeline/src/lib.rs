//! The interface between the daemon and the code for one kind of capture hardware.
//!
//! Phase 1 fixes the interface. The Qualcomm CAMSS backend follows in phase 2.

use opencam_discovery::{Camera, MediaGraph};
use opencam_v4l2::{BayerOrder, DmaBuf, Frame, PixelFormat};
use std::{fmt, os::fd::BorrowedFd};

#[derive(Debug)]
pub enum Error {
    Kernel(opencam_v4l2::Error),
    Discovery(opencam_discovery::Error),
    /// Another stream uses hardware that this one needs.
    Busy(String),
    /// The hardware or driver cannot do what was asked.
    Unsupported(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kernel(e) => e.fmt(f),
            Self::Discovery(e) => e.fmt(f),
            Self::Busy(what) => write!(f, "busy: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<opencam_v4l2::Error> for Error {
    fn from(e: opencam_v4l2::Error) -> Self {
        Self::Kernel(e)
    }
}

impl From<opencam_discovery::Error> for Error {
    fn from(e: opencam_discovery::Error) -> Self {
        Self::Discovery(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamUse {
    /// Smallest readout that covers `min_size` with the full field of view.
    /// On both reference phones that is the 2x2-binned mode.
    Preview { min_size: (u32, u32) },
    /// Every pixel of the sensor.
    Still,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamConfig {
    pub format: PixelFormat,
    /// Set for raw frames, which still need the software ISP.
    pub bayer: Option<BayerOrder>,
}

/// Sensor and lens settings for one frame, in the driver's own units.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameControls {
    pub exposure_lines: Option<i32>,
    pub analogue_gain: Option<i32>,
    pub digital_gain: Option<i32>,
    pub vblank: Option<i32>,
    pub focus: Option<i32>,
}

/// How a backend applied [`FrameControls`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlTiming {
    /// Tied to the buffer's frame through the Request API.
    Exact,
    /// Written at once. The sensor's delay decides which frame shows them.
    Delayed,
}

/// Drives one camera from sensor to memory.
///
/// Call order: `match_topology`, `configure_streams`, `allocate_dmabufs`,
/// `queue_request` for each buffer, `start`. After that, call `handle_frame_done`
/// whenever `poll_fd` is readable.
pub trait PipelineBackend: Send {
    /// Whether this backend can drive `camera`. It only looks at the graph.
    fn match_topology(&self, graph: &MediaGraph, camera: &Camera) -> bool;

    /// Set links and formats. On failure the previous state has to be restored.
    fn configure_streams(&mut self, graph: &MediaGraph, camera: &Camera, stream: StreamUse) -> Result<StreamConfig>;

    /// The driver can return a different number of buffers.
    fn allocate_dmabufs(&mut self, count: u32) -> Result<&[DmaBuf]>;

    /// Hand a buffer to the hardware, with settings for the frame it will hold.
    fn queue_request(&mut self, buffer: u32, controls: &FrameControls) -> Result<ControlTiming>;

    fn start(&mut self) -> Result<()>;

    /// Readable when a frame is done. `None` before buffers are allocated.
    fn poll_fd(&self) -> Option<BorrowedFd<'_>>;

    /// Take one finished frame, or `None` if there is none yet.
    fn handle_frame_done(&mut self) -> Result<Option<Frame>>;

    /// Stop, free the buffers and close every device, so that the sensor powers down.
    /// Safe to call in any state.
    fn teardown(&mut self) -> Result<()>;
}

/// The extra queues of a hardware ISP, in the style of `rkisp1` and `mali-c55`.
/// The blobs use the driver's own uAPI layout, which only its 3A code interprets.
pub trait HardwareIspBackend: PipelineBackend {
    fn queue_parameters(&mut self, sequence: u32, parameters: &[u8]) -> Result<()>;

    /// Statistics of a finished frame and its sequence number.
    fn take_statistics(&mut self) -> Result<Option<(u32, Vec<u8>)>>;
}

// The daemon picks a backend at run time, so both traits have to stay object safe.
const _: Option<&dyn HardwareIspBackend> = None;
