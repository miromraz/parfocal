//! Camera ownership and publication on the daemon's poll thread.

mod daemon;
#[cfg(feature = "dbus")]
pub mod dbus;
mod pw;
mod stream;

pub use daemon::{CameraStream, Daemon};
pub use pw::PipeWireFrontend;
pub use stream::{output_modes, Finished, SharedDevice, SoftIspCamera, Status};

use opencam_discovery::Facing;
use opencam_v4l2::{DmaBuf, PixelFormat};
use std::io;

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
    /// The exporter permits coherent CPU reads through mmap without an explicit sync.
    pub mappable: bool,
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
}

pub trait Frontend {
    fn add_camera(&mut self, camera: CameraDescription) -> io::Result<()>;
    fn remove_camera(&mut self, id: &str) -> io::Result<()>;
    /// End the current links and offer the camera again after a capture error.
    fn end_stream(&mut self, id: &str) -> io::Result<()>;
    /// Hand off a complete frame. Timestamp is in CLOCK_MONOTONIC nanoseconds.
    fn publish(&mut self, id: &str, buffer: u32, sequence: u32, timestamp_ns: i64) -> io::Result<()>;
}
