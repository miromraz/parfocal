//! The interface between the daemon and the code for one kind of capture hardware.

pub mod camss;
pub mod choice;
pub mod developer;
mod helper;
mod ipe;
mod phase;
mod photo;
mod raws;
mod stock;
mod titan170;

use parfocal_3a::{FrameStats, LensShading, Light};
use parfocal_discovery::{Camera, MediaGraph};
use parfocal_v4l2::{BayerOrder, ControlInfo, DmaBuf, Frame, PixelFormat, Rect};
use std::{fmt, os::fd::BorrowedFd};

pub use ipe::WHOLE_WIDTH;
pub use stock::ShadingMesh;

#[derive(Debug)]
pub enum Error {
    Kernel(parfocal_v4l2::Error),
    Discovery(parfocal_discovery::Error),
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
    /// On both reference phones that is a 2x2-binned mode.
    Preview { min_size: (u32, u32) },
    /// The largest readout up to `max_pixels` that the whole path can carry. Sensors
    /// with four pixels per colour filter also offer 32 or 64 megapixels, which in low
    /// light are worse than their binned modes.
    Still { max_pixels: u32 },
    /// Pictures of this size from the hardware image processor, which shrinks a readout
    /// with the full view.
    Processed { size: (u32, u32) },
    /// Photos from the hardware, each made from one raw frame with all care and slower than
    /// the frames come. They have the size of the smallest readout that covers `size`. This
    /// needs the manufacturer's tuning.
    Photo { size: (u32, u32) },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamConfig {
    pub format: PixelFormat,
    /// Set for raw frames, which still need the software ISP.
    pub bayer: Option<BayerOrder>,
    /// Absent when the hardware hides its sensor.
    pub sensor: Option<SensorMode>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SensorMode {
    /// Size of the readout. A processed picture can have another one.
    pub size: (u32, u32),
    /// The part of the pixel array that the image shows.
    pub crop: Rect,
    /// Time to read one line. Exposure and vertical blanking count in lines.
    pub line_ns: f64,
}

/// Current sensor and lens settings with their limits. The limits depend on the mode,
/// and that of the exposure also on `vblank`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorState {
    pub exposure_lines: ControlInfo,
    pub analogue_gain: ControlInfo,
    pub digital_gain: Option<ControlInfo>,
    pub vblank: ControlInfo,
    /// `None` means fixed focus.
    pub focus: Option<ControlInfo>,
}

/// Sensor and lens settings for one frame, in the driver's own units.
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
/// whenever one of `poll_fds` is readable.
pub trait PipelineBackend: Send {
    /// Whether this backend can drive `camera`. It only looks at the graph.
    fn match_topology(&self, graph: &MediaGraph, camera: &Camera) -> bool;

    /// Set links and formats, replacing an earlier configuration. After a failure
    /// nothing stays configured.
    fn configure_streams(&mut self, graph: &MediaGraph, camera: &Camera, stream: StreamUse) -> Result<StreamConfig>;

    /// The driver can return a different number of buffers.
    fn allocate_dmabufs(&mut self, count: u32) -> Result<&[DmaBuf]>;

    /// Write settings at once, whether or not a buffer is free. The sensor's delay decides
    /// which frame shows them. Returns what the drivers took. They round to their steps.
    fn set_controls(&mut self, controls: &FrameControls) -> Result<FrameControls>;

    /// Hand a buffer to the hardware, with settings for the frame it will hold.
    fn queue_request(&mut self, buffer: u32, controls: &FrameControls) -> Result<ControlTiming>;

    fn sensor_state(&self) -> Result<SensorState>;

    fn start(&mut self) -> Result<()>;

    /// One of these is readable when there is something to do for `handle_frame_done`. Ask
    /// again after each call of it. Empty before buffers are allocated.
    fn poll_fds(&self) -> Vec<BorrowedFd<'_>>;

    /// Move frames along and take a finished one, or `None` if there is none yet.
    fn handle_frame_done(&mut self) -> Result<Option<Frame>>;

    /// Stop, free the buffers and close every device, so that the sensor powers down.
    /// Safe to call in any state.
    fn teardown(&mut self) -> Result<()>;
}

/// What a hardware image processor does to the readout. Rectangles are in its pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IspSettings<'a> {
    /// R, Gr, Gb and B as fractions of full scale.
    pub black_level: [f32; 4],
    /// Exposure time and gain of the sensor.
    pub exposure_ns: f64,
    pub gain: f32,
    pub digital_gain: f32,
    pub white_balance: [f32; 3],
    /// The light, if a service measured it. Otherwise it is estimated from the values above.
    pub light: Option<Light>,
    /// White-balanced sensor RGB to linear sRGB.
    pub colour_matrix: [[f32; 3]; 3],
    pub lens_shading: Option<&'a LensShading>,
    /// Gains to use instead of those from [`HardwareIspBackend::shading_mesh`].
    pub shading_gains: Option<&'a [f32]>,
    /// The part to show, with the shape of the picture.
    pub crop: Rect,
    /// The part to measure instead of all that `crop` shows.
    pub meter: Option<Rect>,
    /// Where to measure contrast if not in the middle or in `meter`.
    pub focus: Option<&'a FocusWindows>,
}

