use crate::{abi, ioctl, open_rw, subdev::control_error, DmaBuf, Error, FourCc, PixelFormat, Result};
use std::{
    fs::File,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    path::Path,
};

/// A memory-to-memory device, one job at a time.
#[derive(Debug)]
pub struct Converter {
    file: File,
    planes: [usize; 2],
    /// Buffer types of both. Some drivers only know pictures in one plane.
    sides: [u32; 2],
    busy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planes {
    pub width: u32,
    pub height: u32,
    pub fourcc: FourCc,
    pub stride: u32,
    pub sizes: Vec<u32>,
}

const SIDES: [u32; 2] = [abi::V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, abi::V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE];
const ONE_PLANE: [u32; 2] = [abi::V4L2_BUF_TYPE_VIDEO_OUTPUT, abi::V4L2_BUF_TYPE_VIDEO_CAPTURE];

impl Converter {
    /// `None` keeps the driver's format. So do `FourCc(0)` and a stride of 0. Returns both formats.
    pub fn open(path: &Path, input: Option<PixelFormat>, output: Option<PixelFormat>) -> Result<(Self, [Planes; 2])> {
        let file = open_rw(path)?;
        let mut caps = abi::v4l2_capability::default();
        // SAFETY: the request takes a v4l2_capability, which holds no pointers.
        unsafe { ioctl!(&file, IO_VIDIOC_QUERYCAP, &mut caps)? };
        let single = caps.device_caps & abi::V4L2_CAP_VIDEO_M2M != 0;
        let sides = if single { ONE_PLANE } else { SIDES };
        let format = |side: u32, wanted: Option<PixelFormat>| -> Result<Planes> {
            let mut f = abi::v4l2_format { type_: side, ..Default::default() };
            if let Some(PixelFormat { width, height, fourcc: FourCc(pixelformat), stride, .. }) = wanted {
                if single {
                    let bytesperline = stride;
                    f.fmt.pix = abi::v4l2_pix_format { width, height, pixelformat, bytesperline, ..Default::default() };
                } else {
                    let mut p = abi::v4l2_pix_format_mplane { width, height, pixelformat, ..Default::default() };
                    p.plane_fmt[0].bytesperline = stride;
                    f.fmt.pix_mp = p;
                }
            }
            // SAFETY: the requests take a v4l2_format.
            unsafe {
                if wanted.is_some() {
                    ioctl!(&file, IO_VIDIOC_S_FMT, &mut f)?;
                } else {
                    ioctl!(&file, IO_VIDIOC_G_FMT, &mut f)?;
                }
            }
            if single {
                // SAFETY: the buffer type selects this member, which holds plain integers.
                let p = unsafe { f.fmt.pix };
                return Ok(Planes {
                    width: p.width,
                    height: p.height,
                    fourcc: FourCc(p.pixelformat),
                    stride: p.bytesperline,
                    sizes: vec![p.sizeimage],
                });
            }
            // SAFETY: as above.
            let p = unsafe { f.fmt.pix_mp };
            let planes = p.plane_fmt;
            let Some(used) = planes.get(..p.num_planes.into()).filter(|used| !used.is_empty()) else {
                return Err(Error::invalid("converter format", "wrong number of planes"));
            };
            Ok(Planes {
                width: p.width,
                height: p.height,
                fourcc: FourCc(p.pixelformat),
                stride: used[0].bytesperline,
                sizes: used.iter().map(|plane| plane.sizeimage).collect(),
            })
        };
        let formats = [format(sides[0], input)?, format(sides[1], output)?];
        let planes = [formats[0].sizes.len(), formats[1].sizes.len()];
        Ok((Self { file, planes, sides, busy: false }, formats))
    }

    pub fn start(&mut self, inputs: u32, outputs: u32) -> Result<()> {
        for (side, count) in self.sides.into_iter().zip([inputs, outputs]) {
            let mut r =
                abi::v4l2_requestbuffers { count, type_: side, memory: abi::V4L2_MEMORY_DMABUF, ..Default::default() };
            // SAFETY: the request takes a v4l2_requestbuffers, which holds no pointers.
            unsafe { ioctl!(&self.file, IO_VIDIOC_REQBUFS, &mut r)? };
            if r.count < count {
                return Err(Error::invalid("VIDIOC_REQBUFS", format!("{} buffers instead of {count}", r.count)));
            }
        }
        self.stream(true)
    }

    fn stream(&self, on: bool) -> Result<()> {
        let [input, output] = self.sides;
        // SAFETY: both requests read one int, the buffer type.
        let start = |mut side: u32| unsafe { ioctl!(&self.file, IO_VIDIOC_STREAMON, &mut side) };
        let stop = |mut side: u32| unsafe { ioctl!(&self.file, IO_VIDIOC_STREAMOFF, &mut side) };
        if !on {
            return stop(input).and(stop(output));
        }
        start(input)?;
        start(output).inspect_err(|_| {
            let _ = stop(input);
        })
    }

