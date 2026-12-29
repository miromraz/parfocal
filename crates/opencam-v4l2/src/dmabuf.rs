use crate::{Error, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

/// An owned DMA-BUF. Dropping it releases this reference to the memory.
#[derive(Debug)]
pub struct DmaBuf {
    fd: OwnedFd,
    len: usize,
}

impl DmaBuf {
    /// Adopt a descriptor, for example one a PipeWire consumer allocated.
    /// The size comes from the exporter. Descriptors that cannot report one are refused.
    pub fn from_fd(fd: OwnedFd) -> Result<Self> {
        // SAFETY: lseek takes no pointers and `fd` is open.
        let len = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
        match usize::try_from(len) {
            Ok(len) if len > 0 => Ok(Self { fd, len }),
            Ok(_) => Err(Error::invalid("DMA-BUF", "descriptor has no size")),
            Err(_) => Err(Error { op: "DMA-BUF size".into(), source: std::io::Error::last_os_error() }),
        }
    }

    /// Allocation size in bytes. It can exceed the image size.
    pub fn size(&self) -> usize {
        self.len
    }

    /// Another reference to the same memory, to hand to a second consumer.
    pub fn try_clone(&self) -> Result<Self> {
        let fd = self.fd.try_clone().map_err(|source| Error { op: "dup DMA-BUF".into(), source })?;
        Ok(Self { fd, len: self.len })
    }
}

impl AsFd for DmaBuf {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
