//! A zero-copy Vulkan ISP for MIPI packed RAW10.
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
use parfocal_v4l2::{BayerOrder, DmaBuf, FourCc, PixelFormat, Rect};
use std::collections::VecDeque;
use std::io::{self, Error, ErrorKind};
use std::os::fd::{AsFd, BorrowedFd};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Demosaic {
    /// Fast enough for every preview frame.
    Bilinear,
    /// Malvar-He-Cutler, for stills. Does not support enlargement.
    Malvar,
}

/// Everything that can change from one frame to the next.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IspParams {
    /// R, Gr, Gb and B as fractions of full scale. Rounded to RAW10 codes.
    pub black_level: [f32; 4],
    pub digital_gain: f32,
    pub white_balance: [f32; 3],
    /// White-balanced sensor RGB to linear sRGB.
    pub colour_matrix: [[f32; 3]; 3],
    pub demosaic: Demosaic,
    /// Window for the histogram, mean RGB and sharpness, in raw coordinates.
    /// If absent or smaller than 32x32 after clipping to the crop, meter the
    /// crop and measure sharpness in its central half.
    pub meter: Option<Rect>,
}

/// Turns raw frames into images without copying pixels through the CPU.
///
/// Buffers are imported once per stream and then named by their index.
pub trait SoftIsp: Send {
    type Error: std::error::Error;

    fn import_raw(&mut self, buffers: &[DmaBuf], format: PixelFormat, bayer: BayerOrder) -> Result<(), Self::Error>;

    /// Pictures of a hardware image processor instead of raw frames: NV12 in the colours
    /// described at [NV12]. They are only cropped, scaled and converted. Of the
    /// parameters only the crop counts, and the statistics are empty.
    fn import_processed(&mut self, buffers: &[DmaBuf], format: PixelFormat) -> Result<(), Self::Error>;

    /// Buffers that the consumer allocated: NV12, YUYV or ARGB8888.
    fn import_output(&mut self, buffers: &[DmaBuf], format: PixelFormat) -> Result<(), Self::Error>;

    /// Select a region of the source, in its pixels, after importing it. Applies from the next
    /// submission. None selects the full frame. Each dimension can shrink by up to 16x
    /// or, with [Demosaic::Bilinear], grow by up to 16x.
    /// Odd origins retain sensor parity. Filtering may use neighbours outside the crop.
    fn set_crop(&mut self, crop: Option<Rect>) -> Result<(), Self::Error>;

    /// Start processing. Leave both buffers alone until [`SoftIsp::finish`] returns.
    fn submit(&mut self, sequence: u32, raw: u32, output: u32, params: &IspParams) -> Result<(), Self::Error>;

    /// Becomes readable when the submitted frame is done.
    fn poll_fd(&self) -> Option<BorrowedFd<'_>>;

    /// The finished frame's statistics, or `None` if the GPU is still busy.
    fn finish(&mut self) -> Result<Option<FrameStats>, Self::Error>;
}

impl Default for IspParams {
    fn default() -> Self {
        Self {
            black_level: [0.; 4],
            digital_gain: 1.,
            white_balance: [1.; 3],
            colour_matrix: [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
            demosaic: Demosaic::Bilinear,
            meter: None,
        }
    }
}

/// Full-range BT.601 with the sRGB transfer curve (sYCC). Plane offsets in bytes
/// are zero for Y and stride * height for interleaved CbCr.
/// Both planes have the same byte stride. Chroma averages a 2x2 square.
pub const NV12: FourCc = FourCc(u32::from_le_bytes(*b"NV12"));
/// Full-range BT.601 with the sRGB transfer curve (sYCC).
/// Y0 Cb Y1 Cr, chroma averaged across the pair.
pub const YUYV: FourCc = FourCc(u32::from_le_bytes(*b"YUYV"));
/// DRM ARGB8888. Bytes B G R A, opaque, sRGB. V4L2 ARGB32 (BA24) is also accepted.
pub const ARGB8888: FourCc = FourCc(u32::from_le_bytes(*b"AR24"));
const ARGB32: FourCc = FourCc(u32::from_le_bytes(*b"BA24"));

/// Marks a pool of finished pictures where raw pools have their Bayer order.
const PROCESSED: u32 = 4;

fn output_code(code: FourCc) -> io::Result<u32> {
    match code {
        NV12 => Ok(0),
        YUYV => Ok(1),
        ARGB8888 | ARGB32 => Ok(2),
        _ => Err(Error::other("expected NV12, YUYV or ARGB8888")),
    }
}

/// A tightly packed output. For padded lines increase both stride and size.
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

/// Imports linear DMA-BUFs once. Up to two submissions may be outstanding.
/// Use level-triggered POLLIN on the oldest frame's descriptor and call finish in FIFO order.
/// The descriptor may change after every finish. Only reuse a buffer once its
/// frame has finished. The caller must prevent any other producer from acquiring
/// the buffers between submission and completion.
///
/// On drivers with sync-file semaphores, the GPU waits on DMA-BUF reservation
/// fences and publishes its own read/write fences. If the kernel lacks those
/// ioctls, a zero-timeout DMA-BUF poll reports busy buffers as WouldBlock. If
/// the driver lacks sync files, this same check precedes submission and a fence
/// waiter signals an eventfd. `poll_fd` can stay `None` when neither works, so also call
/// finish now and then without an event. Dropping the ISP waits for all outstanding work,
/// which takes forever when the GPU hangs.
///
/// Metering samples 2x2 Bayer cells before shading or gain. The step is eight
/// pixels, four for areas up to 512² pixels and two for areas up to 256².
/// The 256-bin histogram includes black and saturated cells. Mean RGB omits them.
/// Sharpness measures green differences over two pixels, normalised by the sum
/// of green values. See [IspParams::meter] for the regions used.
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

