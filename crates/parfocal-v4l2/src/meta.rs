use crate::{abi, ioctl, open_rw, Error, FourCc, Result};
use std::{fs::File, os::fd::AsRawFd, path::Path, ptr::NonNull, slice};

/// The settings or statistics queue of an image processor. Its small buffers are mapped
/// for the CPU, and everything in them is copied.
#[derive(Debug)]
pub struct MetaQueue {
    file: File,
    buf_type: u32,
    buffers: Vec<Buffer>,
    /// Buffers that the driver does not have.
    free: Vec<u32>,
    streaming: bool,
}

#[derive(Debug)]
struct Buffer {
    address: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping belongs to this value alone and is not tied to a thread.
unsafe impl Send for Buffer {}

impl MetaQueue {
    /// A queue of settings that the program writes.
    pub fn settings(path: &Path, format: FourCc, count: u32) -> Result<Self> {
        Self::open(path, abi::V4L2_BUF_TYPE_META_OUTPUT, format, count)
    }

    /// A queue of measurements that the driver writes.
    pub fn statistics(path: &Path, format: FourCc, count: u32) -> Result<Self> {
        Self::open(path, abi::V4L2_BUF_TYPE_META_CAPTURE, format, count)
    }

    fn open(path: &Path, buf_type: u32, format: FourCc, count: u32) -> Result<Self> {
        let file = open_rw(path)?;
        let mut f = abi::v4l2_format { type_: buf_type, ..Default::default() };
        // SAFETY: the request takes a v4l2_format, and the buffer type selects plain integers.
        let found = unsafe {
            ioctl!(&file, IO_VIDIOC_G_FMT, &mut f)?;
            FourCc(f.fmt.meta.dataformat)
        };
        if found != format {
            return Err(Error::invalid("metadata format", format!("{found} instead of {format}")));
        }
        let mut r =
            abi::v4l2_requestbuffers { count, type_: buf_type, memory: abi::V4L2_MEMORY_MMAP, ..Default::default() };
        // SAFETY: the request takes a v4l2_requestbuffers, which holds no pointers.
        unsafe { ioctl!(&file, IO_VIDIOC_REQBUFS, &mut r)? };
        let mut queue = Self { file, buf_type, buffers: vec![], free: (0..r.count).collect(), streaming: false };
        for index in 0..r.count {
            let mut b = queue.buffer(index);
            // SAFETY: the request takes a v4l2_buffer without planes. The driver fills in
            // the offset to map. The mapping is new, and only `Buffer` unmaps it.
            let address = unsafe {
                ioctl!(&queue.file, IO_VIDIOC_QUERYBUF, &mut b)?;
                let access = libc::PROT_READ | libc::PROT_WRITE;
                let (fd, offset) = (queue.file.as_raw_fd(), b.m.offset.into());
                libc::mmap(std::ptr::null_mut(), b.length as usize, access, libc::MAP_SHARED, fd, offset)
            };
            if address == libc::MAP_FAILED {
                return Err(Error { op: "map metadata".into(), source: std::io::Error::last_os_error() });
            }
            let address = NonNull::new(address.cast()).ok_or_else(|| Error::invalid("map metadata", "null"))?;
            queue.buffers.push(Buffer { address, len: b.length as usize });
        }
        if queue.buffers.is_empty() {
            return Err(Error::invalid("VIDIOC_REQBUFS", "driver allocated no buffers"));
        }
        Ok(queue)
    }

    fn buffer(&self, index: u32) -> abi::v4l2_buffer {
        abi::v4l2_buffer { index, type_: self.buf_type, memory: abi::V4L2_MEMORY_MMAP, ..Default::default() }
    }

    /// Hand settings to the driver. `false` means that it still has every buffer.
    pub fn send(&mut self, data: &[u8]) -> Result<bool> {
        let Some(&index) = self.free.last() else { return Ok(false) };
        let buffer = &self.buffers[index as usize];
        if data.len() > buffer.len {
            return Err(Error::invalid("metadata", format!("{} bytes do not fit into {}", data.len(), buffer.len)));
        }
        // SAFETY: the driver does not have this buffer, and the length was checked.
        unsafe { buffer.address.as_ptr().copy_from_nonoverlapping(data.as_ptr(), data.len()) };
        let mut b = abi::v4l2_buffer { bytesused: data.len() as u32, ..self.buffer(index) };
        // SAFETY: the request takes a v4l2_buffer without planes.
        unsafe { ioctl!(&self.file, IO_VIDIOC_QBUF, &mut b)? };
        self.free.pop();
        Ok(true)
    }

    /// Hand every free buffer to the driver, to be filled.
    pub fn offer(&mut self) -> Result<()> {
        while let Some(&index) = self.free.last() {
            // SAFETY: the request takes a v4l2_buffer without planes.
            unsafe { ioctl!(&self.file, IO_VIDIOC_QBUF, &mut self.buffer(index))? };
            self.free.pop();
        }
        Ok(())
    }

    /// Take back a buffer. `read` gets its frame number and content, which is empty when
    /// the driver marks it as damaged. For settings, it is the first frame that used them.
    /// `None` means that no buffer is ready, or that the queue was not started.
    pub fn receive<T>(&mut self, read: impl FnOnce(u32, &[u8]) -> T) -> Result<Option<T>> {
        if !self.streaming {
            return Ok(None);
        }
        let mut b = self.buffer(0);
        // SAFETY: the request takes a v4l2_buffer without planes.
        match unsafe { ioctl!(&self.file, IO_VIDIOC_DQBUF, &mut b) } {
            Err(e) if e.errno() == Some(libc::EAGAIN) => return Ok(None),
            r => r?,
        }
        let used = if b.flags & abi::V4L2_BUF_FLAG_ERROR != 0 { 0 } else { b.bytesused as usize };
        let Some(buffer) = self.buffers.get(b.index as usize).filter(|buffer| used <= buffer.len) else {
            return Err(Error::invalid("VIDIOC_DQBUF", "metadata does not fit the buffer it names"));
        };
        // SAFETY: the driver gave the buffer back, and the length was checked. `self` stays
        // borrowed, so nothing hands it out again before `read` returns.
        let result = read(b.sequence, unsafe { slice::from_raw_parts(buffer.address.as_ptr(), used) });
        self.free.push(b.index);
        Ok(Some(result))
    }

    pub fn start(&mut self) -> Result<()> {
        // SAFETY: the request reads one int, the buffer type.
        unsafe { ioctl!(&self.file, IO_VIDIOC_STREAMON, &mut self.buf_type)? };
        self.streaming = true;
        Ok(())
    }

    /// The driver gives back every buffer.
    pub fn stop(&mut self) -> Result<()> {
        // SAFETY: as in `start`.
        unsafe { ioctl!(&self.file, IO_VIDIOC_STREAMOFF, &mut self.buf_type)? };
        self.streaming = false;
        self.free = (0..self.buffers.len() as u32).collect();
        Ok(())
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly what `open` mapped.
        unsafe { libc::munmap(self.address.as_ptr().cast(), self.len) };
    }
}
