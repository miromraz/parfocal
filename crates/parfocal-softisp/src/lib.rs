//! A zero-copy Vulkan ISP for raw Bayer and monochrome frames.
//!
//! The camera and consumer share one linear DMA-BUF per image with [VulkanIsp].
//! Import pools once, then submit indices. Only the metering counters are mapped.
//!
//! ```no_run
//! # use parfocal_softisp::{VulkanIsp, IspParams, SoftIsp, output_format, NV12};
//! # use parfocal_v4l2::{BayerOrder, DmaBuf, PixelFormat};
//! # fn stream(raw: &[DmaBuf], format: PixelFormat, order: BayerOrder) -> std::io::Result<()> {
//! let mut isp = VulkanIsp::new()?;
//! eprintln!("Using {}", isp.device_name());
//! isp.import_raw(raw, format, order)?;
//! let outputs = isp.allocate_output(3, output_format(1280, 960, NV12)?)?;
//! // After the camera dequeues raw buffer 0 with sequence number 42.
//! isp.submit(42, 0, 0, &IspParams::default())?;
//! // Poll isp.poll_fd() for POLLIN in the event loop. On readiness:
//! if let Some(stats) = isp.finish()? {
//!     // Output 0 can now be published, and raw buffer 0 returned to the camera.
//!     assert_eq!(stats.sequence, 42);
//! }
//! # Ok(()) }
//! ```
//!
//! Demosaic uses reflected sensor edges. Scaling interpolates demosaiced samples
//! at pixel centres in linear light. Gains precede the colour matrix. Near-neutral
//! highlights fade to white as any channel clips. The sRGB transfer curve precedes
//! conversion to [NV12], [YUYV] or [ARGB8888].
//!
//! To replay a file, build the `develop` example. Regenerate the checked-in SPIR-V
//! with `shaders/regen.sh` (glslang 15.2.0).

mod buffer;
mod dispatch;
mod gpu;
mod sync;

