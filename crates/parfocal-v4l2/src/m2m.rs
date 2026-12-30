use crate::{abi, ioctl, open_rw, subdev::control_error, DmaBuf, Error, FourCc, Result};
use std::{
    fs::File,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    path::Path,
};

/// A device that turns pictures in memory into other data in memory, one job at a time.
/// Dropping it stops the device and closes the node.
#[derive(Debug)]
pub struct Converter {
    file: File,
    /// Memory planes of an input and an output buffer.
    planes: [usize; 2],
    busy: bool,
}

/// Size and format of a picture, and the bytes that each of its memory planes needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planes {
    pub width: u32,
    pub height: u32,
    pub fourcc: FourCc,
    /// Of the first one.
    pub stride: u32,
    pub sizes: Vec<u32>,
}

const SIDES: [u32; 2] = [abi::V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, abi::V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE];

impl Converter {
    /// `input` asks for a width, height and format. `None` keeps what the driver starts with,
    /// and `FourCc(0)` leaves the format to it. `output` is the same for the other side, for a
    /// device whose job depends on it. Returns the formats of the input and the output, too.
    pub fn open(
        path: &Path,
        input: Option<(u32, u32, FourCc)>,
        output: Option<(u32, u32, FourCc)>,
    ) -> Result<(Self, [Planes; 2])> {
        let file = open_rw(path)?;
        let format = |side: u32, wanted: Option<(u32, u32, FourCc)>| -> Result<Planes> {
            let mut f = abi::v4l2_format { type_: side, ..Default::default() };
            // SAFETY: the requests take a v4l2_format, and both buffer types select the
            // multiplane member, which holds plain integers.
            let p = unsafe {
                if let Some((width, height, fourcc)) = wanted {
                    f.fmt.pix_mp =
                        abi::v4l2_pix_format_mplane { width, height, pixelformat: fourcc.0, ..Default::default() };
                    ioctl!(&file, IO_VIDIOC_S_FMT, &mut f)?;
                } else {
                    ioctl!(&file, IO_VIDIOC_G_FMT, &mut f)?;
                }
                f.fmt.pix_mp
            };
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
        // The size of the input decides that of the output.
        let formats = [format(SIDES[0], input)?, format(SIDES[1], output)?];
        let planes = [formats[0].sizes.len(), formats[1].sizes.len()];
        Ok((Self { file, planes, busy: false }, formats))
    }

    /// Get ready for jobs with up to `inputs` and `outputs` different buffers.
    pub fn start(&mut self, inputs: u32, outputs: u32) -> Result<()> {
        for (side, count) in SIDES.into_iter().zip([inputs, outputs]) {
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
        for mut side in SIDES {
            // SAFETY: both requests read one int, the buffer type.
            unsafe {
                if on {
                    ioctl!(&self.file, IO_VIDIOC_STREAMON, &mut side)?;
                } else {
                    ioctl!(&self.file, IO_VIDIOC_STREAMOFF, &mut side)?;
                }
            }
        }
        Ok(())
    }

    /// Set controls for the next job. Those with more than one number take their bytes, and
    /// the others the first four.
    pub fn set_controls(&self, values: &[(u32, &[u8])]) -> Result<()> {
        let mut list: Vec<abi::v4l2_ext_control> = values
            .iter()
            .map(|(id, data)| {
                let mut c = abi::v4l2_ext_control { id: *id, ..Default::default() };
                match <[u8; 4]>::try_from(*data) {
                    Ok(value) => c.__bindgen_anon_1.value = i32::from_le_bytes(value),
                    Err(_) => {
                        c.size = data.len() as u32;
                        c.__bindgen_anon_1.p_u8 = data.as_ptr().cast_mut();
                    }
                }
                c
            })
            .collect();
        let mut arg =
            abi::v4l2_ext_controls { count: list.len() as u32, controls: list.as_mut_ptr(), ..Default::default() };
        // SAFETY: `controls` points to `count` initialised entries. Those with a size point to
        // that many readable bytes, and the kernel only reads them. All outlive the call.
        unsafe { ioctl!(&self.file, IO_VIDIOC_S_EXT_CTRLS, &mut arg) }
            .map_err(|e| control_error(e, values.get(arg.error_idx as usize).map(|(id, _)| *id)))
    }

    /// Start a job. The numbers tell the driver which buffers it has seen before. Each plane
    /// can be a part of its buffer, from the start.
    ///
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
            // SAFETY: `planes` has `length` entries and outlives the call.
            unsafe { ioctl!(&self.file, IO_VIDIOC_QBUF, &mut b) }
        };
        // The driver starts with the second one.
        if let Err(e) = queue(1, output, targets).and_then(|()| queue(0, input, sources)) {
            // A lone output buffer would take the next job's result.
            self.stream(false)?;
            self.stream(true)?;
            return Err(e);
        }
        self.busy = true;
        Ok(())
    }

    /// `None` while a job runs or when there is none, then whether it went well.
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

    /// Without a job, the driver reports an error to `poll`. So wait only while this is true.
    pub fn busy(&self) -> bool {
        self.busy
    }

    fn buffer(&self, side: usize, planes: &mut [abi::v4l2_plane]) -> abi::v4l2_buffer {
        let mut b = abi::v4l2_buffer {
            type_: SIDES[side],
            memory: abi::V4L2_MEMORY_DMABUF,
            field: abi::V4L2_FIELD_NONE,
            length: planes.len() as u32,
            ..Default::default()
        };
        b.m.planes = planes.as_mut_ptr();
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
        // Waits for a job that still runs. Closing the node stops it as well, so an error
        // here loses nothing.
        let _ = self.stream(false);
    }
}
