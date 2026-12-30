//! Finds cameras: reads the media graph, ties each entity to its device tree
//! node, and picks a backend and module profile for it.

mod graph;
mod monitor;
mod profile;
mod sysfs;

pub use graph::{Bridge, Camera, Entity, MediaGraph};
pub use monitor::Monitor;
pub use profile::{
    BackendKind, BridgeRule, ControlService, FocusSocket, ModuleRule, ModuleSelector, Platform, Profiles,
    ResolvedCamera, SoftIspMode, Tier, TuningFile,
};
pub use sysfs::{Device, Facing, I2cAddress, OfNode, Roots};

use std::{fmt, io, path::PathBuf};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// An ioctl on a media or V4L2 node failed.
    Kernel(parfocal_v4l2::Error),
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// A profile file has invalid content.
    Profile {
        path: PathBuf,
        reason: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kernel(e) => e.fmt(f),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Profile { path, reason } => write!(f, "{}: {reason}", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Kernel(e) => Some(e),
            Self::Io { source, .. } => Some(source),
            Self::Profile { .. } => None,
        }
    }
}

impl From<parfocal_v4l2::Error> for Error {
    fn from(e: parfocal_v4l2::Error) -> Self {
        Self::Kernel(e)
    }
}