use buffer::{Buffer, Memory};
use dispatch::{Dispatch, Slot};
use gpu::Gpu;
use parfocal_3a::{FrameStats, LensShading};
use parfocal_v4l2::{BayerOrder, DmaBuf, FourCc, Packing, PixelFormat, RawFormat, Rect};
use std::collections::VecDeque;
use std::io::{self, Error, ErrorKind};
use std::os::fd::{AsFd, BorrowedFd};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Demosaic {
    Bilinear,
    /// Malvar-He-Cutler, for stills. Does not support enlargement.
    Malvar,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IspParams {
    /// R, Gr, Gb and B as fractions of full scale. Rounded to the input bit depth.
    pub black_level: [f32; 4],
    pub digital_gain: f32,
    pub white_balance: [f32; 3],
    /// White-balanced sensor RGB to linear sRGB.
    pub colour_matrix: [[f32; 3]; 3],
    pub shading_mix: f32,
    /// Variance in linear sensor units = read + shot * signal. Zero disables filtering.
    pub noise: [f32; 2],
    pub demosaic: Demosaic,
    /// Window for the statistics, in raw coordinates. If absent or smaller than 32x32,
    /// the crop is metered, and sharpness in its central half.
    pub meter: Option<Rect>,
}

/// Buffers are imported once per stream and then named by their index.
pub trait SoftIsp: Send {
    type Error: std::error::Error;

    fn import_raw(&mut self, buffers: &[DmaBuf], format: PixelFormat, bayer: BayerOrder) -> Result<(), Self::Error>;

    /// Only the crop of the parameters counts, and the statistics are empty.
    fn import_processed(&mut self, buffers: &[DmaBuf], format: PixelFormat) -> Result<(), Self::Error>;

    fn import_output(&mut self, buffers: &[DmaBuf], format: PixelFormat) -> Result<(), Self::Error>;

    /// In pixels of the source. Can shrink by up to 16x or, with [Demosaic::Bilinear], grow by 16x.
    fn set_crop(&mut self, crop: Option<Rect>) -> Result<(), Self::Error>;

    /// Leave both buffers alone until [`SoftIsp::finish`] returns.
    fn submit(&mut self, sequence: u32, raw: u32, output: u32, params: &IspParams) -> Result<(), Self::Error>;

    fn poll_fd(&self) -> Option<BorrowedFd<'_>>;

    fn finish(&mut self) -> Result<Option<FrameStats>, Self::Error>;
}

impl Default for IspParams {
    fn default() -> Self {
        Self {
            black_level: [0.; 4],
            digital_gain: 1.,
            white_balance: [1.; 3],
            colour_matrix: [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
            shading_mix: 0.,
            noise: [0.; 2],
            demosaic: Demosaic::Bilinear,
            meter: None,
        }
    }
}

/// Full-range BT.601 with the sRGB transfer curve (sYCC). CbCr starts at stride * height.
pub const NV12: FourCc = FourCc(u32::from_le_bytes(*b"NV12"));
/// Full-range BT.601 with the sRGB transfer curve (sYCC).
pub const YUYV: FourCc = FourCc(u32::from_le_bytes(*b"YUYV"));
/// DRM ARGB8888. Bytes B G R A, opaque, sRGB. V4L2 ARGB32 (BA24) is also accepted.
pub const ARGB8888: FourCc = FourCc(u32::from_le_bytes(*b"AR24"));
const ARGB32: FourCc = FourCc(u32::from_le_bytes(*b"BA24"));

const PROCESSED: u32 = u32::MAX;

fn raw_code(f: PixelFormat, bayer: Option<BayerOrder>) -> io::Result<u32> {
    let raw =
        RawFormat::from_fourcc(f.fourcc).ok_or_else(|| Error::other(format!("unsupported raw format {}", f.fourcc)))?;
    if raw.bayer != bayer
        || !(4..=16384).contains(&f.width)
        || !(4..=16384).contains(&f.height)
        || f.stride < raw.packing.line_bytes(f.width)
        || f.stride > f.size / f.height
    {
        return Err(Error::other(format!("invalid dimensions, stride, size or Bayer order for {f:?}")));
    }
    // shaders/raw.glsl. Packed RAW10 keeps the four fast pipeline codes.
    let packing = match raw.packing {
        Packing::Packed10 => 0,
        Packing::Eight => 1,
        Packing::Packed12 => 2,
        Packing::Word10 => 3,
        Packing::Word12 => 4,
    };
    Ok((packing << 3) | bayer.map_or(4, |b| b as u32))
}

fn output_code(code: FourCc) -> io::Result<u32> {
    match code {
        NV12 => Ok(0),
        YUYV => Ok(1),
        ARGB8888 | ARGB32 => Ok(2),
        _ => Err(Error::other("expected NV12, YUYV or ARGB8888")),
    }
}

/// Without padding. For padded lines increase both stride and size.
pub fn output_format(width: u32, height: u32, fourcc: FourCc) -> io::Result<PixelFormat> {
    let code = output_code(fourcc)?;
    if !(1..=16384).contains(&width)
        || !(1..=16384).contains(&height)
        || (code < 2 && width % 2 != 0)
        || (code == 0 && height % 2 != 0)
    {
        return Err(Error::other("invalid output dimensions for chroma subsampling or ISP limits"));
    }
    let stride = width << code;
    let size = stride * if code == 0 { height + height / 2 } else { height };
    Ok(PixelFormat { width, height, fourcc, stride, size })
}

fn check_output(f: PixelFormat) -> io::Result<()> {
    let min = output_format(f.width, f.height, f.fourcc)?;
    let rows = min.size / min.stride;
    if f.stride < min.stride || f.stride > f.size / rows {
        return Err(Error::other("short output stride or frame size"));
    }
    Ok(())
}

struct Pool {
    buffers: Vec<Buffer>,
    format: PixelFormat,
    code: u32,
}

impl Pool {
    fn import(gpu: &Gpu, buffers: &[DmaBuf], format: PixelFormat, code: u32, other: Option<&Self>) -> io::Result<Self> {
        if buffers.is_empty() {
            return Err(Error::other("empty DMA-BUF pool"));
        }
        let mut pool = Self { buffers: Vec::new(), format, code };
        for buf in buffers {
            let buffer = Buffer::new(gpu, format.size as usize, Memory::Import(buf))?;
            if pool.buffers.iter().chain(other.into_iter().flat_map(|p| &p.buffers)).any(|b| b.id == buffer.id) {
                return Err(Error::other("each ISP buffer must have a distinct DMA-BUF"));
            }
            pool.buffers.push(buffer);
        }
        Ok(pool)
    }
}

struct Pending {
    slot: usize,
    sequence: u32,
    raw: u32,
    output: u32,
    sync: sync::Sync,
}

/// Up to two submissions may be outstanding. Call finish in FIFO order: the descriptor to poll may
/// change after every finish. No other producer may use the buffers in between.
///
/// Without sync files, busy buffers are reported as WouldBlock and a thread waits for the fence.
/// `poll_fd` can stay `None`, so also call finish now and then without an event.
/// Dropping waits for all outstanding work, which takes forever when the GPU hangs.
///
/// Metering samples 2x2 Bayer cells before shading or gain. The histogram includes black and
/// saturated cells, the mean RGB omits them.
pub struct VulkanIsp {
    // Drop order matters: release waiters, then resources, then the device.
    pending: VecDeque<Pending>,
    slots: [Slot; 2],
    raw: Option<Pool>,
    output: Option<Pool>,
    grid: Buffer,
    grid_size: [usize; 2],
    crop: Option<Rect>,
    last_gpu_ms: Option<f64>,
    gpu: Gpu,
}

impl VulkanIsp {
    /// Prefer hardware. Requires Vulkan 1.1 and DMA-BUF storage buffer import.
    pub fn new() -> io::Result<Self> {
        Self::open(Gpu::open(true)?)
    }

    fn open(gpu: Gpu) -> io::Result<Self> {
        Ok(Self {
            pending: VecDeque::with_capacity(2),
            slots: [Slot::new(&gpu)?, Slot::new(&gpu)?],
            raw: None,
            output: None,
            grid: Buffer::new(&gpu, 16, Memory::Host)?,
            grid_size: [0; 2],
            crop: None,
            last_gpu_ms: None,
            gpu,
        })
    }

    /// None selects monochrome and requires a matching greyscale fourcc.
    pub fn import_sensor(
        &mut self,
        buffers: &[DmaBuf],
        format: PixelFormat,
        bayer: Option<BayerOrder>,
    ) -> io::Result<()> {
        self.idle()?;
        let code = raw_code(format, bayer)?;
        self.raw = Some(Pool::import(&self.gpu, buffers, format, code, self.output.as_ref())?);
        self.crop = None;
        Ok(())
    }

    pub fn device_name(&self) -> &str {
        &self.gpu.name
    }

    /// None when the queue has no timestamp counter.
    pub fn last_gpu_ms(&self) -> Option<f64> {
        self.last_gpu_ms
    }

    fn idle(&self) -> io::Result<()> {
        if !self.pending.is_empty() {
            return Err(Error::new(ErrorKind::WouldBlock, "finish all frames before replacing ISP buffers"));
        }
        Ok(())
    }

    /// A standalone linear allocation, e.g. for replaying a raw file.
    pub fn allocate_dmabuf(&self, bytes: u32) -> io::Result<DmaBuf> {
        let mut b = Buffer::new(&self.gpu, bytes as usize, Memory::Export)?;
        Ok(b.dma.take().unwrap())
    }

    pub fn allocate_output(&mut self, count: u32, format: PixelFormat) -> io::Result<Vec<DmaBuf>> {
        self.idle()?;
        check_output(format)?;
        if count == 0 {
            return Err(Error::other("empty output pool"));
        }
        let mut pool = Pool { buffers: Vec::new(), format, code: output_code(format.fourcc)? };
        let mut result = Vec::new();
        for _ in 0..count {
            let buf = Buffer::new(&self.gpu, format.size as usize, Memory::Export)?;
            result.push(buf.dma.as_ref().unwrap().try_clone()?);
            pool.buffers.push(buf);
        }
        self.output = Some(pool);
        Ok(result)
    }

    pub fn set_lens_shading(&mut self, grid: Option<&LensShading>) -> io::Result<()> {
        self.set_shading_pair(grid, None, [0., 0., 1., 1.])
    }

    pub fn set_shading_pair(
        &mut self,
        grid: Option<&LensShading>,
        other: Option<&LensShading>,
        view: [f32; 4],
    ) -> io::Result<()> {
        self.idle()?;
        let Some(g) = grid else {
            self.grid_size = [0; 2];
            return Ok(());
        };
        let cells = g
            .columns
            .checked_mul(g.rows)
            .filter(|&n| {
                g.columns >= 2
                    && g.rows >= 2
                    && n <= self.gpu.max_range as usize / 32
                    && g.columns <= 16384
                    && g.rows <= 16384
            })
            .ok_or_else(|| Error::other("invalid lens shading dimensions"))?;
        let mut bytes = Vec::with_capacity(32 * cells);
        for grid in [g, other.unwrap_or(g)] {
            let channels = [&grid.r, &grid.gr, &grid.gb, &grid.b];
            if (grid.columns, grid.rows) != (g.columns, g.rows)
                || channels.iter().any(|v| v.len() != cells || v.iter().any(|x| !x.is_finite() || *x <= 0.))
            {
                return Err(Error::other("lens shading needs matching grids of positive gains"));
            }
            for i in 0..cells {
                let x = view[0] + view[2] * (i % g.columns) as f32 / (g.columns - 1) as f32;
                let y = view[1] + view[3] * (i / g.columns) as f32 / (g.rows - 1) as f32;
                for (c, plane) in channels.iter().enumerate() {
                    let v = if view == [0., 0., 1., 1.] { plane[i] } else { grid.at(c, x, y) };
                    bytes.extend_from_slice(&v.to_ne_bytes());
                }
            }
        }
        let mut buffer = Buffer::new(&self.gpu, bytes.len(), Memory::Host)?;
        buffer.write(&bytes)?;
        self.grid = buffer;
        self.grid_size = [g.columns, g.rows];
        Ok(())
    }

    fn params(&self, src: &Pool, dst: &Pool, p: &IspParams) -> io::Result<[[u32; 4]; 8]> {
        let f = src.format;
        let o = dst.format;
        let c = self.crop.unwrap_or(Rect { left: 0, top: 0, width: f.width, height: f.height });
        if c.width > 16 * o.width || c.height > 16 * o.height || o.width > 16 * c.width || o.height > 16 * c.height {
            return Err(Error::other("each ISP output dimension must be 1/16 to 16 times the crop"));
        }
        let (from, to) = ([f.width, f.height, f.stride, src.code], [o.width, o.height, o.stride, dst.code]);
        let window = [c.left as u32, c.top as u32, c.width, c.height];
        if src.code == PROCESSED {
            if o.stride % 4 != 0 || (dst.code != 2 && o.width % 4 != 0) {
                return Err(Error::other("finished pictures need output lines of whole words"));
            }
            let mut params = [[0; 4]; 8];
            params[..3].copy_from_slice(&[from, to, window]);
            return Ok(params);
        }
        // The first sample can land before the crop. Malvar would need a third halo pixel.
        if p.demosaic == Demosaic::Malvar && (o.width > c.width || o.height > c.height) {
            return Err(Error::other("Malvar demosaicing does not support enlargement"));
        }
        let white = (1u32 << RawFormat::from_fourcc(f.fourcc).unwrap().packing.bits()) - 1;
        let black = p.black_level.map(|b| (b * white as f32).round() as u32);
        let mono = src.code & 4 != 0;
        let gains = if mono { [p.digital_gain; 3] } else { p.white_balance.map(|v| v * p.digital_gain) };
        let matrix = if mono { IspParams::default().colour_matrix } else { p.colour_matrix };
        if p.black_level.iter().any(|&v| !(0.0..1.0).contains(&v))
            || !(0.0..=1.0).contains(&p.shading_mix)
            || p.noise.iter().any(|x| !x.is_finite() || *x < 0.)
            || black.contains(&white)
            || gains.iter().any(|&v| !v.is_finite() || v <= 0.)
            || p.digital_gain <= 0.
            || p.colour_matrix.iter().flatten().any(|v| !v.is_finite())
        {
            return Err(Error::other("invalid ISP black level, gains or matrix"));
        }
        let row = |[r, g, b]: [f32; 3], w: f32| [r, g, b, w].map(f32::to_bits);
        // Keeps the shared source tile at 64x32 plus halo even for small thumbnails.
        let ratio = c.width.div_ceil(o.width).max(c.height.div_ceil(o.height));
        let mut gain = row(gains, 0.);
        gain[3] = match ratio {
            1..=4 => 0,
            5..=8 => 1,
            _ => 2,
        };
        Ok([
            from,
            to,
            window,
            black,
            gain,
            row(matrix[0], self.grid_size[0] as f32),
            row(matrix[1], self.grid_size[1] as f32),
            row(matrix[2], p.shading_mix),
        ])
    }
}

impl SoftIsp for VulkanIsp {
    type Error = Error;

    fn import_raw(&mut self, buffers: &[DmaBuf], format: PixelFormat, bayer: BayerOrder) -> io::Result<()> {
        self.import_sensor(buffers, format, Some(bayer))
    }

    fn import_processed(&mut self, buffers: &[DmaBuf], format: PixelFormat) -> io::Result<()> {
        self.idle()?;
        if format.fourcc != NV12 {
            return Err(Error::other("finished pictures have to be NV12"));
        }
        check_output(format)?;
        self.raw = Some(Pool::import(&self.gpu, buffers, format, PROCESSED, self.output.as_ref())?);
        self.crop = None;
        Ok(())
    }

    fn import_output(&mut self, buffers: &[DmaBuf], format: PixelFormat) -> io::Result<()> {
        self.idle()?;
        check_output(format)?;
        self.output = Some(Pool::import(&self.gpu, buffers, format, output_code(format.fourcc)?, self.raw.as_ref())?);
        Ok(())
    }

    fn set_crop(&mut self, crop: Option<Rect>) -> io::Result<()> {
        if let Some(c) = crop {
            let f = self.raw.as_ref().ok_or_else(|| Error::other("import raw buffers before cropping"))?.format;
            if c.left < 0
                || c.top < 0
                || c.width < 2
                || c.height < 2
                || c.width > f.width
                || c.height > f.height
                || c.left as u32 > f.width - c.width
                || c.top as u32 > f.height - c.height
            {
                return Err(Error::other("invalid ISP crop"));
            }
        }
        self.crop = crop;
        Ok(())
    }

    fn submit(&mut self, sequence: u32, raw: u32, output: u32, params: &IspParams) -> io::Result<()> {
        if self.pending.len() == self.slots.len() || self.pending.iter().any(|p| p.raw == raw || p.output == output) {
            return Err(Error::new(ErrorKind::WouldBlock, "ISP queue full or buffer in use"));
        }
        let src = self.raw.as_ref().ok_or_else(|| Error::other("no raw buffers"))?;
        let dst = self.output.as_ref().ok_or_else(|| Error::other("no output buffers"))?;
        let images = [
            src.buffers.get(raw as usize).ok_or_else(|| Error::other("unknown raw buffer"))?,
            dst.buffers.get(output as usize).ok_or_else(|| Error::other("unknown output buffer"))?,
        ];
        let frame = Dispatch {
            images,
            grid: &self.grid,
            params: self.params(src, dst, params)?,
            demosaic: params.demosaic,
            noise: params.noise,
            meter: params.meter,
            processed: src.code == PROCESSED,
        };
        let slot = self.pending.front().map_or(0, |p| 1 - p.slot);
        let sync = self.slots[slot].submit(&mut self.gpu, frame)?;
        self.pending.push_back(Pending { slot, sequence, raw, output, sync });
        Ok(())
    }

    fn poll_fd(&self) -> Option<BorrowedFd<'_>> {
        self.pending.front()?.sync.fd.as_ref().map(AsFd::as_fd)
    }

    fn finish(&mut self) -> io::Result<Option<FrameStats>> {
        let Some(p) = self.pending.front() else { return Ok(None) };
        let slot = &self.slots[p.slot];
        if p.sync.waiting() || !slot.done()? {
            return Ok(None);
        }
        let (stats, ms) = slot.result(&self.gpu, p.sequence)?;
        self.last_gpu_ms = ms;
        self.pending.pop_front();
        Ok(Some(stats))
    }
}

impl Drop for VulkanIsp {
    fn drop(&mut self) {
        // SAFETY: this is the only owner of the queue. Drain before dropping
        // synchronisation objects, slots, buffers and finally the device.
        unsafe {
            let _ = self.gpu.dev.device_wait_idle();
        }
    }
}

#[cfg(test)]
mod tests;