    /// Applies to the next job. Four bytes mean an integer, other sizes an array.
    pub fn set_controls(&self, values: &[(u32, &[u8])]) -> Result<()> {
        let mut arrays = Vec::new();
        let mut list: Vec<abi::v4l2_ext_control> = values
            .iter()
            .map(|(id, data)| {
                let mut c = abi::v4l2_ext_control { id: *id, ..Default::default() };
                match <[u8; 4]>::try_from(*data) {
                    Ok(value) => c.__bindgen_anon_1.value = i32::from_le_bytes(value),
                    Err(_) => {
                        c.size = data.len() as u32;
                        // S_EXT_CTRLS copies the values the driver took back into each array.
                        arrays.push(data.to_vec());
                        c.__bindgen_anon_1.p_u8 = arrays.last_mut().unwrap().as_mut_ptr();
                    }
                }
                c
            })
            .collect();
        let mut arg =
            abi::v4l2_ext_controls { count: list.len() as u32, controls: list.as_mut_ptr(), ..Default::default() };
        // SAFETY: the list and the writable allocations in `arrays` outlive the call.
        unsafe { ioctl!(&self.file, IO_VIDIOC_S_EXT_CTRLS, &mut arg) }
            .map_err(|e| control_error(e, values.get(arg.error_idx as usize).map(|(id, _)| *id)))
    }

    /// The numbers tell the driver which buffers it has seen before.
    /// Leave the buffers alone until [`Converter::finish`].
    pub fn run(
        &mut self,
        (input, sources): (u32, &[(&DmaBuf, u32)]),
        (output, targets): (u32, &[(&DmaBuf, u32)]),
        timestamp_ns: i64,
    ) -> Result<()> {
        if self.busy || [sources.len(), targets.len()] != self.planes {
            return Err(Error::invalid("converter job", "still busy, or the number of planes is wrong"));
        }
        let queue = |side: usize, index: u32, buffers: &[(&DmaBuf, u32)]| {
            let mut planes: Vec<abi::v4l2_plane> = buffers
                .iter()
                .map(|(buffer, size)| {
                    let mut plane =
                        abi::v4l2_plane { bytesused: *size, length: buffer.size() as u32, ..Default::default() };
                    plane.m.fd = buffer.as_fd().as_raw_fd();
                    plane
                })
                .collect();
            let mut b = self.buffer(side, &mut planes);
            b.index = index;
            b.timestamp.tv_sec = timestamp_ns / 1_000_000_000;
            b.timestamp.tv_usec = timestamp_ns % 1_000_000_000 / 1000;
            // SAFETY: `planes` outlives the call, and has `length` entries if the driver reads it.
            unsafe { ioctl!(&self.file, IO_VIDIOC_QBUF, &mut b) }
        };
        if let Err(e) = queue(1, output, targets).and_then(|()| queue(0, input, sources)) {
            // A lone output buffer would take the next job's result.
            self.stream(false)?;
            self.stream(true)?;
            return Err(e);
        }
        self.busy = true;
        Ok(())
    }

    /// `None` without a finished job, then whether it went well.
    pub fn finish(&mut self) -> Result<Option<bool>> {
        if !self.busy {
            return Ok(None);
        }
        let take = |side: usize| {
            let mut planes = vec![abi::v4l2_plane::default(); self.planes[side]];
            let mut b = self.buffer(side, &mut planes);
            // SAFETY: as in `run`.
            unsafe { ioctl!(&self.file, IO_VIDIOC_DQBUF, &mut b)? };
            Ok(b.flags & abi::V4L2_BUF_FLAG_ERROR == 0)
        };
        let good = match take(1) {
            Err(e) if Error::errno(&e) == Some(libc::EAGAIN) => return Ok(None),
            r => r?,
        };
        take(0)?;
        self.busy = false;
        Ok(Some(good))
    }

    /// Without a job, `poll` reports an error. So wait only while this is true.
    pub fn busy(&self) -> bool {
        self.busy
    }

    fn buffer(&self, side: usize, planes: &mut [abi::v4l2_plane]) -> abi::v4l2_buffer {
        let mut b = abi::v4l2_buffer {
            type_: self.sides[side],
            memory: abi::V4L2_MEMORY_DMABUF,
            field: abi::V4L2_FIELD_NONE,
            length: planes.len() as u32,
            ..Default::default()
        };
        if self.sides == ONE_PLANE {
            let plane = &planes[0];
            (b.bytesused, b.length) = (plane.bytesused, plane.length);
            // SAFETY: `run` filled in a file descriptor, and 0 is a valid number for it as well.
            b.m.fd = unsafe { plane.m.fd };
        } else {
            b.m.planes = planes.as_mut_ptr();
        }
        b
    }
}

impl AsFd for Converter {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        // Closing the node stops a job that still runs, so an error here loses nothing.
        let _ = self.stream(false);
    }
}
