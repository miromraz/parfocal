//! Camera ownership and publication on the daemon's poll thread.

mod daemon;
#[cfg(feature = "dbus")]
pub mod dbus;
mod face_service;
pub mod flash;
mod focus_service;
mod photos;
mod pw;
mod service;
mod session;
mod shading_service;
mod stream;
mod worker;
mod zoom;
pub use worker::{wait, Worker};

pub use daemon::{CameraStream, Daemon};
pub use flash::Flash;
pub use photos::{FrameReply, Order, Photo, RawFrame, RawFrames, RawReply, Reply};
pub use pw::PipeWireFrontend;
pub use service::{ExposureService, Held, PhotoExposure, Wishes, PHOTOS};
pub use stream::{largest, now_ns, output_modes, Finished, Picture, SharedDevice, SoftIspCamera, Status, StockTuning};

use parfocal_discovery::Facing;
use parfocal_v4l2::{DmaBuf, PixelFormat};
use std::{io, path::PathBuf, time::Duration};

/// An app that takes a picture ends its stream and starts another. After a longer time off,
/// it is another app.
const SAME_APP: Duration = Duration::from_secs(2);

/// The rate is frames per second as a fraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub format: PixelFormat,
    pub fps: (u32, u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDescription {
    pub id: String,
    pub name: String,
    pub facing: Option<Facing>,
    /// How the sensor is mounted, in degrees from the device tree.
    pub rotation: Option<u32>,
    pub modes: Vec<Mode>,
    pub area: (u32, u32),
    pub autofocus: bool,
    pub max_gain: u32,
    /// The exporter permits coherent CPU reads through mmap without an explicit sync.
    pub mappable: bool,
    pub flash: Option<PathBuf>,
    pub hdr_video: bool,
    /// Device numbers of the video nodes behind it. WirePlumber's own monitors leave these alone.
    pub nodes: Vec<u64>,
}

impl CameraDescription {
    /// PipeWire's `priority.session`: an app that does not choose gets the camera with the most pixels.
    pub fn priority(&self) -> String {
        let megapixels = u64::from(self.area.0) * u64::from(self.area.1) / 1_000_000;
        (700 + megapixels.min(300)).to_string()
    }
}

/// Left, top, width and height, where the whole picture is 1 by 1.
pub type Part = [f64; 4];

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Controls {
    /// Digital zoom. Its middle is shown if the output has another shape.
    pub crop: Option<Part>,
    pub window: Option<Part>,
    /// Where to measure the light, if not in `window`. Only a control service can tell them apart.
    pub light: Option<Part>,
    pub exposure_us: Option<u32>,
    pub gain: Option<f32>,
    pub exposure_compensation: f32,
    pub lock_time: bool,
    pub lock_gain: bool,
    pub focus_once: bool,
}

/// PipeWire needs the count before the callback of a Start returns.
#[derive(Default)]
pub struct BufferOffer {
    buffers: Vec<DmaBuf>,
    mapped: bool,
}

impl BufferOffer {
    pub fn share_buffers(&mut self, buffers: &[DmaBuf]) -> io::Result<()> {
        self.buffers = buffers.iter().map(DmaBuf::try_clone).collect::<Result<_, _>>().map_err(io::Error::other)?;
        Ok(())
    }
}

pub enum FrontendEvent<'a> {
    Start {
        camera: &'a str,
        mode: Mode,
        buffers: &'a mut BufferOffer,
    },
    Stop {
        camera: &'a str,
    },
    Released {
        camera: &'a str,
        buffer: u32,
    },
    /// Also comes while the camera is off, for its next start.
    Control {
        camera: &'a str,
        controls: Controls,
        focus: bool,
    },
}

pub trait Frontend {
    fn add_camera(&mut self, camera: CameraDescription) -> io::Result<()>;
    fn remove_camera(&mut self, id: &str) -> io::Result<()>;
    fn end_stream(&mut self, id: &str) -> io::Result<()>;
    /// Timestamp is in CLOCK_MONOTONIC nanoseconds.
    fn publish(&mut self, id: &str, buffer: u32, sequence: u32, timestamp_ns: i64) -> io::Result<()>;
}
