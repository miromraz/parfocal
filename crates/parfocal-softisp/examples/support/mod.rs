//! File and synthetic fixtures only. A real camera writes the raw DMA-BUF itself.
use parfocal_v4l2::DmaBuf;
use std::io::{Error, Result};
use std::os::fd::{AsFd, AsRawFd};

pub fn write_dma(buf: &DmaBuf, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.len() > buf.size() {
        return Err(Error::other("invalid fixture size"));
    }
    let fd = buf.as_fd().as_raw_fd();
    let sync = |mut flags: u64| loop {
        // SAFETY: DMA_BUF_IOCTL_SYNC takes a pointer to one u64 of flags.
        if unsafe { libc::ioctl(fd, libc::_IOW::<u64>(b'b' as u32, 0), &mut flags) } == 0 {
            return Ok(());
        }
        let e = Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    };
    // SAFETY: the exclusively owned fixture is idle. Map only its checked size
    // and bracket the CPU write with DMA_BUF_SYNC_START/END | WRITE.
    unsafe {
        let p = libc::mmap(std::ptr::null_mut(), bytes.len(), libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
        if p == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }
        let result = sync(2).and_then(|_| {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast(), bytes.len());
            sync(2 | 4)
        });
        libc::munmap(p, bytes.len());
        result
    }
}
