//! Safe wrappers for the Media Controller and V4L2 ioctls. `regen-abi.sh` generates `abi`.

#[cfg(not(all(target_os = "linux", target_pointer_width = "64", target_endian = "little")))]
compile_error!("parfocal-v4l2 needs little-endian 64-bit Linux; regenerate abi.rs to add a target");

#[allow(non_upper_case_globals, non_snake_case, non_camel_case_types, dead_code)]
#[allow(clippy::all)]
mod abi;
mod dmabuf;
mod format;
mod m2m;
mod media;
mod meta;
mod subdev;
mod video;

pub use dmabuf::{DmaBuf, Mapping};
pub use format::{BayerOrder, FourCc, MbusFormat, Packing, RawFormat, Rect};
pub use m2m::{Converter, Planes};
pub use media::{function, DeviceInfo, Entity, Link, MediaDevice, MediaTopology, Pad, PadId, RawTopology, Request};
pub use meta::MetaQueue;
pub use subdev::{control, selection, ControlInfo, Subdev, Which};
pub use video::{BufferPool, Frame, PixelFormat, VideoNode};

use std::{
    ffi::c_char,
    fmt,
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
};

pub type Result<T> = std::result::Result<T, Error>;

/// A failed system call or an answer from the kernel that breaks its own ABI.
#[derive(Debug)]
pub struct Error {
    pub op: String,
    pub source: io::Error,
}

impl Error {
    /// `None` when the check failed in user space.
    pub fn errno(&self) -> Option<i32> {
        self.source.raw_os_error()
    }

    pub(crate) fn invalid(op: &str, why: impl fmt::Display) -> Self {
        Self { op: op.into(), source: io::Error::new(io::ErrorKind::InvalidData, why.to_string()) }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.op, self.source)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        io::Error::new(e.source.kind(), e)
    }
}

/// Retries when a signal interrupts the call.
///
/// # Safety
/// `arg` must point to the type `request` was defined with, and any pointer
/// inside it must be valid for the length given next to it.
unsafe fn ioctl_raw<T>(fd: &impl AsRawFd, op: &str, request: std::ffi::c_ulong, arg: *mut T) -> Result<()> {
    loop {
        // SAFETY: guaranteed by the caller.
        if unsafe { libc::ioctl(fd.as_raw_fd(), request as _, arg) } >= 0 {
            return Ok(());
        }
        let source = io::Error::last_os_error();
        if source.kind() != io::ErrorKind::Interrupted {
            return Err(Error { op: op.into(), source });
        }
    }
}

/// Unsafe for the reasons given at `ioctl_raw`.
macro_rules! ioctl {
    ($fd:expr, $request:ident, $arg:expr) => {
        $crate::ioctl_raw($fd, stringify!($request).trim_start_matches("IO_"), $crate::abi::$request, $arg)
    };
}
pub(crate) use ioctl;

/// # Safety
/// `fd` must be a new descriptor that nothing else owns.
unsafe fn own_fd(op: &str, fd: i32) -> Result<OwnedFd> {
    if fd < 0 {
        return Err(Error::invalid(op, "kernel returned a negative descriptor"));
    }
    // SAFETY: guaranteed by the caller.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_rw(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|source| Error { op: format!("open {}", path.display()), source })
}

/// The headers use both `char` and `__u8` for these.
fn text<T: Copy + Into<i32>>(raw: &[T]) -> String {
    let bytes: Vec<u8> = raw.iter().map(|&c| c.into() as u8).take_while(|&b| b != 0).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

const _: () = assert!(size_of::<c_char>() == 1);
