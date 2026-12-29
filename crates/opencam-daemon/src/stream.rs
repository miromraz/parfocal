//! One camera from sensor to finished picture: CAMSS, the Vulkan ISP and the 3A loop.

use crate::{CameraStream, Mode};
use opencam_3a::{ControlLoop, Exposure, Manual, Processing, SensorRange, Settings, Tuning};
use opencam_discovery::{Camera, MediaGraph};
use opencam_pipeline::{
    camss::{CamssBackend, CamssDevice},
    Error, FrameControls, PipelineBackend, SensorState, StreamConfig, StreamUse,
};
use opencam_softisp::{output_format, Demosaic, IspParams, SoftIsp, VulkanIsp, ARGB8888, NV12, YUYV};
use opencam_v4l2::{DmaBuf, Frame, Rect};
use std::{
    cell::RefCell,
    collections::VecDeque,
    io, mem,
    os::fd::BorrowedFd,
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const RAW_BUFFERS: u32 = 4;
/// Two in the ISP, one on screen, and the rest for apps that hold on to frames.
const OUTPUT_BUFFERS: u32 = 8;
/// In the dark, frames may take this long.
const SLOW_FRAME_NS: f64 = 1e9 / 15.0;
/// Without a good frame for this long, the stream is restarted.
const STALLED: Duration = Duration::from_secs(2);
/// The GPU needs a tenth of this for the largest picture.
const GPU_STUCK: Duration = Duration::from_secs(1);
/// Frames in the ISP at once.
const PROCESSING: usize = 2;
const RESTARTS: u32 = 3;
/// A camera that was just closed can need this long to let go of shared hardware.
const CLOSING: Duration = Duration::from_millis(2500);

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

/// What the last finished frame was taken with.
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
    graph: Arc<MediaGraph>,
    camera: Camera,
    tuning: Option<Tuning>,
    manual: Manual,
    /// Exposure of the last stream and its line time, a good start for the next one.
    exposure: Option<(Exposure, f64)>,
    running: Option<Running>,
    /// Waits for a start that was cancelled, and closes the hardware after it.
    leaving: Option<JoinHandle<()>>,
}

/// The types are parameters so that tests can make each part fail.
struct Running<C = CamssBackend, I = VulkanIsp> {
    mode: Mode,
    /// `None` while `worker` has them.
    parts: Option<Parts<C, I>>,
    /// Starts capture. That takes two seconds for sensors with a long register list, and
    /// other cameras must go on meanwhile.
    worker: Option<JoinHandle<io::Result<Parts<C, I>>>>,
    cancelled: Arc<AtomicBool>,
    outputs: Vec<DmaBuf>,
    /// Output buffers that neither the ISP nor a client uses.
    free: VecDeque<u32>,
    /// Frames in the ISP, oldest first.
    processing: VecDeque<Submitted>,
    /// How the last finished frame was taken.
    used: Option<Processing>,
    /// A focus request that came while capture was starting.
    focus_wanted: bool,
    last_frame: Instant,
    restarts: u32,
    /// The sensor counts from 0 after a restart. Clients see one continuous count.
    first_sequence: u32,
    next_sequence: u32,
}

struct Submitted {
    frame: Frame,
    output: u32,
    since: Instant,
    used: Processing,
}

struct Parts<C, I> {
    // Before `capture`, because fields drop in this order and the ISP waits for its work.
    isp: I,
    capture: C,
    started: Started,
}

/// What `capture` found out about the stream it started.
struct Started {
    control: ControlLoop,
    line_ns: f64,
    /// Bytes of a complete raw image.
    size: u32,
}

impl SoftIspCamera {
    pub fn new(device: Rc<SharedDevice>, graph: Arc<MediaGraph>, camera: Camera, tuning: Option<Tuning>) -> Self {
        Self { device, graph, camera, tuning, manual: Manual::default(), exposure: None, running: None, leaving: None }
    }

    pub fn manual(&self) -> Manual {
        self.manual
    }

