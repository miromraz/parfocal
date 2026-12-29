//! The interface between the daemon's streams and what publishes them.
//!
//! Phase 1 ships only the `opencam-ctl` tool. The daemon and its PipeWire
//! frontend follow in phase 5.

use opencam_discovery::Facing;
use opencam_v4l2::{DmaBuf, PixelFormat};

/// How a camera appears to applications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDescription {
    /// `Camera::id`, stable across reboots.
    pub id: String,
    pub name: String,
    pub facing: Option<Facing>,
    pub rotation: Option<u32>,
    pub formats: Vec<PixelFormat>,
}

/// What clients did since the last call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontendEvent {
    /// The first client asked for frames. The daemon may now open the camera.
    Start { camera: String, format: PixelFormat },
    /// The last client left. The daemon has to close the camera so it can power down.
    Stop { camera: String },
    /// Every client is done with this buffer.
    Released { camera: String, buffer: u32 },
}

/// Publishes cameras to applications, for example as PipeWire nodes.
pub trait Frontend {
    type Error: std::error::Error;

    fn add_camera(&mut self, camera: CameraDescription) -> Result<(), Self::Error>;
    fn remove_camera(&mut self, id: &str) -> Result<(), Self::Error>;
    /// Share a stream's buffers with its clients once, before the first frame.
    fn share_buffers(&mut self, id: &str, format: PixelFormat, buffers: &[DmaBuf]) -> Result<(), Self::Error>;
    /// Announce a finished frame. The buffer is in use until its `Released` event.
    fn publish(&mut self, id: &str, buffer: u32, sequence: u32, timestamp_ns: i64) -> Result<(), Self::Error>;
    fn next_event(&mut self) -> Result<Option<FrontendEvent>, Self::Error>;
}