    pub fn device_name(&self) -> &str {
        &self.gpu.name
    }

    /// The last finished frame, including statistics and ownership transfers.
    /// None before the first finish or when the queue has no timestamp counter.
    pub fn last_gpu_ms(&self) -> Option<f64> {
        self.last_gpu_ms
    }

    fn idle(&self) -> io::Result<()> {
        if !self.pending.is_empty() {
            return Err(Error::new(ErrorKind::WouldBlock, "finish all frames before replacing ISP buffers"));
        }
        Ok(())
    }

    /// Export a standalone linear allocation, e.g. for replaying a raw file.
    /// Import it as part of a pool before submitting frames.
    pub fn allocate_dmabuf(&self, bytes: u32) -> io::Result<DmaBuf> {
        let mut b = Buffer::new(&self.gpu, bytes as usize, Memory::Export)?;
        Ok(b.dma.take().unwrap())
    }

    /// Allocate, export and install an output pool. The caller owns the returned
    /// references and can share them with the consumer for the whole stream.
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

    /// Upload the optional full-sensor shading grid once between submissions.
    pub fn set_lens_shading(&mut self, grid: Option<&LensShading>) -> io::Result<()> {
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
                    && n <= self.gpu.max_range as usize / 16
                    && g.columns <= 16384
                    && g.rows <= 16384
            })
            .ok_or_else(|| Error::other("invalid lens shading dimensions"))?;
        let channels = [&g.r, &g.gr, &g.gb, &g.b];
        if channels.iter().any(|v| v.len() != cells || v.iter().any(|x| !x.is_finite() || *x <= 0.)) {
            return Err(Error::other("lens shading needs four complete grids of positive gains"));
        }
        let mut buffer = Buffer::new(&self.gpu, 16 * cells, Memory::Host)?;
        let mut bytes = Vec::with_capacity(16 * cells);
        for i in 0..cells {
            for plane in channels {
                bytes.extend_from_slice(&plane[i].to_ne_bytes());
            }
        }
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
        let black = p.black_level.map(|b| (b * 1023.).round() as u32);
        let gains = p.white_balance.map(|v| v * p.digital_gain);
        if p.black_level.iter().any(|&v| !(0.0..1.0).contains(&v))
            || black.contains(&1023)
            || gains.iter().any(|&v| !v.is_finite() || v <= 0.)
            || p.digital_gain <= 0.
            || p.colour_matrix.iter().flatten().any(|v| !v.is_finite())
        {
            return Err(Error::other("invalid ISP black level, gains or matrix"));
        }
        let row = |[r, g, b]: [f32; 3], w: usize| [r, g, b, w as f32].map(f32::to_bits);
        // Keep the shared source tile bounded at 64x32 plus halo even for
        // small thumbnails. Output blocks shrink from 16x8 to 8x4 or 4x2.
        let ratio = c.width.div_ceil(o.width).max(c.height.div_ceil(o.height));
        let mut gain = row(gains, 0);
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
            row(p.colour_matrix[0], self.grid_size[0]),
            row(p.colour_matrix[1], self.grid_size[1]),
            row(p.colour_matrix[2], 0),
        ])
    }
}

impl SoftIsp for VulkanIsp {
    type Error = Error;

    fn import_raw(&mut self, buffers: &[DmaBuf], format: PixelFormat, bayer: BayerOrder) -> io::Result<()> {
        self.idle()?;
        let f = format;
        if f.fourcc != bayer.packed()
            || !(4..=16384).contains(&f.width)
            || !(4..=16384).contains(&f.height)
            || f.width % 4 != 0
            || f.stride < f.width / 4 * 5
            || f.stride > f.size / f.height
        {
            return Err(Error::other("invalid packed RAW10 format, stride, size or Bayer order"));
        }
        let phase = match bayer {
            BayerOrder::RGGB => 0,
            BayerOrder::GRBG => 1,
            BayerOrder::GBRG => 2,
            BayerOrder::BGGR => 3,
        };
        self.raw = Some(Pool::import(&self.gpu, buffers, f, phase, self.output.as_ref())?);
        self.crop = None;
        Ok(())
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
            meter: params.meter,
            processed: src.code == PROCESSED,
        };
        let slot = self.pending.front().map_or(0, |p| 1 - p.slot);
        let sync = self.slots[slot].submit(&self.gpu, frame)?;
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
