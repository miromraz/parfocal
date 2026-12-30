//! Bridge DMA-BUF reservation fences and Vulkan binary semaphores.

use crate::buffer::Buffer;
use crate::gpu::{vk_err, Gpu, SYNC};
use ash::vk;
use parfocal_v4l2::DmaBuf;
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::thread::{self, JoinHandle};

#[repr(C)]
struct SyncFile {
    flags: u32,
    fd: i32,
}

// linux/dma-buf.h, struct dma_buf_{export,import}_sync_file.
const EXPORT: libc::Ioctl = libc::_IOWR::<SyncFile>(b'b' as u32, 2);
const IMPORT: libc::Ioctl = libc::_IOW::<SyncFile>(b'b' as u32, 3);
const READ: u32 = 1;
const WRITE: u32 = 2;

fn sync_file(buf: &DmaBuf, request: libc::Ioctl, arg: &mut SyncFile) -> Result<bool> {
    loop {
        // SAFETY: both requests use the same two-field layout and borrow the fd.
        if unsafe { libc::ioctl(buf.as_fd().as_raw_fd(), request, &mut *arg) } == 0 {
            return Ok(true);
        }
        let e = Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ENOTTY) => return Ok(false),
            _ => return Err(e),
        }
    }
}

fn ready(fd: BorrowedFd<'_>, events: i16) -> Result<bool> {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 };
    // SAFETY: one live pollfd for one open descriptor.
    if unsafe { libc::poll(&mut p, 1, 0) } < 0 {
        return Err(Error::last_os_error());
    }
    if p.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
        return Err(Error::other("DMA-BUF fence error"));
    }
    Ok(p.revents & events != 0)
}

pub struct Sync {
    dev: ash::Device,
    pub waits: Vec<vk::Semaphore>,
    pub signals: Vec<vk::Semaphore>,
    pub fd: Option<OwnedFd>,
    waiter: Option<JoinHandle<()>>,
}

impl Sync {
    pub fn acquire(gpu: &Gpu, buffers: [&Buffer; 2]) -> Result<Self> {
        let d = &gpu.dev;
        let mut sync = Self { dev: d.clone(), waits: Vec::new(), signals: Vec::new(), fd: None, waiter: None };
        for (buffer, flags) in buffers.into_iter().zip([READ, WRITE]) {
            let Some(dma) = &buffer.dma else { continue };
            let mut arg = SyncFile { flags, fd: -1 };
            if let Some(ext) = &gpu.sync_fd {
                if sync_file(dma, EXPORT, &mut arg)? {
                    // SAFETY: EXPORT returned a new sync_file owned by this process.
                    let fd = unsafe { OwnedFd::from_raw_fd(arg.fd) };
                    // SAFETY: binary semaphore for a temporary sync_file payload.
                    let sem =
                        unsafe { d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }.map_err(vk_err)?;
                    sync.waits.push(sem);
                    let info = vk::ImportSemaphoreFdInfoKHR::default()
                        .semaphore(sem)
                        .flags(vk::SemaphoreImportFlags::TEMPORARY)
                        .handle_type(SYNC)
                        .fd(fd.as_raw_fd());
                    // SAFETY: fd is an open sync_file, consumed on success only.
                    unsafe { ext.import_semaphore_fd(&info) }.map_err(vk_err)?;
                    let _ = fd.into_raw_fd();
                    continue;
                }
            }
            // Older kernels and drivers: do not block the camera loop on a reader.
            let events = if flags == WRITE { libc::POLLOUT } else { libc::POLLIN };
            if !ready(dma.as_fd(), events)? {
                return Err(Error::new(ErrorKind::WouldBlock, "DMA-BUF still busy"));
            }
        }
        if gpu.sync_fd.is_some() {
            let mut export = vk::ExportSemaphoreCreateInfo::default().handle_types(SYNC);
            let info = vk::SemaphoreCreateInfo::default().push_next(&mut export);
            // SAFETY: device creation checked SYNC_FD export capability.
            sync.signals.push(unsafe { d.create_semaphore(&info, None) }.map_err(vk_err)?);
        }
        Ok(sync)
    }

    pub fn publish(&mut self, gpu: &Gpu, buffers: [&Buffer; 2], fence: vk::Fence) -> Result<()> {
        if let Some(ext) = &gpu.sync_fd {
            let info = vk::SemaphoreGetFdInfoKHR::default().semaphore(self.signals[0]).handle_type(SYNC);
            // SAFETY: the submission that signals this semaphore is already queued.
            let fd = unsafe { ext.get_semaphore_fd(&info) }.map_err(vk_err)?;
            if fd >= 0 {
                // SAFETY: a non-negative result is an owned sync_file.
                self.fd = Some(unsafe { OwnedFd::from_raw_fd(fd) });
                for (buffer, flags) in buffers.into_iter().zip([READ, WRITE]) {
                    if let Some(dma) = &buffer.dma {
                        sync_file(dma, IMPORT, &mut SyncFile { flags, fd })?;
                    }
                }
                return Ok(());
            }
            // A driver may export -1 for a semaphore that has already signalled.
        }
        // SAFETY: eventfd returns a new file descriptor or -1 on failure.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: fd was just created and checked.
        let event = unsafe { OwnedFd::from_raw_fd(fd) };
        let writer = event.try_clone()?;
        let d = gpu.dev.clone();
        self.waiter = Some(thread::Builder::new().name("parfocal-fence".into()).spawn(move || {
            // SAFETY: the slot keeps fence and device alive until this thread joins.
            // Wake the poller even on device loss. finish() returns the Vulkan error.
            unsafe {
                let _ = d.wait_for_fences(&[fence], true, u64::MAX);
                libc::eventfd_write(writer.as_raw_fd(), 1);
            }
        })?);
        self.fd = Some(event);
        Ok(())
    }

    pub fn waiting(&self) -> bool {
        self.waiter.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for Sync {
    fn drop(&mut self) {
        if let Some(t) = self.waiter.take() {
            let _ = t.join();
        }
        // SAFETY: no pending submission uses these semaphores after the slot fence.
        for sem in self.waits.iter().chain(&self.signals) {
            unsafe { self.dev.destroy_semaphore(*sem, None) };
        }
    }
}
