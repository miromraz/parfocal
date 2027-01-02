//! The interface between the daemon and the code for one kind of capture hardware.

pub mod camss;
pub mod choice;
pub mod developer;
pub mod generic;
mod hdr;
mod helper;
mod ipe;
pub mod merge;
mod phase;
mod photo;
mod programs;
mod raws;
mod stock;
mod titan170;

use parfocal_3a::{FrameStats, LensShading, Light, Tones};
use parfocal_discovery::{Camera, MediaGraph};
use parfocal_v4l2::{BayerOrder, ControlInfo, DmaBuf, Frame, PixelFormat, Rect};
use std::{fmt, os::fd::BorrowedFd};

pub use camss::{CaptureBackend, CaptureDevice};
pub use ipe::WHOLE_WIDTH;
pub use programs::programs;
pub use stock::{ShadingMesh, Tree};
pub use titan170::light_statistics;

#[derive(Debug)]
pub enum Error {
    Kernel(parfocal_v4l2::Error),
    Discovery(parfocal_discovery::Error),
    Busy(String),
    HelperTimeout(String),
    Unsupported(String),
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn check_stock_tuning(data: &[u8]) -> Result<()> {
    match stock::Tree::parse(data)? {
        stock::Tree::Members(_) => Ok(()),
        _ => Err(Error::Unsupported("the tuning must have named members".into())),
    }
}

/// Our own settings of the image processors in the form of the manufacturer's: for live pictures, for photos
/// from raw frames of this size, and for 4K. `None` without the numbers for them.
pub fn own_tuning(tuning: &parfocal_3a::Tuning, size: (u32, u32)) -> Option<[Vec<u8>; 3]> {
    let own = stock::own::Own::of(tuning)?;
    let uhd = stock::own::live(&own, size.0, size.0.min(3840));
    Some([stock::own::live(&own, size.0, 1440), stock::own::photo(&own, size), uhd].map(encoded))
}

/// The same for photos with all pixels, of which a raw frame of this size joins four each.
pub fn own_all_pixels(tuning: &parfocal_3a::Tuning, size: (u32, u32)) -> Option<Vec<u8>> {
    stock::own::all_pixels(stock::own::Own::of(tuning)?, (2 * size.0, 2 * size.1)).map(encoded)
}

fn encoded(tree: Tree) -> Vec<u8> {
    let mut data = vec![];
    tree.encode(&mut data);
    data
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kernel(e) => e.fmt(f),
            Self::Discovery(e) => e.fmt(f),
            Self::HelperTimeout(what) => write!(f, "photo helper timed out: {what}"),
            Self::Busy(what) => write!(f, "busy: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<parfocal_v4l2::Error> for Error {
    fn from(e: parfocal_v4l2::Error) -> Self {
        Self::Kernel(e)
    }
}

impl From<stock::Refused> for Error {
    fn from(e: stock::Refused) -> Self {
        Self::Unsupported(format!("the manufacturer's tuning: {}", e.0))
    }
}

impl From<parfocal_discovery::Error> for Error {
    fn from(e: parfocal_discovery::Error) -> Self {
        Self::Discovery(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamUse {
    /// Smallest readout that covers `min_size` and nearly the full width of the view.
    Preview { min_size: (u32, u32) },
    /// Up to `max_pixels`: 32 or 64 megapixels are worse in low light than binned modes.
    Still { max_pixels: u32 },
    /// Pictures of this size from the hardware image processor, with the full view.
    Processed { size: (u32, u32) },
    /// In the size of the smallest readout that covers `size`. Needs the manufacturer's tuning.
    Photo { size: (u32, u32) },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamConfig {
    pub format: PixelFormat,
    /// None for monochrome and processed frames. Check the fourcc to distinguish them.
    pub bayer: Option<BayerOrder>,
    /// Left, top, width, height as fractions of the full sensor.
    pub view: [f32; 4],
    pub sensor: Option<SensorMode>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SensorMode {
    /// Size of the readout. A processed picture can have another one.
    pub size: (u32, u32),
    pub crop: Rect,
    /// Time to read one line. Exposure and vertical blanking count in lines.
    pub line_ns: f64,
}

/// The limits depend on the mode, and that of the exposure also on `vblank`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorState {
    pub exposure_lines: ControlInfo,
    pub analogue_gain: ControlInfo,
    pub digital_gain: Option<ControlInfo>,
    pub vblank: ControlInfo,
    pub focus: Option<ControlInfo>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameControls {
    pub exposure_lines: Option<i32>,
    pub analogue_gain: Option<i32>,
    pub digital_gain: Option<i32>,
    pub vblank: Option<i32>,
    pub focus: Option<i32>,
    /// For a sensor that merges exposures, see `set_readouts`. It takes nothing but this and `focus`.
    pub merge: Option<[u16; 20]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlTiming {
    Exact,
    /// Written at once. The sensor's delay decides which frame shows them.
    Delayed,
}

/// Drives one camera from sensor to memory.
///
/// Call order: `match_topology`, `configure_streams`, `allocate_dmabufs`,
/// `queue_request` for each buffer, `start`. After that, call `handle_frame_done`
/// whenever one of `poll_fds` is readable.
pub trait PipelineBackend: Send {
    fn match_topology(&self, graph: &MediaGraph, camera: &Camera) -> bool;

    /// Replaces an earlier configuration. After a failure nothing stays configured.
    fn configure_streams(&mut self, graph: &MediaGraph, camera: &Camera, stream: StreamUse) -> Result<StreamConfig>;

    fn allocate_dmabufs(&mut self, count: u32) -> Result<&[DmaBuf]>;

    /// Applies at once, whether or not a buffer is free. Returns what the drivers took after rounding.
    fn set_controls(&mut self, controls: &FrameControls) -> Result<FrameControls>;

    fn queue_request(&mut self, buffer: u32, controls: &FrameControls) -> Result<ControlTiming>;

    fn sensor_state(&self) -> Result<SensorState>;

    fn start(&mut self) -> Result<()>;

    /// Ask again after each `handle_frame_done`. Empty before buffers are allocated.
    fn poll_fds(&self) -> Vec<BorrowedFd<'_>>;

    /// `None` if no frame is finished yet.
    fn handle_frame_done(&mut self) -> Result<Option<Frame>>;

    /// Closes every device, so that the sensor powers down. Safe to call in any state.
    fn teardown(&mut self) -> Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IspSettings<'a> {
    /// R, Gr, Gb and B as fractions of full scale.
    pub black_level: [f32; 4],
    pub exposure_ns: f64,
    pub gain: f32,
    pub digital_gain: f32,
    pub white_balance: [f32; 3],
    /// Without a service that measures it, it is estimated from the values above.
    pub light: Option<Light>,
    /// White-balanced sensor RGB to linear sRGB.
    pub colour_matrix: [[f32; 3]; 3],
    pub lens_shading: Option<&'a LensShading>,
    pub daylight: Option<(&'a LensShading, f32)>,
    pub tones: Option<Tones>,
    pub shading_gains: Option<&'a [f32]>,
    pub crop: Rect,
    /// The part to measure instead of all that `crop` shows.
    pub meter: Option<Rect>,
    pub focus: Option<&'a FocusWindows>,
}

/// In units of the hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusWindows {
    Cells {
        /// Left, top, width and height in pixels of the readout.
        cells: [[u16; 4]; 25],
        filter: [u32; 12],
    },
    /// The one window of the SM7150, as its driver takes it.
    Block([u8; FOCUS_BLOCK]),
}

pub const FOCUS_BLOCK: usize = 280;

#[derive(Debug, Clone)]
pub struct RawStatistics {
    pub sequence: u32,
    pub data: Vec<u8>,
}

/// From the sensor's focus pixels, with four pixels of ten bits in five bytes.
#[derive(Debug, Clone)]
pub struct PhaseFrame {
    pub stride: usize,
    pub data: Vec<u8>,
}

/// A backend that can also process pictures, with [`StreamUse::Processed`] or
/// [`StreamUse::Photo`]. Call `set_isp` once before `start`.
pub trait HardwareIspBackend: PipelineBackend {
    /// In the backend's own format, before `configure_streams`.
    fn set_tuning(&mut self, data: &[u8]) -> Result<()>;

    /// Once for each frame. The hardware can still be busy with its picture.
    fn captured(&mut self) -> Option<(u32, i64)>;

    /// Takes effect with the second frame from now or later, so call this for every frame.
    fn set_isp(&mut self, settings: &IspSettings) -> Result<()>;

    fn shading_mesh(&self, _lux: f32, _temperature_k: f32) -> Option<ShadingMesh> {
        None
    }

    /// In this many buffers, beside [`StreamUse::Processed`]. Call it before `configure_streams`.
    fn keep_raw(&mut self, _buffers: u32) {}

    fn record(&mut self, _recording: bool) {}

    /// Instead of `allocate_dmabufs`. False if the image processor cannot, and nothing has changed then.
    fn write_into(&mut self, _buffers: &[DmaBuf]) -> Result<bool> {
        Ok(false)
    }

    fn raw_frames(&self) -> Option<(PixelFormat, BayerOrder, &[DmaBuf])> {
        None
    }

    /// The frame's number is that of the picture that shows the same.
    fn take_raw(&mut self) -> Result<Option<Frame>> {
        Ok(None)
    }

    fn give_raw(&mut self, _buffer: u32) -> Result<()> {
        Ok(())
    }

    /// A crop takes time to apply, and a deep zoom can show more than was asked for.
    fn locate(&mut self, sequence: u32, part: Rect) -> Result<Rect>;

    fn shown(&mut self, sequence: u32) -> Result<Rect>;

    /// Only from the part that `set_isp` asked for last.
    fn take_statistics(&mut self) -> Result<Option<FrameStats>>;

    /// In the driver's format, whatever was measured. Call it after `take_statistics`.
    fn take_raw_statistics(&mut self) -> Option<RawStatistics>;

    /// Call it before `configure_streams`. With `merge`, the sensor merges several exposures.
    fn set_readouts(&mut self, sizes: Vec<(u32, u32)>, fps: u32, phase: bool, merge: bool);

    fn take_phase(&mut self, sequence: u32) -> Result<Option<PhaseFrame>>;

    fn has_phase(&self) -> bool;
}

// The daemon picks a backend at run time, so both traits have to stay object safe.
const _: Option<&dyn HardwareIspBackend> = None;
