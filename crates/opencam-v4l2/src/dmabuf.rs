use crate::{abi, ioctl, Error, Result};
use std::{
    ops::Deref,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    ptr::NonNull,
};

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

    /// Map the memory to read it with the CPU. Do this only while no device writes to it.
    pub fn map(&self) -> Result<Mapping<'_>> {
        // SAFETY: a new shared mapping of an open descriptor, within its size.
        let address = unsafe {
            libc::mmap(std::ptr::null_mut(), self.len, libc::PROT_READ, libc::MAP_SHARED, self.fd.as_raw_fd(), 0)
        };
        if address == libc::MAP_FAILED {
            return Err(Error { op: "map DMA-BUF".into(), source: std::io::Error::last_os_error() });
        }
        let address = NonNull::new(address.cast()).ok_or_else(|| Error::invalid("map DMA-BUF", "mapped at null"))?;
        let mapping = Mapping { buffer: self, address };
        self.sync(abi::DMA_BUF_SYNC_START)?;
        Ok(mapping)
    }

    /// Make CPU caches agree with the device before and after reading.
    fn sync(&self, step: u32) -> Result<()> {
        let mut arg = abi::dma_buf_sync { flags: u64::from(abi::DMA_BUF_SYNC_READ | step) };
        // SAFETY: the request takes a dma_buf_sync, which holds no pointers.
        unsafe { ioctl!(&self.fd, IO_DMA_BUF_IOCTL_SYNC, &mut arg) }
    }
}

/// Read access to a buffer's memory, as a byte slice.
#[derive(Debug)]
pub struct Mapping<'a> {
    buffer: &'a DmaBuf,
    address: NonNull<u8>,
}

impl Deref for Mapping<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: `map` created a readable mapping of exactly this size, and it lives
        // until drop. The caller keeps devices from writing to it, see `map`.
        unsafe { std::slice::from_raw_parts(self.address.as_ptr(), self.buffer.len) }
    }
}

impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        // Ending a read never writes data back, so an error here loses nothing.
        let _ = self.buffer.sync(abi::DMA_BUF_SYNC_END);
        // SAFETY: unmaps exactly what `map` mapped. No slice outlives `self`.
        unsafe { libc::munmap(self.address.as_ptr().cast(), self.buffer.len) };
    }
}

impl AsFd for DmaBuf {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
