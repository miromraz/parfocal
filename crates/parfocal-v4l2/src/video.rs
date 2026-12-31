use crate::{
    abi, ioctl, open_rw, own_fd,
    subdev::{get_control, set_controls},
    text, ControlInfo, DmaBuf, Error, FourCc, Request, Result,
};
use std::{
    fs::File,
    os::fd::{AsFd, BorrowedFd},
    path::Path,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    pub width: u32,
    pub height: u32,
    pub fourcc: FourCc,
    pub stride: u32,
    /// Bytes per frame, including padding.
    pub size: u32,
}

#[derive(Debug)]
pub struct VideoNode {
    file: File,
    buf_type: u32,
    pub driver: String,
    pub card: String,
    pub bus_info: String,
}

impl VideoNode {
    /// Fails with `ENODEV` for nodes that do not capture frames, such as codecs.
    pub fn open(path: &Path) -> Result<Self> {
        let file = open_rw(path)?;
        let mut c = abi::v4l2_capability::default();
        // SAFETY: the request takes a v4l2_capability, which holds no pointers.
        unsafe { ioctl!(&file, IO_VIDIOC_QUERYCAP, &mut c)? };
        let caps = if c.capabilities & abi::V4L2_CAP_DEVICE_CAPS != 0 { c.device_caps } else { c.capabilities };
        let buf_type = if caps & abi::V4L2_CAP_STREAMING == 0 {
            None
        } else if caps & abi::V4L2_CAP_VIDEO_CAPTURE_MPLANE != 0 {
            Some(abi::V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE)
        } else if caps & abi::V4L2_CAP_VIDEO_CAPTURE != 0 {
            Some(abi::V4L2_BUF_TYPE_VIDEO_CAPTURE)
        } else {
            None
        };
        let Some(buf_type) = buf_type else {
            let source = std::io::Error::from_raw_os_error(libc::ENODEV);
            return Err(Error { op: format!("{}: not a streaming capture node", path.display()), source });
        };
        Ok(Self { file, buf_type, driver: text(&c.driver), card: text(&c.card), bus_info: text(&c.bus_info) })
    }

    fn mplane(&self) -> bool {
        self.buf_type == abi::V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE
    }

    pub fn formats(&self) -> Result<Vec<FourCc>> {
        let mut formats = vec![];
        loop {
            let mut f = abi::v4l2_fmtdesc { type_: self.buf_type, index: formats.len() as u32, ..Default::default() };
            // SAFETY: v4l2_fmtdesc contains no pointers.
            match unsafe { ioctl!(&self.file, IO_VIDIOC_ENUM_FMT, &mut f) } {
                Ok(()) => formats.push(FourCc(f.pixelformat)),
                Err(e) if e.errno() == Some(libc::EINVAL) => return Ok(formats),
                Err(e) => return Err(e),
            }
        }
    }

    pub fn format(&self) -> Result<PixelFormat> {
        let mut f = abi::v4l2_format { type_: self.buf_type, ..Default::default() };
        // SAFETY: the request takes a v4l2_format. Its overlay pointers are unused for capture.
        unsafe { ioctl!(&self.file, IO_VIDIOC_G_FMT, &mut f)? };
        self.decode_format(&f)
    }

    /// Returns what the driver chose, which can differ from what was asked.
    pub fn set_format(&self, width: u32, height: u32, fourcc: FourCc) -> Result<PixelFormat> {
        self.set_layout(PixelFormat { width, height, fourcc, stride: 0, size: 0 })
    }