    pub fn set_manual(&mut self, manual: Manual) {
        self.manual = manual;
        if let Some(r) = &mut self.running {
            r.control(|c| c.set_manual(manual));
        }
    }

    /// `None` until the first frame after each start.
    pub fn status(&self) -> Option<Status> {
        let r = self.running.as_ref()?;
        let (Parts { isp, started, .. }, used) = (r.parts.as_ref()?, r.used?);
        Some(Status {
            exposure_us: f64::from(used.exposure.lines) * started.line_ns / 1000.0,
            gain: used.exposure.gain * used.digital_gain,
            white_balance: used.white_balance,
            focus: used.focus,
            gpu_ms: isp.last_gpu_ms(),
        })
    }

    pub fn trigger_focus(&mut self) {
        if let Some(r) = &mut self.running {
            r.focus_wanted = r.parts.is_none();
            r.control(ControlLoop::trigger_focus);
        }
    }

    /// Wait for any of these to become readable, then call `process`.
    pub fn poll_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        let parts = self.running.iter().flat_map(|r| &r.parts);
        parts.flat_map(|p| [p.capture.poll_fd(), p.isp.poll_fd()]).flatten()
    }

    /// Move frames along. Also call it without events, every few hundredths of a second,
    /// because a finished start and a stalled sensor cause none. After an error the stream
    /// has to be stopped.
    pub fn process(&mut self) -> io::Result<Vec<Finished>> {
        let Some(r) = &mut self.running else { return Ok(vec![]) };
        if let Some(worker) = r.worker.take_if(|w| w.is_finished()) {
            r.parts = Some(join(worker)?);
            r.last_frame = Instant::now();
            r.control(|c| c.set_manual(self.manual));
            if mem::take(&mut r.focus_wanted) {
                r.control(ControlLoop::trigger_focus);
            }
        }
        let mut finished = vec![];
        let failure = match r.advance(self.tuning.as_ref(), &mut finished) {
            Ok(()) if r.worker.is_some() || r.last_frame.elapsed() < STALLED => return Ok(finished),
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

    /// Start capture over with powered-down hardware. Clients keep their buffers and see
    /// a short pause.
    pub fn restart(&mut self) -> io::Result<()> {
        let Some(mut r) = self.running.take() else { return Ok(()) };
        // The GPU must not touch raw buffers that are about to go away.
        if let Err(e) = r.drain() {
            // Nobody knows which buffers a stuck GPU still uses, so this stream is over.
            let _ = r.close();
            return Err(e);
        }
        // A restart that still runs is as good as another one.
        if let Some(Parts { isp, mut capture, started }) = r.parts.take() {
            self.exposure = Some((started.control.exposure(), started.line_ns));
            r.first_sequence = r.next_sequence;
            r.used = None;
            let job = self.job(r.mode, r.cancelled.clone());
            r.worker = Some(thread::Builder::new().name("opencam-start".into()).spawn(move || {
                capture.teardown().map_err(io::Error::other)?;
                job.run(isp, capture)
            })?);
        }
        self.running = Some(r);
        Ok(())
    }

    fn job(&self, mode: Mode, cancelled: Arc<AtomicBool>) -> Job {
        Job {
            graph: self.graph.clone(),
            camera: self.camera.clone(),
            tuning: self.tuning.clone(),
            manual: self.manual,
            exposure: self.exposure,
            mode,
            cancelled,
        }
    }
}

fn join<T>(worker: JoinHandle<io::Result<T>>) -> io::Result<T> {
    worker.join().unwrap_or_else(|_| Err(io::Error::other("starting the camera panicked")))
}

/// All that a worker needs to start capture.
struct Job {
    graph: Arc<MediaGraph>,
    camera: Camera,
    tuning: Option<Tuning>,
    manual: Manual,
    exposure: Option<(Exposure, f64)>,
    mode: Mode,
    cancelled: Arc<AtomicBool>,
}

impl Job {
    fn run(self, mut isp: VulkanIsp, mut backend: CamssBackend) -> io::Result<Parts<CamssBackend, VulkanIsp>> {
        let deadline = Instant::now() + CLOSING;
        let mut retried = false;
        loop {
            let e = match capture(&mut backend, &mut isp, &self) {
                Ok(started) => return Ok(Parts { isp, capture: backend, started }),
                Err(e) => e,
            };
            backend.teardown().map_err(io::Error::other)?;
            if self.check().is_err() {
                return Err(e);
            }
            let closing = e.kind() == io::ErrorKind::ResourceBusy && Instant::now() < deadline;
            if !closing {
                if mem::replace(&mut retried, true) {
                    return Err(e);
                }
                eprintln!("{}: {e}, trying again", self.camera.id);
            }
            // Some power supplies need a moment after the previous stream.
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// An error once nobody waits for this start any more.
    fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "closed while starting"));
        }
        Ok(())
    }
}