/// Windows for measuring contrast, in units of the hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusWindows {
    Cells {
        /// Left, top, width and height in pixels of the readout.
        cells: [[u16; 4]; 25],
        /// Registers of the filters.
        filter: [u32; 12],
    },
    /// The one window of the SM7150, as its driver takes it.
    Block([u8; FOCUS_BLOCK]),
}

/// Bytes of the SM7150's block of settings for the focus.
pub const FOCUS_BLOCK: usize = 280;

/// Measurements as the driver wrote them.
#[derive(Debug, Clone)]
pub struct RawStatistics {
    pub sequence: u32,
    pub data: Vec<u8>,
}

/// An image from the sensor's focus pixels, with four pixels of ten bits in five bytes.
#[derive(Debug, Clone)]
pub struct PhaseFrame {
    /// Bytes from one line to the next.
    pub stride: usize,
    pub data: Vec<u8>,
}

/// A backend that can also process pictures, after `configure_streams` with
/// [`StreamUse::Processed`] or [`StreamUse::Photo`]. Call `set_isp` once before `start`.
pub trait HardwareIspBackend: PipelineBackend {
    /// Give the hardware the manufacturer's own tuning, in a format that only this backend
    /// knows. It then decides about noise, sharpness, colours and tones. Without it, the
    /// hardware does what [`IspSettings`] says. Call it before `configure_streams`.
    fn set_tuning(&mut self, data: &[u8]) -> Result<()>;

    /// The number of the newest frame from the sensor and when that started, once for each. The
    /// hardware can still be busy with its picture, and the time to change settings has
    /// already come.
    fn captured(&mut self) -> Option<(u32, i64)>;

    /// Change the settings. They take effect with the second frame from now, or later when
    /// the driver is busy. So call this for every frame, also without a change.
    fn set_isp(&mut self, settings: &IspSettings) -> Result<()>;

    /// The lens shading in the manufacturer's tuning for a light index and a colour temperature.
    fn shading_mesh(&self, _lux: f32, _temperature_k: f32) -> Option<ShadingMesh> {
        None
    }

    /// Also deliver the sensor's raw frames while [`StreamUse::Processed`] runs, in this many
    /// buffers. 0 is the default and means none. Call it before `configure_streams`.
    fn keep_raw(&mut self, _buffers: u32) {}

    /// Whether the pictures are for a recording. Call it before `configure_streams`.
    fn record(&mut self, _recording: bool) {}

    /// Format and buffers of these raw frames. `None` if the hardware cannot deliver them.
    fn raw_frames(&self) -> Option<(PixelFormat, BayerOrder, &[DmaBuf])> {
        None
    }

    /// The next raw frame. Its number is that of the picture that shows the same. Take them
    /// whenever one of `poll_fds` is readable, and give them back soon.
    fn take_raw(&mut self) -> Result<Option<Frame>> {
        Ok(None)
    }

    fn give_raw(&mut self, _buffer: u32) -> Result<()> {
        Ok(())
    }

    /// Where the picture of a frame shows `part` of the readout. A crop takes time to
    /// apply, and hardware that cannot enlarge delivers more than a deep zoom needs.
    fn locate(&mut self, sequence: u32, part: Rect) -> Result<Rect>;

    /// The part of the readout that fills the picture of a frame.
    fn shown(&mut self, sequence: u32) -> Result<Rect>;

    /// Measurements of a finished frame, only from the part that `set_isp` asked for last.
    fn take_statistics(&mut self) -> Result<Option<FrameStats>>;

    /// The same for programs that know the driver's format. Call it after `take_statistics`. It
    /// leaves nothing out, whatever was measured.
    fn take_raw_statistics(&mut self) -> Option<RawStatistics>;

    /// Make processed pictures only from readouts of these sizes, if the sensor has one of them,
    /// and capture phase images beside them if it can. `fps` is the frame rate that the stream
    /// will get. With `merge`, the sensor merges several exposures to one picture. Call it before
    /// `configure_streams`.
    fn set_readouts(&mut self, sizes: Vec<(u32, u32)>, fps: u32, phase: bool, merge: bool);

    /// The phase image of this frame. It can come later than the statistics.
    fn take_phase(&mut self, sequence: u32) -> Result<Option<PhaseFrame>>;

    /// Whether there are phase images in this stream.
    fn has_phase(&self) -> bool;
}

// The daemon picks a backend at run time, so both traits have to stay object safe.
const _: Option<&dyn HardwareIspBackend> = None;
