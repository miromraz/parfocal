use crate::{abi, ioctl, open_rw, Error, MbusFormat, Rect, Request, Result};
use std::{fs::File, mem, os::fd::AsRawFd, path::Path};

/// Control ids used by the capture and 3A code.
pub mod control {
    pub use crate::abi::{
        V4L2_CID_ANALOGUE_GAIN as ANALOGUE_GAIN, V4L2_CID_DIGITAL_GAIN as DIGITAL_GAIN, V4L2_CID_EXPOSURE as EXPOSURE,
        V4L2_CID_FOCUS_ABSOLUTE as FOCUS_ABSOLUTE, V4L2_CID_HBLANK as HBLANK, V4L2_CID_LINK_FREQ as LINK_FREQ,
        V4L2_CID_PIXEL_RATE as PIXEL_RATE, V4L2_CID_TEST_PATTERN as TEST_PATTERN, V4L2_CID_VBLANK as VBLANK,
    };
    /// `V4L2_CID_SAMSUNG_OIS_MODE`, how the controller of a moving lens steadies the picture: 0 for
    /// photos, 1 for recordings. It is in `linux/samsung-ois-mcu.h` of the driver, not in mainline.
    pub const OIS_MODE: u32 = 0x0098_0900 + 0x1380;
    /// `V4L2_CID_HDR_SENSOR_MODE`. 1: the sensor merges its exposures itself. Every new format sets it back to 0.
    pub const HDR_SENSOR_MODE: u32 = 0x009a_0924;
    /// `V4L2_CID_IMX616_HDR` of the IMX616's driver, not in mainline: 20 values of 16 bits for each
    /// frame while the sensor merges exposures. They take the place of exposure and gain.
    pub const IMX616_HDR: u32 = 0x0098_1b70;
}

/// Selection targets.
pub mod selection {
    pub use crate::abi::{
        V4L2_SEL_TGT_COMPOSE as COMPOSE, V4L2_SEL_TGT_CROP as CROP, V4L2_SEL_TGT_CROP_BOUNDS as CROP_BOUNDS,
        V4L2_SEL_TGT_CROP_DEFAULT as CROP_DEFAULT, V4L2_SEL_TGT_NATIVE_SIZE as NATIVE_SIZE,
    };
}

/// Whether a format or selection call touches the hardware state or only this
/// file handle's scratch copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    Try,
    Active,
}