/// Configure and start capture, and point the ISP at the new raw buffers.
fn capture(backend: &mut CamssBackend, isp: &mut VulkanIsp, job: &Job) -> io::Result<Started> {
    job.check()?;
    let mode = job.mode;
    let min_size = (mode.format.width, mode.format.height);
    let config =
        backend.configure_streams(&job.graph, &job.camera, StreamUse::Preview { min_size }).map_err(|e| match e {
            Error::Busy(_) => io::Error::new(io::ErrorKind::ResourceBusy, e),
            _ => io::Error::other(e),
        })?;
    let bayer = config.bayer.ok_or_else(|| io::Error::other("the backend does not deliver raw frames"))?;
    let state = backend.sensor_state().map_err(io::Error::other)?;
    let range = sensor_range(&config, &state).ok_or_else(|| io::Error::other("the sensor timing is unknown"))?;
    let frame_ns = 1e9 * f64::from(mode.fps.1) / f64::from(mode.fps.0);
    // Another mode can have another line time.
    let start = job
        .exposure
        .map(|(e, line_ns)| Exposure { lines: (f64::from(e.lines) * line_ns / range.line_ns) as u32, gain: e.gain });
    let mut control = ControlLoop::new(range, job.tuning.as_ref(), (frame_ns, SLOW_FRAME_NS.max(frame_ns)), start)
        .ok_or_else(|| io::Error::other("the sensor's control ranges make no sense"))?;
    control.set_manual(job.manual);

    let buffers = backend.allocate_dmabufs(RAW_BUFFERS).map_err(io::Error::other)?;
    let count = buffers.len() as u32;
    isp.import_raw(buffers, config.format, bayer)?;
    isp.set_crop(Some(centre(config.format.width, config.format.height, min_size)))?;
    isp.set_lens_shading(job.tuning.as_ref().and_then(|t| t.lens_shading.as_ref()))?;
    // The last program may have left some digital gain. The driver's default is none.
    let digital_gain = state.digital_gain.map(|g| g.default);
    let initial = control.initial();
    let taken = backend.set_controls(&FrameControls { digital_gain, ..controls(initial) }).map_err(io::Error::other)?;
    control.accepted(settings(&taken, initial));
    for index in 0..count {
        backend.queue_request(index, &FrameControls::default()).map_err(io::Error::other)?;
    }
    // The slowest step, and it cannot be interrupted.
    job.check()?;
    backend.start().map_err(io::Error::other)?;
    let size = config.format.stride * config.format.height;
    Ok(Started { control, line_ns: range.line_ns, size })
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
        exposure_step: state.exposure_lines.step,
        vblank_step: state.vblank.step,
        gain_step: state.analogue_gain.step,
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

/// What the drivers made of `asked`.
fn settings(taken: &FrameControls, asked: Settings) -> Settings {
    Settings {
        vblank: taken.vblank.unwrap_or(asked.vblank),
        exposure_lines: taken.exposure_lines.unwrap_or(asked.exposure_lines),
        gain_code: taken.analogue_gain.unwrap_or(asked.gain_code),
        focus: taken.focus,
    }
}

/// Picture sizes to offer for a sensor with these raw sizes, the usual ones first.
pub fn output_modes(raw: &[(u32, u32)]) -> Vec<Mode> {
    // Every width is a multiple of 64, which GPUs want for lines in shared memory.
    const COMMON: [(u32, u32); 5] = [(1920, 1080), (1280, 720), (1600, 1200), (1280, 960), (640, 480)];
    // Larger readouts only add noise and take a third of a second in the ISP.
    const MAX_PIXELS: u32 = 20_000_000;
    let fits = |&(w, h): &(u32, u32)| raw.iter().any(|r| r.0 >= w && r.1 >= h);
    let largest = raw.iter().filter(|r| (1..=MAX_PIXELS).contains(&r.0.saturating_mul(r.1))).max_by_key(|r| r.0 * r.1);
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

impl<C, I> Running<C, I> {
    /// Change the control loop, unless capture still starts and has none.
    fn control(&mut self, change: impl FnOnce(&mut ControlLoop)) {
        if let Some(parts) = &mut self.parts {
            change(&mut parts.started.control);
        }
    }
}

impl<C: PipelineBackend, I: SoftIsp<Error = io::Error> + Send + 'static> Running<C, I> {
    fn advance(&mut self, tuning: Option<&Tuning>, finished: &mut Vec<Finished>) -> io::Result<()> {
        self.collect(finished)?;
        let Some(Parts { isp, capture, started }) = &mut self.parts else { return Ok(()) };
        if self.processing.front().is_some_and(|p| p.since.elapsed() > GPU_STUCK) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the GPU does not finish"));
        }
        let mut frames = vec![];
        while let Some(frame) = capture.handle_frame_done().map_err(io::Error::other)? {
            frames.push(frame);
        }
        // First, because the sensor's delay counts from the newest frame. Several can wait
        // here when the caller was busy.
        if let Some(asked) = frames.last().and_then(|f| started.control.frame_done(f.sequence)) {
            let taken = capture.set_controls(&controls(asked)).map_err(io::Error::other)?;
            started.control.accepted(settings(&taken, asked));
        }
        let (good, bad): (Vec<_>, Vec<_>) =
            frames.into_iter().partition(|f| !f.corrupt && f.bytes_used >= started.size);
        if !good.is_empty() {
            self.last_frame = Instant::now();
        }
        // Skip the oldest frames while the GPU is behind or clients hold every buffer.
        let room = (PROCESSING - self.processing.len()).min(self.free.len());
        let skip = good.len().saturating_sub(room);
        for frame in bad.iter().chain(&good[..skip]) {
            requeue(capture, frame)?;
        }
        for &frame in &good[skip..] {
            let output = self.free[0];
            let used = started.control.processing(frame.sequence);
            let full_scale = |t: &Tuning| t.black_level.map(|b| f32::from(b) / ((1u32 << t.bit_depth) - 1) as f32);
            let params = IspParams {
                black_level: tuning.map_or([0.0; 4], full_scale),
                digital_gain: used.digital_gain,
                white_balance: used.white_balance,
                colour_matrix: used.colour_matrix,
                demosaic: Demosaic::Bilinear,
            };
            isp.submit(frame.sequence, frame.index, output, &params)?;
            self.free.pop_front();
            self.processing.push_back(Submitted { frame, output, since: Instant::now(), used });
        }
        self.collect(finished)
    }

    /// Take finished frames from the ISP.
    fn collect(&mut self, finished: &mut Vec<Finished>) -> io::Result<()> {
        let Some(Parts { isp, capture, started }) = &mut self.parts else { return Ok(()) };
        while let Some(stats) = isp.finish()? {
            let Submitted { frame, output: buffer, used, .. } =
                self.processing.pop_front().ok_or_else(|| io::Error::other("the ISP finished an unknown frame"))?;
            started.control.measured(&stats, &used);
            self.used = Some(used);
            let sequence = self.first_sequence.wrapping_add(frame.sequence);
            self.next_sequence = sequence.wrapping_add(1);
            // Before `requeue`, which can fail. The picture is good in any case.
            finished.push(Finished { buffer, sequence, timestamp_ns: frame.timestamp_ns });
            requeue(capture, &frame)?;
            self.restarts = 0;
        }
        Ok(())
    }

    /// Wait for the ISP and drop its results.
    fn drain(&mut self) -> io::Result<()> {
        let Some(parts) = &mut self.parts else { return Ok(()) };
        let deadline = Instant::now() + Duration::from_secs(1);
        while !self.processing.is_empty() {
            if parts.isp.finish()?.is_some() {
                self.free.extend(self.processing.pop_front().map(|p| p.output));
            } else if Instant::now() > deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the GPU does not finish"));
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }

    /// Close the hardware. Returns the last exposure and its line time.
    fn close(self) -> (Option<(Exposure, f64)>, io::Result<()>) {
        let Some(Parts { isp, mut capture, started }) = self.parts else { return (None, Ok(())) };
        let stopped = capture.teardown().map_err(io::Error::other);
        if !self.processing.is_empty() {
            // The ISP waits for its work when it is dropped, forever if the GPU hangs. It
            // holds on to all buffers of that work.
            let _ = thread::Builder::new().name("opencam-gpu".into()).spawn(move || drop(isp));
        }
        (Some((started.control.exposure(), started.line_ns)), stopped)
    }
}

fn requeue(capture: &mut impl PipelineBackend, frame: &Frame) -> io::Result<()> {
    capture.queue_request(frame.index, &FrameControls::default()).map_err(io::Error::other)?;
    Ok(())
}

impl CameraStream for SoftIspCamera {
    fn start(&mut self, mode: Mode) -> io::Result<()> {
        self.stop();
        let mut isp = VulkanIsp::new()?;
        let outputs = isp.allocate_output(OUTPUT_BUFFERS, mode.format)?;
        let cancelled = Arc::<AtomicBool>::default();
        let (backend, job) = (CamssBackend::new(self.device.get()?), self.job(mode, cancelled.clone()));
        let leaving = self.leaving.take();
        let worker = thread::Builder::new().name("opencam-start".into()).spawn(move || {
            if let Some(previous) = leaving {
                let _ = previous.join();
            }
            job.run(isp, backend)
        })?;
        self.running = Some(Running {
            mode,
            parts: None,
            worker: Some(worker),
            cancelled,
            free: (0..outputs.len() as u32).collect(),
            outputs,
            processing: VecDeque::new(),
            used: None,
            focus_wanted: false,
            last_frame: Instant::now(),
            restarts: 0,
            first_sequence: 0,
            next_sequence: 0,
        });
        Ok(())
    }

    fn buffers(&self) -> &[DmaBuf] {
        self.running.as_ref().map_or(&[], |r| &r.outputs)
    }

    fn release(&mut self, buffer: u32) -> io::Result<()> {
        let Some(r) = &mut self.running else { return Ok(()) };
        let known = (buffer as usize) < r.outputs.len() && !r.processing.iter().any(|p| p.output == buffer);
        if !known || r.free.contains(&buffer) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a client returned a buffer it does not have"));
        }
        r.free.push_back(buffer);
        Ok(())
    }

    fn stop(&mut self) {
        let Some(mut r) = self.running.take() else { return };
        r.cancelled.store(true, Ordering::Relaxed);
        if let Some(worker) = r.worker.take() {
            // The driver can take two seconds to return. Dropping what the start made
            // closes the hardware.
            let wait = move || drop(worker.join());
            self.leaving = thread::Builder::new().name("opencam-stop".into()).spawn(wait).ok();
            return;
        }
        let drained = r.drain();
        let (exposure, stopped) = r.close();
        self.exposure = exposure.or(self.exposure);
        if let Err(e) = drained.and(stopped) {
            eprintln!("{}: while stopping: {e}", self.camera.id);
        }
    }
}