    /// Also asks for a line length and frame size. Drivers may ignore either.
    pub fn set_layout(&self, wanted: PixelFormat) -> Result<PixelFormat> {
        let PixelFormat { width, height, fourcc, stride, size } = wanted;
        let mut f = abi::v4l2_format { type_: self.buf_type, ..Default::default() };
        if self.mplane() {
            let mut p = abi::v4l2_pix_format_mplane { width, height, pixelformat: fourcc.0, ..Default::default() };
            p.field = abi::V4L2_FIELD_NONE;
            p.num_planes = 1;
            p.plane_fmt[0].bytesperline = stride;
            p.plane_fmt[0].sizeimage = size;
            f.fmt.pix_mp = p;
        } else {
            let mut p = abi::v4l2_pix_format { width, height, pixelformat: fourcc.0, ..Default::default() };
            p.field = abi::V4L2_FIELD_NONE;
            p.bytesperline = stride;
            p.sizeimage = size;
            f.fmt.pix = p;
        }
        // SAFETY: as in `format`.
        unsafe { ioctl!(&self.file, IO_VIDIOC_S_FMT, &mut f)? };
        self.decode_format(&f)
    }

    fn decode_format(&self, f: &abi::v4l2_format) -> Result<PixelFormat> {
        // SAFETY: the buffer type selects the union member, and both are plain integers.
        unsafe {
            if self.mplane() {
                let p = f.fmt.pix_mp;
                if p.num_planes != 1 {
                    return Err(Error::invalid("video format", "only one memory plane is supported"));
                }
                let plane = p.plane_fmt[0];
                Ok(PixelFormat {
                    width: p.width,
                    height: p.height,
                    fourcc: FourCc(p.pixelformat),
                    stride: plane.bytesperline,
                    size: plane.sizeimage,
                })
            } else {
                let p = f.fmt.pix;
                Ok(PixelFormat {
                    width: p.width,
                    height: p.height,
                    fourcc: FourCc(p.pixelformat),
                    stride: p.bytesperline,
                    size: p.sizeimage,
                })
            }
        }
    }

    pub fn control(&self, id: u32) -> Result<ControlInfo> {
        get_control(&self.file, id)
    }

    /// See `Subdev::set_controls`. Webcams have their controls here instead.
    pub fn set_controls(&self, values: &[(u32, i32)], request: Option<&Request>) -> Result<Vec<i32>> {
        set_controls(&self.file, values, request)
    }