impl Which {
    fn raw(self) -> u32 {
        match self {
            Self::Try => abi::V4L2_SUBDEV_FORMAT_TRY,
            Self::Active => abi::V4L2_SUBDEV_FORMAT_ACTIVE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlInfo {
    pub value: i32,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
}

/// An open `/dev/v4l-subdevN`: a sensor, lens motor, CSI-2 stage or ISP block.
#[derive(Debug)]
pub struct Subdev(File);

impl Subdev {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self(open_rw(path)?))
    }

    /// Every media bus code the pad supports.
    pub fn bus_codes(&self, pad: u16) -> Result<Vec<u32>> {
        let mut codes = vec![];
        loop {
            let index = codes.len() as u32;
            let mut e = abi::v4l2_subdev_mbus_code_enum { pad: pad.into(), index, ..Default::default() };
            e.which = Which::Active.raw();
            // SAFETY: the request takes a v4l2_subdev_mbus_code_enum, which holds no pointers.
            match unsafe { ioctl!(&self.0, IO_VIDIOC_SUBDEV_ENUM_MBUS_CODE, &mut e) } {
                Ok(()) => codes.push(e.code),
                Err(e) if e.errno() == Some(libc::EINVAL) && index > 0 => return Ok(codes),
                Err(e) => return Err(e),
            }
        }
    }

    /// Every fixed image size for a bus code, largest dimensions of a range otherwise.
    pub fn frame_sizes(&self, pad: u16, code: u32) -> Result<Vec<(u32, u32)>> {
        let mut sizes = vec![];
        loop {
            let index = sizes.len() as u32;
            let mut e = abi::v4l2_subdev_frame_size_enum { pad: pad.into(), code, index, ..Default::default() };
            e.which = Which::Active.raw();
            // SAFETY: the request takes a v4l2_subdev_frame_size_enum, which holds no pointers.
            match unsafe { ioctl!(&self.0, IO_VIDIOC_SUBDEV_ENUM_FRAME_SIZE, &mut e) } {
                Ok(()) => sizes.push((e.max_width, e.max_height)),
                Err(e) if e.errno() == Some(libc::EINVAL) && index > 0 => return Ok(sizes),
                Err(e) => return Err(e),
            }
        }
    }

    pub fn format(&self, pad: u16, which: Which) -> Result<MbusFormat> {
        let mut f = abi::v4l2_subdev_format { pad: pad.into(), which: which.raw(), ..Default::default() };
        // SAFETY: the request takes a v4l2_subdev_format, which holds no pointers.
        unsafe { ioctl!(&self.0, IO_VIDIOC_SUBDEV_G_FMT, &mut f)? };
        Ok(MbusFormat { width: f.format.width, height: f.format.height, code: f.format.code })
    }

    /// Returns what the driver chose, which can differ from what was asked.
    pub fn set_format(&self, pad: u16, which: Which, want: MbusFormat) -> Result<MbusFormat> {
        let mut f = abi::v4l2_subdev_format { pad: pad.into(), which: which.raw(), ..Default::default() };
        (f.format.width, f.format.height, f.format.code) = (want.width, want.height, want.code);
        f.format.field = abi::V4L2_FIELD_NONE;
        // SAFETY: as in `format`.
        unsafe { ioctl!(&self.0, IO_VIDIOC_SUBDEV_S_FMT, &mut f)? };
        Ok(MbusFormat { width: f.format.width, height: f.format.height, code: f.format.code })
    }

    /// Read a rectangle, see [`selection`] for the targets.
    pub fn selection(&self, pad: u16, which: Which, target: u32) -> Result<Rect> {
        let mut s = abi::v4l2_subdev_selection { pad: pad.into(), which: which.raw(), target, ..Default::default() };
        // SAFETY: the request takes a v4l2_subdev_selection, which holds no pointers.
        unsafe { ioctl!(&self.0, IO_VIDIOC_SUBDEV_G_SELECTION, &mut s)? };
        Ok(Rect { left: s.r.left, top: s.r.top, width: s.r.width, height: s.r.height })
    }

    /// Returns the rectangle the driver chose.
    pub fn set_selection(&self, pad: u16, which: Which, target: u32, want: Rect) -> Result<Rect> {
        let mut s = abi::v4l2_subdev_selection { pad: pad.into(), which: which.raw(), target, ..Default::default() };
        (s.r.left, s.r.top, s.r.width, s.r.height) = (want.left, want.top, want.width, want.height);
        // SAFETY: as in `selection`.
        unsafe { ioctl!(&self.0, IO_VIDIOC_SUBDEV_S_SELECTION, &mut s)? };
        Ok(Rect { left: s.r.left, top: s.r.top, width: s.r.width, height: s.r.height })
    }

    pub fn control(&self, id: u32) -> Result<ControlInfo> {
        get_control(&self.0, id)
    }

    /// Pixels per second the sensor reads out, for turning lines into time.
    pub fn pixel_rate(&self) -> Result<i64> {
        get_control64(&self.0, control::PIXEL_RATE)
    }

    /// Set several controls in one call. With a request they apply to its frame.
    /// Without one they apply at once, and the sensor's own latency decides which
    /// frame shows them. Returns the values that the driver took. It rounds to its steps
    /// and limits.
    pub fn set_controls(&self, values: &[(u32, i32)], request: Option<&Request>) -> Result<Vec<i32>> {
        set_controls(&self.0, values, request)
    }

    /// Set a control that is an array of 16-bit numbers. The driver refuses one of another length.
    pub fn set_array(&self, id: u32, values: &[u16]) -> Result<()> {
        let mut values = values.to_vec();
        let mut c = abi::v4l2_ext_control { id, size: mem::size_of_val(&values[..]) as u32, ..Default::default() };
        c.__bindgen_anon_1.p_u16 = values.as_mut_ptr();
        let mut arg = abi::v4l2_ext_controls { count: 1, controls: &mut c, ..Default::default() };
        // SAFETY: `controls` points to one entry, and that to `size` bytes. Both outlive the call.
        unsafe { ioctl!(&self.0, IO_VIDIOC_S_EXT_CTRLS, &mut arg) }.map(drop).map_err(|e| control_error(e, Some(id)))
    }
}

pub(crate) fn get_control(fd: &impl AsRawFd, id: u32) -> Result<ControlInfo> {
    let mut q = abi::v4l2_queryctrl { id, ..Default::default() };
    let mut c = abi::v4l2_control { id, value: 0 };
    // SAFETY: neither struct holds pointers.
    unsafe {
        ioctl!(fd, IO_VIDIOC_QUERYCTRL, &mut q)?;
        ioctl!(fd, IO_VIDIOC_G_CTRL, &mut c)?;
    }
    Ok(ControlInfo { value: c.value, min: q.minimum, max: q.maximum, step: q.step, default: q.default_value })
}

/// Read a 64-bit control such as the pixel rate.
pub(crate) fn get_control64(fd: &impl AsRawFd, id: u32) -> Result<i64> {
    let mut c = abi::v4l2_ext_control { id, ..Default::default() };
    let mut arg = abi::v4l2_ext_controls { count: 1, controls: &mut c, ..Default::default() };
    // SAFETY: `controls` points to one initialised entry that outlives the call.
    unsafe {
        ioctl!(fd, IO_VIDIOC_G_EXT_CTRLS, &mut arg)?;
        Ok(c.__bindgen_anon_1.value64)
    }
}

pub(crate) fn set_controls(fd: &impl AsRawFd, values: &[(u32, i32)], request: Option<&Request>) -> Result<Vec<i32>> {
    if values.is_empty() {
        return Ok(vec![]);
    }
    let mut list: Vec<abi::v4l2_ext_control> = values
        .iter()
        .map(|&(id, value)| {
            let mut c = abi::v4l2_ext_control { id, ..Default::default() };
            c.__bindgen_anon_1.value = value;
            c
        })
        .collect();
    let mut arg =
        abi::v4l2_ext_controls { count: list.len() as u32, controls: list.as_mut_ptr(), ..Default::default() };
    if let Some(r) = request {
        arg.__bindgen_anon_1.which = abi::V4L2_CTRL_WHICH_REQUEST_VAL;
        arg.request_fd = r.raw();
    }
    // SAFETY: `controls` points to `count` initialised entries that outlive the call.
    // They are all integer controls (size 0), so the kernel follows no other pointer.
    unsafe { ioctl!(fd, IO_VIDIOC_S_EXT_CTRLS, &mut arg) }
        .map_err(|e| control_error(e, values.get(arg.error_idx as usize).map(|(id, _)| *id)))?;
    // SAFETY: all of them are integer controls, see above.
    Ok(list.iter().map(|c| unsafe { c.__bindgen_anon_1.value }).collect())
}

/// Names the control that the kernel refused. It gives no number when the call as a whole
/// was wrong.
pub(crate) fn control_error(mut e: Error, id: Option<u32>) -> Error {
    if let Some(id) = id {
        e.op = format!("{} control {id:#x}", e.op);
    }
    e
}
