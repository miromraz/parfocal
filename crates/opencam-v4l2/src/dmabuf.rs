use crate::{abi, ioctl, own_fd, Error, Result};
use std::{
    fs::File,
    ops::Deref,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    ptr::NonNull,
};

/// Where programs get memory that devices can share.
const HEAP: &str = "/dev/dma_heap/system";

/// An owned DMA-BUF. Dropping it releases this reference to the memory.
#[derive(Debug)]
pub struct DmaBuf {
    fd: OwnedFd,
    len: usize,
}

impl DmaBuf {
    /// New memory, filled with zeros.
    pub fn allocate(len: usize) -> Result<Self> {
        let heap = File::open(HEAP).map_err(|source| Error { op: format!("open {HEAP}"), source })?;
        let mut arg = abi::dma_heap_allocation_data {
            len: len as u64,
            fd_flags: (libc::O_CLOEXEC | libc::O_RDWR) as u32,
            ..Default::default()
        };
        // SAFETY: the request takes a dma_heap_allocation_data and returns a new descriptor.
        let fd = unsafe {
            ioctl!(&heap, IO_DMA_HEAP_IOCTL_ALLOC, &mut arg)?;
            own_fd("DMA_HEAP_IOCTL_ALLOC", arg.fd as i32)?
        };
        Self::from_fd(fd)
    }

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

    /// Map the memory to read it with the CPU.
    ///
    /// # Safety
    ///
    /// Nothing may write to the memory until the mapping is dropped. In particular, do not
    /// hand the buffer back to a driver before that. The kernel does not prevent it.
    pub unsafe fn map(&self) -> Result<Mapping<'_>> {
        Ok(Mapping {
            buffer: self,
            address: self.mapped(libc::PROT_READ, abi::DMA_BUF_SYNC_READ)?,
            access: abi::DMA_BUF_SYNC_READ,
        })
    }

    /// Fill the start of the memory.
    ///
    /// # Safety
    ///
    /// Nothing else may use the memory meanwhile, neither a device nor a mapping.
    pub unsafe fn write(&self, data: &[u8]) -> Result<()> {
        if data.len() > self.len {
            return Err(Error::invalid("write DMA-BUF", format!("{} bytes do not fit into {}", data.len(), self.len)));
        }
        let access = abi::DMA_BUF_SYNC_WRITE;
        let mapping = Mapping { buffer: self, address: self.mapped(libc::PROT_WRITE, access)?, access };
        // SAFETY: the mapping is writable and at least this long. The caller promised that
        // nothing else uses the memory, so `data` is not part of it.
        unsafe { mapping.address.as_ptr().copy_from_nonoverlapping(data.as_ptr(), data.len()) };
        Ok(())
    }

    /// Map all of it and get the CPU's caches ready. `Mapping` undoes both.
    fn mapped(&self, protection: i32, access: u32) -> Result<NonNull<u8>> {
        // SAFETY: a new shared mapping of an open descriptor, within its size.
        let address =
            unsafe { libc::mmap(std::ptr::null_mut(), self.len, protection, libc::MAP_SHARED, self.fd.as_raw_fd(), 0) };
        if address == libc::MAP_FAILED {
            return Err(Error { op: "map DMA-BUF".into(), source: std::io::Error::last_os_error() });
        }
        let address: NonNull<u8> =
            NonNull::new(address.cast()).ok_or_else(|| Error::invalid("map DMA-BUF", "mapped at null"))?;
        if let Err(e) = self.sync(access | abi::DMA_BUF_SYNC_START) {
            // SAFETY: unmaps what was just mapped and never handed out.
            unsafe { libc::munmap(address.as_ptr().cast(), self.len) };
            return Err(e);
        }
        Ok(address)
    }

    /// Make CPU caches agree with the device before and after an access.
    fn sync(&self, flags: u32) -> Result<()> {
        let mut arg = abi::dma_buf_sync { flags: flags.into() };
        loop {
            // SAFETY: the request takes a dma_buf_sync, which holds no pointers.
            match unsafe { ioctl!(&self.fd, IO_DMA_BUF_IOCTL_SYNC, &mut arg) } {
                // The kernel asks for this. `ioctl!` already repeats interrupted calls.
                Err(e) if e.errno() == Some(libc::EAGAIN) => {}
                r => return r,
            }
        }
    }
}

/// Read access to a buffer's memory, as a byte slice.
#[derive(Debug)]
pub struct Mapping<'a> {
    buffer: &'a DmaBuf,
    address: NonNull<u8>,
    /// `DMA_BUF_SYNC_READ` or `_WRITE`.
    access: u32,
}

impl Deref for Mapping<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: `map` created a readable mapping of exactly this size, and it lives
        // until drop. Whoever called `map` promised that nothing writes to it.
        unsafe { std::slice::from_raw_parts(self.address.as_ptr(), self.buffer.len) }
    }
}

impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        // It fails only for a wrong descriptor or flag, and beginning worked with both.
        let _ = self.buffer.sync(self.access | abi::DMA_BUF_SYNC_END);
        // SAFETY: unmaps exactly what `map` mapped. No slice outlives `self`.
        unsafe { libc::munmap(self.address.as_ptr().cast(), self.buffer.len) };
    }
}

impl AsFd for DmaBuf {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