impl Drop for SoftIspCamera {
    fn drop(&mut self) {
        self.stop();
        // Otherwise the media device stays busy, and at exit its links stay changed.
        if let Some(leaving) = self.leaving.take() {
            let _ = leaving.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencam_3a::FrameStats;
    use opencam_pipeline::ControlTiming;
    use opencam_v4l2::{BayerOrder, PixelFormat};
    use std::sync::mpsc;

    #[test]
    fn offered_sizes_fit_the_sensor() {
        let sizes = |raw: &[(u32, u32)]| -> Vec<_> {
            output_modes(raw).iter().step_by(3).map(|m| (m.format.width, m.format.height)).collect()
        };
        let s5kgw1p = sizes(&[(4624, 3468), (2000, 1128), (9248, 6936)]);
        assert_eq!(s5kgw1p, [(1920, 1080), (1280, 720), (1600, 1200), (1280, 960), (640, 480), (4608, 3456)]);
        assert_eq!(sizes(&[(1296, 972)]), [(1280, 720), (1280, 960), (640, 480)]);
        assert_eq!(sizes(&[]), []);
        assert_eq!(sizes(&[(0, 480), (640, 0)]), []);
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

    #[derive(Default)]
    struct FakeCapture {
        ready: VecDeque<u32>,
        queued: Vec<u32>,
        writes: Vec<FrameControls>,
        fail_queue: bool,
    }

    /// Finishes work only while `works` is set.
    #[derive(Default)]
    struct FakeIsp {
        busy: VecDeque<u32>,
        works: bool,
        fail_submit: bool,
        hang: Hang,
    }

    /// Dropping the ISP waits for this, like for a GPU that hangs.
    #[derive(Default)]
    struct Hang(Option<mpsc::Receiver<()>>);

    impl Drop for Hang {
        fn drop(&mut self) {
            if let Some(hang) = &self.0 {
                let _ = hang.recv();
            }
        }
    }

    impl PipelineBackend for FakeCapture {
        fn match_topology(&self, _: &MediaGraph, _: &Camera) -> bool {
            unreachable!()
        }
        fn configure_streams(
            &mut self,
            _: &MediaGraph,
            _: &Camera,
            _: StreamUse,
        ) -> opencam_pipeline::Result<StreamConfig> {
            unreachable!()
        }
        fn allocate_dmabufs(&mut self, _: u32) -> opencam_pipeline::Result<&[DmaBuf]> {
            unreachable!()
        }
        fn set_controls(&mut self, controls: &FrameControls) -> opencam_pipeline::Result<FrameControls> {
            self.writes.push(*controls);
            Ok(*controls)
        }
        fn queue_request(&mut self, buffer: u32, _: &FrameControls) -> opencam_pipeline::Result<ControlTiming> {
            if self.fail_queue {
                return Err(opencam_pipeline::Error::Unsupported("test".into()));
            }
            self.queued.push(buffer);
            Ok(ControlTiming::Delayed)
        }
        fn sensor_state(&self) -> opencam_pipeline::Result<SensorState> {
            unreachable!()
        }
        fn start(&mut self) -> opencam_pipeline::Result<()> {
            unreachable!()
        }
        fn poll_fd(&self) -> Option<BorrowedFd<'_>> {
            None
        }
        fn handle_frame_done(&mut self) -> opencam_pipeline::Result<Option<Frame>> {
            Ok(self.ready.pop_front().map(|sequence| Frame {
                index: sequence % RAW_BUFFERS,
                sequence,
                timestamp_ns: sequence.into(),
                bytes_used: 100,
                corrupt: false,
            }))
        }
        fn teardown(&mut self) -> opencam_pipeline::Result<()> {
            Ok(())
        }
    }

    impl SoftIsp for FakeIsp {
        type Error = io::Error;
        fn import_raw(&mut self, _: &[DmaBuf], _: PixelFormat, _: BayerOrder) -> io::Result<()> {
            unreachable!()
        }
        fn import_output(&mut self, _: &[DmaBuf], _: PixelFormat) -> io::Result<()> {
            unreachable!()
        }
        fn submit(&mut self, sequence: u32, _: u32, _: u32, _: &IspParams) -> io::Result<()> {
            if self.fail_submit {
                return Err(io::Error::other("test"));
            }
            self.busy.push_back(sequence);
            Ok(())
        }
        fn poll_fd(&self) -> Option<BorrowedFd<'_>> {
            None
        }
        fn finish(&mut self) -> io::Result<Option<FrameStats>> {
            // A black picture, so that the control loop wants more light.
            let stats =
                |sequence| FrameStats { sequence, luma_histogram: vec![1, 0], mean_rgb: [0.0; 3], sharpness: 0.0 };
            Ok(if self.works { self.busy.pop_front().map(stats) } else { None })
        }
    }

    fn running() -> Running<FakeCapture, FakeIsp> {
        let range = SensorRange {
            height: 1080,
            line_ns: 15_000.0,
            min_exposure_lines: 1,
            exposure_margin: 10,
            vblank: (20, 9000),
            gain_code: (0, 0),
            exposure_step: 1,
            vblank_step: 1,
            gain_step: 1,
            focus: None,
        };
        let frame_ns = (1e9 / 30.0, SLOW_FRAME_NS);
        Running {
            mode: output_modes(&[(1920, 1080)])[0],
            parts: Some(Parts {
                isp: FakeIsp { works: true, ..Default::default() },
                capture: FakeCapture::default(),
                started: Started {
                    control: ControlLoop::new(range, None, frame_ns, None).unwrap(),
                    line_ns: range.line_ns,
                    size: 100,
                },
            }),
            worker: None,
            cancelled: Arc::default(),
            outputs: vec![],
            free: (0..OUTPUT_BUFFERS).collect(),
            processing: VecDeque::new(),
            used: None,
            focus_wanted: false,
            last_frame: Instant::now(),
            restarts: 0,
            first_sequence: 0,
            next_sequence: 0,
        }
    }

    fn parts(r: &mut Running<FakeCapture, FakeIsp>) -> &mut Parts<FakeCapture, FakeIsp> {
        r.parts.as_mut().unwrap()
    }

    #[test]
    fn errors_lose_no_output_buffer() {
        let mut r = running();
        let mut finished = vec![];
        parts(&mut r).isp.fail_submit = true;
        parts(&mut r).capture.ready.push_back(0);
        r.advance(None, &mut finished).unwrap_err();
        parts(&mut r).isp.fail_submit = false;
        parts(&mut r).capture.fail_queue = true;
        parts(&mut r).capture.ready.push_back(1);
        r.advance(None, &mut finished).unwrap_err();
        assert_eq!(finished.len(), 1, "the picture was good");
        assert_eq!(r.free.len() + r.processing.len() + finished.len(), OUTPUT_BUFFERS as usize);
    }

    #[test]
    fn a_stuck_gpu_is_an_error_although_the_sensor_runs() {
        let mut r = running();
        parts(&mut r).isp.works = false;
        parts(&mut r).capture.ready.extend(0..2);
        r.advance(None, &mut vec![]).unwrap();
        r.processing[0].since -= GPU_STUCK * 2;
        parts(&mut r).capture.ready.push_back(2);
        assert_eq!(r.advance(None, &mut vec![]).unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_hanging_gpu_does_not_block_closing() {
        let mut r = running();
        let (still_hangs, hang) = mpsc::channel();
        parts(&mut r).isp.works = false;
        parts(&mut r).isp.hang = Hang(Some(hang));
        parts(&mut r).capture.ready.push_back(0);
        r.advance(None, &mut vec![]).unwrap();
        r.drain().unwrap_err();
        // Without its own thread, this would wait for a message that never comes.
        r.close().1.unwrap();
        drop(still_hangs);
    }

    #[test]
    fn a_backlog_gets_one_write_and_keeps_the_newest_frames() {
        let mut r = running();
        let mut finished = vec![];
        parts(&mut r).capture.ready.push_back(0);
        r.advance(None, &mut finished).unwrap();
        parts(&mut r).capture.writes.clear();
        parts(&mut r).capture.ready.extend(1..5);
        r.advance(None, &mut finished).unwrap();
        assert_eq!(parts(&mut r).capture.writes.len(), 1);
        assert_eq!(finished.iter().map(|f| f.sequence).collect::<Vec<_>>(), [0, 3, 4]);
        assert_eq!(parts(&mut r).capture.queued.len(), 5, "every raw buffer went back");
    }
}
