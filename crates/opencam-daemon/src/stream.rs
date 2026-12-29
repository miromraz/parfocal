//! One camera from sensor to finished picture: CAMSS, the Vulkan ISP and the 3A loop.

use crate::{CameraStream, Mode};
use opencam_3a::{ControlLoop, Exposure, Manual, SensorRange, Settings, Tuning};
use opencam_discovery::{Camera, MediaGraph};
use opencam_pipeline::{
    camss::{CamssBackend, CamssDevice},
    FrameControls, PipelineBackend, SensorState, StreamConfig, StreamUse,
};
use opencam_softisp::{output_format, Demosaic, IspParams, SoftIsp, VulkanIsp, ARGB8888, NV12, YUYV};
use opencam_v4l2::{DmaBuf, Frame, Rect};
use std::{
    cell::RefCell,
    collections::VecDeque,
    io,
    os::fd::BorrowedFd,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

const RAW_BUFFERS: u32 = 4;
/// Two in the ISP, one on screen, and the rest for apps that hold on to frames.
const OUTPUT_BUFFERS: u32 = 8;
/// Usual and longest frame time.
const FRAME_NS: (f64, f64) = (1e9 / 30.0, 1e9 / 15.0);
/// Without a frame for this long, the stream is restarted.
const STALLED: Duration = Duration::from_secs(2);
const RESTARTS: u32 = 3;

/// Opens the media device when the first camera starts and closes it after the last one.
#[derive(Debug)]
pub struct SharedDevice {
    path: PathBuf,
    open: RefCell<Weak<CamssDevice>>,
}

impl SharedDevice {
    pub fn new(path: PathBuf) -> Rc<Self> {
        Rc::new(Self { path, open: RefCell::default() })
    }

    fn get(&self) -> io::Result<Arc<CamssDevice>> {
        if let Some(device) = self.open.borrow().upgrade() {
            return Ok(device);
        }
        let device = CamssDevice::open(&self.path).map_err(io::Error::other)?;
        *self.open.borrow_mut() = Arc::downgrade(&device);
        Ok(device)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finished {
    pub buffer: u32,
    pub sequence: u32,
    pub timestamp_ns: i64,
}

/// What the automatic control currently does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Status {
    pub exposure_us: f64,
    /// Sensor and ISP together.
    pub gain: f32,
    pub white_balance: [f32; 3],
    pub focus: Option<i32>,
    pub gpu_ms: Option<f64>,
}

/// A camera that needs the software ISP.
pub struct SoftIspCamera {
    device: Rc<SharedDevice>,
    graph: Rc<MediaGraph>,
    camera: Camera,
    tuning: Option<Tuning>,
    manual: Manual,
    /// Exposure of the last stream, a good start for the next one.
    exposure: Option<Exposure>,
    running: Option<Running>,
}

struct Running {
    mode: Mode,
    capture: CamssBackend,
    isp: VulkanIsp,
    control: ControlLoop,
    line_ns: f64,
    outputs: Vec<DmaBuf>,
    /// Output buffers that neither the ISP nor a client uses.
    free: VecDeque<u32>,
    /// Frames in the ISP with their output buffers, oldest first.
    processing: VecDeque<(Frame, u32)>,
    last_frame: Instant,
    restarts: u32,
}

impl SoftIspCamera {
    pub fn new(device: Rc<SharedDevice>, graph: Rc<MediaGraph>, camera: Camera, tuning: Option<Tuning>) -> Self {
        Self { device, graph, camera, tuning, manual: Manual::default(), exposure: None, running: None }
    }

    pub fn manual(&self) -> Manual {
        self.manual
    }

    pub fn set_manual(&mut self, manual: Manual) {
        self.manual = manual;
        if let Some(r) = &mut self.running {
            r.control.set_manual(manual);
        }
    }

    /// `None` while the camera is off.
    pub fn status(&self) -> Option<Status> {
        let r = self.running.as_ref()?;
        let e = r.control.exposure();
        Some(Status {
            exposure_us: f64::from(e.lines) * r.line_ns / 1000.0,
            gain: e.gain,
            white_balance: r.control.white_balance(),
            focus: r.control.focus(),
            gpu_ms: r.isp.last_gpu_ms(),
        })
    }

    pub fn trigger_focus(&mut self) {
        if let Some(r) = &mut self.running {
            r.control.trigger_focus();
        }
    }

    /// Wait for any of these to become readable, then call `process`.
    pub fn poll_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.running.iter().flat_map(|r| [r.capture.poll_fd(), r.isp.poll_fd()]).flatten()
    }

    /// Move frames along. Also call it about once per second without events, so that it
    /// can notice a stalled sensor. After an error the stream has to be stopped.
    pub fn process(&mut self) -> io::Result<Vec<Finished>> {
        let Some(r) = &mut self.running else { return Ok(vec![]) };
        let mut finished = vec![];
        let failure = match r.advance(self.tuning.as_ref(), &mut finished) {
            Ok(()) if r.last_frame.elapsed() < STALLED => return Ok(finished),
            Ok(()) => io::Error::new(io::ErrorKind::TimedOut, "the sensor sends no frames"),
            Err(e) => e,
        };
        if r.restarts == RESTARTS {
            return Err(failure);
        }
        // Clients keep their buffers. Only capture starts over, from powered-down hardware.
        eprintln!("{}: {failure}, restarting", self.camera.id);
        r.restarts += 1;
        self.restart()?;
        Ok(finished)
    }

    fn restart(&mut self) -> io::Result<()> {
        let Some(mut r) = self.running.take() else { return Ok(()) };
        self.exposure = Some(r.control.exposure());
        // The GPU must not touch raw buffers that are about to go away.
        r.drain()?;
        r.capture.teardown().map_err(io::Error::other)?;
        (r.control, r.line_ns) = capture(&mut r.capture, &mut r.isp, self, r.mode)?;
        r.last_frame = Instant::now();
        self.running = Some(r);
        Ok(())
    }
}

/// Configure and start capture, and point the ISP at the new raw buffers.
fn capture(
    backend: &mut CamssBackend,
    isp: &mut VulkanIsp,
    camera: &SoftIspCamera,
    mode: Mode,
) -> io::Result<(ControlLoop, f64)> {
    let min_size = (mode.format.width, mode.format.height);
    let config = backend
        .configure_streams(&camera.graph, &camera.camera, StreamUse::Preview { min_size })
        .map_err(io::Error::other)?;
    let bayer = config.bayer.ok_or_else(|| io::Error::other("the backend does not deliver raw frames"))?;
    let state = backend.sensor_state().map_err(io::Error::other)?;
    let range = sensor_range(&config, &state).ok_or_else(|| io::Error::other("the sensor timing is unknown"))?;
    let mut control = ControlLoop::new(range, camera.tuning.as_ref(), FRAME_NS, camera.exposure)
        .ok_or_else(|| io::Error::other("the sensor's control ranges make no sense"))?;
    control.set_manual(camera.manual);

    let buffers = backend.allocate_dmabufs(RAW_BUFFERS).map_err(io::Error::other)?;
    let count = buffers.len() as u32;
    isp.import_raw(buffers, config.format, bayer)?;
    isp.set_crop(Some(centre(config.format.width, config.format.height, min_size)))?;
    isp.set_lens_shading(camera.tuning.as_ref().and_then(|t| t.lens_shading.as_ref()))?;
    backend.set_controls(&controls(control.initial())).map_err(io::Error::other)?;
    for index in 0..count {
        backend.queue_request(index, &FrameControls::default()).map_err(io::Error::other)?;
    }
    backend.start().map_err(io::Error::other)?;
    Ok((control, range.line_ns))
}

fn sensor_range(config: &StreamConfig, state: &SensorState) -> Option<SensorRange> {
    let height = config.format.height;
    let frame = i32::try_from(height).ok()?.checked_add(state.vblank.value)?;
    Some(SensorRange {
        height,
        line_ns: config.sensor?.line_ns,
        min_exposure_lines: state.exposure_lines.min,
        exposure_margin: frame.checked_sub(state.exposure_lines.max)?,
        vblank: (state.vblank.min, state.vblank.max),
        gain_code: (state.analogue_gain.min, state.analogue_gain.max),
        focus: state.focus.map(|f| (f.min, f.max, f.default)),
    })
}

fn controls(s: Settings) -> FrameControls {
    FrameControls {
        exposure_lines: Some(s.exposure_lines),
        analogue_gain: Some(s.gain_code),
        digital_gain: None, // The ISP does this without the sensor's delay.
        vblank: Some(s.vblank),
        focus: s.focus,
    }
}

/// Picture sizes to offer for a sensor with these raw sizes, the usual ones first.
pub fn output_modes(raw: &[(u32, u32)]) -> Vec<Mode> {
    // Every width is a multiple of 64, which GPUs want for lines in shared memory.
    const COMMON: [(u32, u32); 5] = [(1920, 1080), (1280, 720), (1600, 1200), (1280, 960), (640, 480)];
    // Larger readouts only add noise and take a third of a second in the ISP.
    const MAX_PIXELS: u32 = 20_000_000;
    let fits = |&(w, h): &(u32, u32)| raw.iter().any(|r| r.0 >= w && r.1 >= h);
    let largest = raw.iter().filter(|r| r.0.saturating_mul(r.1) <= MAX_PIXELS).max_by_key(|r| r.0 * r.1);
    let still = largest.map(|&(w, h)| (w & !63, (h * (w & !63) / w) & !1)).filter(|s| !COMMON.contains(s));
    let sizes = COMMON.into_iter().filter(fits).map(|size| (size, 30)).chain(still.map(|size| (size, 15)));
    sizes
        .flat_map(|((width, height), fps)| {
            [NV12, YUYV, ARGB8888].into_iter().filter_map(move |fourcc| {
                Some(Mode { format: output_format(width, height, fourcc).ok()?, fps: (fps, 1) })
            })
        })
        .collect()
}

/// The largest centred part of an image that has the shape of `target`.
fn centre(width: u32, height: u32, target: (u32, u32)) -> Rect {
    let (w, h, tw, th) = (u64::from(width), u64::from(height), u64::from(target.0), u64::from(target.1));
    let (cut_w, cut_h) = if w * th > h * tw { (h * tw / th, h) } else { (w, w * th / tw) };
    let (cut_w, cut_h) = (cut_w as u32 & !1, cut_h as u32 & !1);
    Rect { left: ((width - cut_w) / 2) as i32, top: ((height - cut_h) / 2) as i32, width: cut_w, height: cut_h }
}

impl Running {
    fn advance(&mut self, tuning: Option<&Tuning>, finished: &mut Vec<Finished>) -> io::Result<()> {
        self.collect(finished)?;
        while let Some(frame) = self.capture.handle_frame_done().map_err(io::Error::other)? {
            self.last_frame = Instant::now();
            // First, because the sensor's delay counts from here.
            if let Some(settings) = self.control.frame_done(frame.sequence) {
                self.capture.set_controls(&controls(settings)).map_err(io::Error::other)?;
            }
            // Skip frames while clients hold every buffer or the GPU is behind.
            let output = if frame.corrupt || self.processing.len() == 2 { None } else { self.free.pop_front() };
            let Some(output) = output else {
                self.requeue(frame)?;
                continue;
            };
            let p = self.control.processing(frame.sequence);
            let full_scale = |t: &Tuning| t.black_level.map(|b| f32::from(b) / ((1u32 << t.bit_depth) - 1) as f32);
            let params = IspParams {
                black_level: tuning.map_or([0.0; 4], full_scale),
                digital_gain: p.digital_gain,
                white_balance: p.white_balance,
                colour_matrix: p.colour_matrix,
                demosaic: Demosaic::Bilinear,
            };
            self.isp.submit(frame.sequence, frame.index, output, &params)?;
            self.processing.push_back((frame, output));
        }
        self.collect(finished)
    }

    /// Take finished frames from the ISP.
    fn collect(&mut self, finished: &mut Vec<Finished>) -> io::Result<()> {
        while let Some(stats) = self.isp.finish()? {
            let (frame, buffer) =
                self.processing.pop_front().ok_or_else(|| io::Error::other("the ISP finished an unknown frame"))?;
            self.control.measured(&stats);
            self.requeue(frame)?;
            self.restarts = 0;
            finished.push(Finished { buffer, sequence: frame.sequence, timestamp_ns: frame.timestamp_ns });
        }
        Ok(())
    }

    fn requeue(&mut self, frame: Frame) -> io::Result<()> {
        self.capture.queue_request(frame.index, &FrameControls::default()).map_err(io::Error::other)?;
        Ok(())
    }

    /// Wait for the ISP and drop its results.
    fn drain(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !self.processing.is_empty() {
            if self.isp.finish()?.is_some() {
                self.free.extend(self.processing.pop_front().map(|(_, output)| output));
            } else if Instant::now() > deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the GPU does not finish"));
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }
}

impl CameraStream for SoftIspCamera {
    fn start(&mut self, mode: Mode) -> io::Result<()> {
        self.stop();
        let mut isp = VulkanIsp::new()?;
        let outputs = isp.allocate_output(OUTPUT_BUFFERS, mode.format)?;
        let mut backend = CamssBackend::new(self.device.get()?);
        // Some power supplies need a moment after the previous stream. The first attempt
        // has closed every device again before the second one starts.
        let (control, line_ns) = capture(&mut backend, &mut isp, self, mode).or_else(|e| {
            eprintln!("{}: {e}, trying again", self.camera.id);
            backend.teardown().map_err(io::Error::other)?;
            std::thread::sleep(Duration::from_millis(100));
            capture(&mut backend, &mut isp, self, mode)
        })?;
        self.running = Some(Running {
            mode,
            capture: backend,
            isp,
            control,
            line_ns,
            free: (0..outputs.len() as u32).collect(),
            outputs,
            processing: VecDeque::new(),
            last_frame: Instant::now(),
            restarts: 0,
        });
        Ok(())
    }

    fn buffers(&self) -> &[DmaBuf] {
        self.running.as_ref().map_or(&[], |r| &r.outputs)
    }

    fn release(&mut self, buffer: u32) -> io::Result<()> {
        let Some(r) = &mut self.running else { return Ok(()) };
        let known = (buffer as usize) < r.outputs.len() && !r.processing.iter().any(|p| p.1 == buffer);
        if !known || r.free.contains(&buffer) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a client returned a buffer it does not have"));
        }
        r.free.push_back(buffer);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(mut r) = self.running.take() {
            self.exposure = Some(r.control.exposure());
            // The ISP waits for its work when dropped, before the raw buffers go away.
            if let Err(e) = r.drain().and_then(|()| r.capture.teardown().map_err(io::Error::other)) {
                eprintln!("{}: while stopping: {e}", self.camera.id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offered_sizes_fit_the_sensor() {
        let sizes = |raw: &[(u32, u32)]| -> Vec<_> {
            output_modes(raw).iter().step_by(3).map(|m| (m.format.width, m.format.height)).collect()
        };
        let s5kgw1p = sizes(&[(4624, 3468), (2000, 1128), (9248, 6936)]);
        assert_eq!(s5kgw1p, [(1920, 1080), (1280, 720), (1600, 1200), (1280, 960), (640, 480), (4608, 3456)]);
        assert_eq!(sizes(&[(1296, 972)]), [(1280, 720), (1280, 960), (640, 480)]);
        assert_eq!(sizes(&[]), []);
    }

    #[test]
    fn crop_keeps_the_shape_and_the_centre() {
        let crop = |w, h, target| {
            let r = centre(w, h, target);
            (r.left, r.top, r.width, r.height)
        };
        assert_eq!(crop(2016, 1512, (1280, 960)), (0, 0, 2016, 1512));
        assert_eq!(crop(2016, 1512, (1280, 720)), (0, 189, 2016, 1134));
        assert_eq!(crop(2000, 1128, (1280, 960)), (248, 0, 1504, 1128));
    }
}