    /// The driver can return more or fewer than `count`.
    pub fn into_pool(self, count: u32) -> Result<BufferPool> {
        let mut r = abi::v4l2_requestbuffers {
            count,
            type_: self.buf_type,
            memory: abi::V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        // SAFETY: the request takes a v4l2_requestbuffers, which holds no pointers.
        unsafe { ioctl!(&self.file, IO_VIDIOC_REQBUFS, &mut r)? };
        if r.count == 0 {
            return Err(Error::invalid("VIDIOC_REQBUFS", "driver allocated no buffers"));
        }
        let mut buffers = Vec::with_capacity(r.count as usize);
        for index in 0..r.count {
            let mut e = abi::v4l2_exportbuffer { type_: self.buf_type, index, ..Default::default() };
            e.flags = (libc::O_CLOEXEC | libc::O_RDWR) as u32;
            // SAFETY: the request takes a v4l2_exportbuffer and returns a new descriptor.
            let fd = unsafe {
                ioctl!(&self.file, IO_VIDIOC_EXPBUF, &mut e)?;
                own_fd("VIDIOC_EXPBUF", e.fd)?
            };
            buffers.push(DmaBuf::from_fd(fd)?);
        }
        let requests = r.capabilities & abi::V4L2_BUF_CAP_SUPPORTS_REQUESTS != 0;
        Ok(BufferPool { node: self, buffers, streaming: false, requests })
    }

    fn buffer_ioctl(
        &self,
        op: &str,
        code: std::ffi::c_ulong,
        index: u32,
        request: Option<&Request>,
    ) -> Result<(abi::v4l2_buffer, abi::v4l2_plane)> {
        let mut plane = abi::v4l2_plane::default();
        let mut b =
            abi::v4l2_buffer { index, type_: self.buf_type, memory: abi::V4L2_MEMORY_MMAP, ..Default::default() };
        if self.mplane() {
            b.length = 1;
            b.m.planes = &mut plane;
        }
        if let Some(r) = request {
            b.flags |= abi::V4L2_BUF_FLAG_REQUEST_FD;
            b.__bindgen_anon_1.request_fd = r.raw();
        }
        // SAFETY: `planes` points to `length` planes that outlive the call.
        unsafe { crate::ioctl_raw(&self.file, op, code, &mut b)? };
        Ok((b, plane))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub index: u32,
    /// A gap means dropped frames.
    pub sequence: u32,
    /// Usually `CLOCK_MONOTONIC`. Drivers differ in whether it is the start or the end of the frame.
    pub timestamp_ns: i64,
    pub bytes_used: u32,
    pub corrupt: bool,
}

#[derive(Debug)]
pub struct BufferPool {
    node: VideoNode,
    buffers: Vec<DmaBuf>,
    streaming: bool,
    requests: bool,
}

impl BufferPool {
    pub fn buffers(&self) -> &[DmaBuf] {
        &self.buffers
    }

    pub fn node(&self) -> &VideoNode {
        &self.node
    }

    pub fn supports_requests(&self) -> bool {
        self.requests
    }

    /// With a request, nothing happens until it is queued too.
    pub fn queue(&self, index: u32, request: Option<&Request>) -> Result<()> {
        self.node.buffer_ioctl("VIDIOC_QBUF", abi::IO_VIDIOC_QBUF, index, request).map(drop)
    }

    /// `None` when no frame is ready. Poll the descriptor for `POLLIN` to wait.
    pub fn dequeue(&self) -> Result<Option<Frame>> {
        Ok(self.dequeue_timed()?.map(|(frame, _)| frame))
    }

    /// The flag is true for a start-of-exposure timestamp instead of end-of-frame.
    pub fn dequeue_timed(&self) -> Result<Option<(Frame, bool)>> {
        let (b, plane) = match self.node.buffer_ioctl("VIDIOC_DQBUF", abi::IO_VIDIOC_DQBUF, 0, None) {
            Err(e) if e.errno() == Some(libc::EAGAIN) => return Ok(None),
            r => r?,
        };
        let bytes_used = if self.node.mplane() { plane.bytesused } else { b.bytesused };
        let known = self.buffers.get(b.index as usize).is_some_and(|d| bytes_used as usize <= d.size());
        if !known {
            return Err(Error::invalid("VIDIOC_DQBUF", "frame does not fit the buffer it names"));
        }
        if self.node.mplane() && plane.data_offset != 0 {
            return Err(Error::invalid("VIDIOC_DQBUF", "image does not start at the start of the buffer"));
        }
        let start = b.flags & abi::V4L2_BUF_FLAG_TSTAMP_SRC_MASK == abi::V4L2_BUF_FLAG_TSTAMP_SRC_SOE;
        let frame = Frame {
            index: b.index,
            sequence: b.sequence,
            timestamp_ns: b.timestamp.tv_sec * 1_000_000_000 + b.timestamp.tv_usec * 1_000,
            bytes_used,
            corrupt: b.flags & abi::V4L2_BUF_FLAG_ERROR != 0,
        };
        Ok(Some((frame, start)))
    }

    pub fn start(&mut self) -> Result<()> {
        // SAFETY: the request reads one int, the buffer type.
        unsafe { ioctl!(&self.node.file, IO_VIDIOC_STREAMON, &mut self.node.buf_type)? };
        self.streaming = true;
        Ok(())
    }

    /// The driver gives back every buffer, so queue them again to restart.
    pub fn stop(&mut self) -> Result<()> {
        // SAFETY: as in `start`.
        unsafe { ioctl!(&self.node.file, IO_VIDIOC_STREAMOFF, &mut self.node.buf_type)? };
        self.streaming = false;
        Ok(())
    }
}

impl AsFd for BufferPool {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.node.file.as_fd()
    }
}

impl Drop for BufferPool {
    fn drop(&mut self) {
        if self.streaming {
            let _ = self.stop();
        }
    }
}
