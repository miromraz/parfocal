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
/// it is another app, and that one must not get the zoom of the last.
const SAME_APP: Duration = Duration::from_secs(2);

/// A discrete output mode. The rate is frames per second as a fraction.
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
    /// The largest raw image in pixels, as the coordinates in which apps choose a part of it.
    pub area: (u32, u32),
    pub autofocus: bool,
    /// Highest gain of the sensor itself, rounded down.
    pub max_gain: u32,
    /// The exporter permits coherent CPU reads through mmap without an explicit sync.
    pub mappable: bool,
    /// The LED for photos that this camera takes, a directory in sysfs.
    pub flash: Option<PathBuf>,
    /// The sensor can merge several exposures for recordings.
    pub hdr_video: bool,
}

impl CameraDescription {
    /// PipeWire's `priority.session`. An app that does not choose gets the camera with the most
    /// pixels, on phones the main one and not a depth sensor.
    pub fn priority(&self) -> String {
        let megapixels = u64::from(self.area.0) * u64::from(self.area.1) / 1_000_000;
        (700 + megapixels.min(300)).to_string()
    }
}

/// Left, top, width and height of a part of the picture, where the whole is 1 by 1.
pub type Part = [f64; 4];

/// What an app chose for a camera through PipeWire. By default everything is automatic.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Controls {
    /// Digital zoom. Its middle is shown if the output has another shape.
    pub crop: Option<Part>,
    /// Where to focus and to measure the brightness.
    pub window: Option<Part>,
    pub exposure_us: Option<u32>,
    pub gain: Option<f32>,
    pub exposure_compensation: f32,
    /// Keep the time or the gain. With neither, both are automatic.
    pub lock_time: bool,
    pub lock_gain: bool,
    /// Search the focus on request only.
    pub focus_once: bool,
}

/// Reply to a Start during negotiation. PipeWire needs the count before the callback returns.
#[derive(Default)]
pub struct BufferOffer(Vec<DmaBuf>);

impl BufferOffer {
    pub fn share_buffers(&mut self, buffers: &[DmaBuf]) -> io::Result<()> {
        self.0 = buffers.iter().map(DmaBuf::try_clone).collect::<Result<_, _>>().map_err(io::Error::other)?;
        Ok(())
    }
}

pub enum FrontendEvent<'a> {
    Start {
        camera: &'a str,
        mode: Mode,
        buffers: &'a mut BufferOffer,
    },
    /// Discard this pool, including any outstanding frames. Restart with fresh memory.
    Stop {
        camera: &'a str,
    },
    /// Safe to write this slot again.
    Released {
        camera: &'a str,
        buffer: u32,
    },
    /// Also comes while the camera is off, for its next start.
    Control {
        camera: &'a str,
        controls: Controls,
        /// Search the focus now.
        focus: bool,
    },
}

pub trait Frontend {
    fn add_camera(&mut self, camera: CameraDescription) -> io::Result<()>;
    fn remove_camera(&mut self, id: &str) -> io::Result<()>;
    /// End the current links and offer the camera again after a capture error.
    fn end_stream(&mut self, id: &str) -> io::Result<()>;
    /// Hand off a complete frame. Timestamp is in CLOCK_MONOTONIC nanoseconds.
    fn publish(&mut self, id: &str, buffer: u32, sequence: u32, timestamp_ns: i64) -> io::Result<()>;
}
