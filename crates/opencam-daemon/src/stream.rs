//! One camera from sensor to finished picture: CAMSS, the Vulkan ISP and the 3A loop.

use crate::{CameraStream, Controls, Mode, Part, SAME_APP};
use opencam_3a::{ControlLoop, Exposure, FocusState, Manual, Processing, Reached, SensorRange, Settings, Tuning};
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
/// 1080p in the steps of 16 lines that video encoders work in. Recorders ask for it, and
/// they need a steady frame rate.
const VIDEO: (u32, u32) = (1920, 1088);
/// The ISP cannot measure less than this.
const METER: (u32, u32) = (32, 32);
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
    /// `None` without automatic focus.
    pub focus_state: Option<FocusState>,
    pub gpu_ms: Option<f64>,
}

/// A camera that needs the software ISP.
pub struct SoftIspCamera {
    device: Rc<SharedDevice>,
    graph: Arc<MediaGraph>,
    camera: Camera,
    tuning: Option<Tuning>,
    manual: Manual,
    controls: Controls,
    /// The largest raw size, which gives the shape of the coordinates in `controls`.
    area: (u32, u32),
    /// What the last stream found out and its line time, a good start for the next one.
    reached: Option<(Reached, f64)>,
    stopped: Option<Instant>,
    /// The last exposure was a choice of an app or the user.
    manual_exposure: bool,
    /// A focus request that came while no control loop was there.
    focus_wanted: bool,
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
    /// Width and height of the raw image.
    raw: (u32, u32),
    /// The part of it to show, and the part to measure instead of all that.
    aim: Option<(Rect, Option<Rect>)>,
    /// Bytes of a complete raw image.
    size: u32,
}

impl SoftIspCamera {
    /// `area` is the largest raw size.
    pub fn new(
        device: Rc<SharedDevice>,
        graph: Arc<MediaGraph>,
        camera: Camera,
        tuning: Option<Tuning>,
        area: (u32, u32),
    ) -> Self {
        Self {
            device,
            graph,
            camera,
            tuning,
            manual: Manual::default(),
            controls: Controls::default(),
            area,
            reached: None,
            stopped: None,
            manual_exposure: false,
            focus_wanted: false,
            running: None,
            leaving: None,
        }
    }

    pub fn manual(&self) -> Manual {
        self.manual
    }

    pub fn set_manual(&mut self, manual: Manual) {
        self.manual = manual;
        let all = self.wanted();
        if let Some(r) = &mut self.running {
            r.control(|c| c.set_manual(all));
        }
    }

    fn wanted(&self) -> Manual {
        merge(self.manual, self.controls)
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
            focus_state: started.control.focus_state().filter(|_| used.focus.is_some()),
            gpu_ms: isp.last_gpu_ms(),
        })
    }

    pub fn trigger_focus(&mut self) {
        match self.running.as_mut().and_then(|r| r.parts.as_mut()) {
            Some(parts) => parts.started.control.trigger_focus(),
            None => {
                self.focus_wanted = true;
                // Whatever happens to that request, an older result no longer fits.
                if let Some((reached, _)) = &mut self.reached {
                    reached.focus = None;
                }
            }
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
            self.aim()?;
            let all = self.wanted();
            let Some(r) = &mut self.running else { return Ok(vec![]) };
            r.control(|c| c.set_manual(all));
            if mem::take(&mut self.focus_wanted) {
                r.control(ControlLoop::trigger_focus);
            }
        }
        let Some(r) = &mut self.running else { return Ok(vec![]) };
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
            self.reached = Some((started.control.reached(), started.line_ns));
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

    /// Point the ISP at the part of the raw image that the app wants.
    fn aim(&mut self) -> io::Result<()> {
        let Some(Running { mode, parts: Some(Parts { isp, started, .. }), .. }) = &mut self.running else {
            return Ok(());
        };
        let (raw, target) = (started.raw, (mode.format.width, mode.format.height));
        let shown = view(self.controls.crop, raw, target);
        let app = view(self.controls.crop, self.area, target);
        let aim = Some((shown, self.controls.window.map(|w| meter(w, (app, self.area), (shown, raw)))));
        if started.aim == aim {
            return Ok(());
        }
        started.aim = aim;
        started.control.view_changed();
        isp.set_crop(Some(shown))
    }

    fn job(&self, mode: Mode, cancelled: Arc<AtomicBool>) -> Job {
        Job {
            graph: self.graph.clone(),
            camera: self.camera.clone(),
            tuning: self.tuning.clone(),
            manual: self.wanted(),
            reached: self.reached,
            mode,
            cancelled,
        }
    }
}

/// The user's settings, and those of the app where the user has none.
fn merge(user: Manual, app: Controls) -> Manual {
    // Over D-Bus, one manual value freezes the other, also for apps.
    let frozen = user.exposure_us.is_some() || user.gain.is_some();
    let (exposure_us, gain) = if frozen { (user.exposure_us, user.gain) } else { (app.exposure_us, app.gain) };
    let compensation = Some(user.exposure_compensation).filter(|v| *v != 0.0);
    Manual {
        exposure_us,
        gain,
        exposure_compensation: compensation.unwrap_or(app.exposure_compensation),
        lock_time: frozen || app.lock_time,
        lock_gain: frozen || app.lock_gain,
        spot: app.window.is_some(),
        focus_once: app.focus_once,
        ..user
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
    reached: Option<(Reached, f64)>,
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
    let start = job.reached.map(|(r, line_ns)| {
        let lines = (f64::from(r.exposure.lines) * line_ns / range.line_ns) as u32;
        Reached { exposure: Exposure { lines, ..r.exposure }, ..r }
    });
    let slowest = if min_size == VIDEO { frame_ns } else { SLOW_FRAME_NS.max(frame_ns) };
    let mut control = ControlLoop::new(range, job.tuning.as_ref(), (frame_ns, slowest), start)
        .ok_or_else(|| io::Error::other("the sensor's control ranges make no sense"))?;
    control.set_manual(job.manual);

    let buffers = backend.allocate_dmabufs(RAW_BUFFERS).map_err(io::Error::other)?;
    let count = buffers.len() as u32;
    isp.import_raw(buffers, config.format, bayer)?;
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
    let raw = (config.format.width, config.format.height);
    Ok(Started { control, line_ns: range.line_ns, raw, aim: None, size })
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

/// The raw size for still pictures.
pub fn largest(raw: &[(u32, u32)]) -> Option<(u32, u32)> {
    // Larger readouts only add noise and take a third of a second in the ISP.
    const MAX_PIXELS: u32 = 20_000_000;
    raw.iter().copied().filter(|r| (1..=MAX_PIXELS).contains(&r.0.saturating_mul(r.1))).max_by_key(|r| r.0 * r.1)
}

/// Picture sizes to offer for a sensor with these raw sizes, the usual ones first.
pub fn output_modes(raw: &[(u32, u32)]) -> Vec<Mode> {
    // Every width is a multiple of 64, which GPUs want for lines in shared memory.
    const COMMON: [(u32, u32); 6] = [(1920, 1080), VIDEO, (1280, 720), (1600, 1200), (1280, 960), (640, 480)];
    let fits = |&(w, h): &(u32, u32)| raw.iter().any(|r| r.0 >= w && r.1 >= h);
    let still = largest(raw).map(|(w, h)| (w & !63, (h * (w & !63) / w) & !1)).filter(|s| !COMMON.contains(s));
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

/// `part` of an image, not below `min`, moved as needed to be inside. It grows on all sides.
fn pixels(part: Part, (width, height): (u32, u32), min: (u32, u32)) -> Rect {
    let span = |start: f64, given: f64, all: u32, min: u32| {
        let length = ((given * f64::from(all)).round() as u32).max(min).min(all) & !1;
        let middle = (start + given / 2.0) * f64::from(all);
        (((middle - f64::from(length) / 2.0).round().max(0.0) as u32).min(all - length), length)
    };
    let (left, width) = span(part[0], part[2], width, min.0);
    let (top, height) = span(part[1], part[3], height, min.1);
    Rect { left: left as i32, top: top as i32, width, height }
}

/// `r` moved into `outer`, and cut only if it is larger.
fn inside(r: Rect, outer: Rect) -> Rect {
    let (width, height) = (r.width.min(outer.width), r.height.min(outer.height));
    Rect {
        left: r.left.clamp(outer.left, outer.left + (outer.width - width) as i32),
        top: r.top.clamp(outer.top, outer.top + (outer.height - height) as i32),
        width,
        height,
    }
}

/// The part of the raw image that fills an output of size `target`.
fn view(crop: Option<Part>, raw: (u32, u32), target: (u32, u32)) -> Rect {
    // The ISP enlarges up to 16 times.
    let least = (target.0.div_ceil(15), target.1.div_ceil(15));
    let part = pixels(crop.unwrap_or([0.0, 0.0, 1.0, 1.0]), raw, least);
    let cut = centre(part.width, part.height, target);
    Rect { left: part.left + cut.left, top: part.top + cut.top, ..cut }
}

/// Where to measure in the raw image for a window that an app chose. The app shows `app`, a
/// part of the largest raw size, and measures its windows there. This readout can have
/// another shape and show less of the scene, but its part `shown` fills the same picture.
fn meter(window: Part, (app, area): (Rect, (u32, u32)), (shown, raw): (Rect, (u32, u32))) -> Rect {
    let side = |start: f64, length: f64, area: u32, app: (i32, u32), shown: (i32, u32), raw: u32| {
        let scale = f64::from(shown.1) / f64::from(app.1);
        let start = f64::from(shown.0) + (start * f64::from(area) - f64::from(app.0)) * scale;
        (start / f64::from(raw), length * f64::from(area) * scale / f64::from(raw))
    };
    let (x, w) = side(window[0], window[2], area.0, (app.left, app.width), (shown.left, shown.width), raw.0);
    let (y, h) = side(window[1], window[3], area.1, (app.top, app.height), (shown.top, shown.height), raw.1);
    inside(pixels([x, y, w, h], raw, METER), shown)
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
                meter: started.aim.and_then(|(_, meter)| meter),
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

    /// Close the hardware. Returns what the control loop found out and the line time.
    fn close(self) -> (Option<(Reached, f64)>, io::Result<()>) {
        let Some(Parts { isp, mut capture, started }) = self.parts else { return (None, Ok(())) };
        let stopped = capture.teardown().map_err(io::Error::other);
        if !self.processing.is_empty() {
            // The ISP waits for its work when it is dropped, forever if the GPU hangs. It
            // holds on to all buffers of that work.
            let _ = thread::Builder::new().name("opencam-gpu".into()).spawn(move || drop(isp));
        }
        (Some((started.control.reached(), started.line_ns)), stopped)
    }
}

fn requeue(capture: &mut impl PipelineBackend, frame: &Frame) -> io::Result<()> {
    capture.queue_request(frame.index, &FrameControls::default()).map_err(io::Error::other)?;
    Ok(())
}

impl CameraStream for SoftIspCamera {
    fn start(&mut self, mode: Mode) -> io::Result<()> {
        self.stop();
        // Later, the scene is another one, but the light may be the same.
        if self.stopped.is_some_and(|at| at.elapsed() > SAME_APP) {
            let automatic = self.reached.filter(|_| !self.manual_exposure);
            self.reached = automatic.map(|(r, line_ns)| (r.exposure.into(), line_ns));
        }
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

    fn control(&mut self, controls: Controls, focus: bool) {
        self.controls = controls;
        self.set_manual(self.manual);
        if let Err(e) = self.aim() {
            eprintln!("{}: zoom: {e}", self.camera.id);
        }
        if focus {
            self.trigger_focus();
        }
    }

    fn stop(&mut self) {
        let Some(mut r) = self.running.take() else { return };
        (self.stopped, self.focus_wanted) = (Some(Instant::now()), false);
        let used = self.wanted();
        self.manual_exposure = used.exposure_us.is_some() || used.gain.is_some();
        r.cancelled.store(true, Ordering::Relaxed);
        if let Some(worker) = r.worker.take() {
            // The driver can take two seconds to return. Dropping what the start made
            // closes the hardware.
            let wait = move || drop(worker.join());
            self.leaving = thread::Builder::new().name("opencam-stop".into()).spawn(wait).ok();
            return;
        }
        let drained = r.drain();
        let (reached, stopped) = r.close();
        self.reached = reached.or(self.reached);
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
        assert_eq!(s5kgw1p, [(1920, 1080), VIDEO, (1280, 720), (1600, 1200), (1280, 960), (640, 480), (4608, 3456)]);
        assert_eq!(sizes(&[(1296, 972)]), [(1280, 720), (1280, 960), (640, 480)]);
        assert_eq!(sizes(&[]), []);
        assert_eq!(sizes(&[(0, 480), (640, 0)]), []);
    }

    #[test]
    fn the_user_wins_over_apps() {
        let app = Controls { gain: Some(8.0), lock_gain: true, exposure_compensation: 1.0, ..Default::default() };
        let one_axis = merge(Manual::default(), app);
        assert_eq!((one_axis.gain, one_axis.lock_gain, one_axis.lock_time), (Some(8.0), true, false));
        let user = Manual { exposure_us: Some(5000), ..Default::default() };
        let frozen = merge(user, app);
        assert_eq!((frozen.exposure_us, frozen.gain), (Some(5000), None));
        assert!(frozen.lock_time && frozen.lock_gain);
    }

    #[test]
    fn zoom_stays_inside_the_raw_image() {
        let raw = (4624, 3468);
        let whole = view(None, raw, (1920, 1080));
        assert_eq!((whole.left, whole.width, whole.height), (0, 4624, 2600));
        let twice = view(Some([0.25, 0.25, 0.5, 0.5]), raw, (1920, 1080));
        assert_eq!((twice.width, twice.height), (2312, 1300));
        assert!((twice.left + 1156 - 2312).abs() <= 2 && (twice.top + 650 - 1734).abs() <= 2, "{twice:?}");
        // Whatever an app asks for, the ISP must accept it.
        for part in [[0.0, 0.0, 1e-9, 1e-9], [0.99, 0.99, 0.5, 0.5], [7.0, 7.0, 9.0, 9.0], [1.0, 0.0, 1e-9, 9.0]] {
            for (w, h) in [(4608, 3456), (1920, 1088), (640, 480)] {
                let r = view(Some(part), raw, (w, h));
                assert!(r.left >= 0 && r.left as u32 + r.width <= raw.0, "{part:?} {r:?}");
                assert!(r.top >= 0 && r.top as u32 + r.height <= raw.1, "{part:?} {r:?}");
                assert!(r.width * 16 >= w && r.height * 16 >= h, "{part:?} {r:?}");
            }
        }
    }

    #[test]
    fn a_tapped_spot_is_measurable_everywhere_in_the_picture() {
        let raw = (2312, 1734);
        for (w, h) in [(1920, 1088), (1280, 960)] {
            let shown = view(Some([0.45, 0.45, 0.1, 0.1]), raw, (w, h));
            for at in [0.0, 0.45, 0.545, 1.0] {
                let r = meter([at, at, 0.01, 0.01], (shown, raw), (shown, raw));
                assert!(r.width >= 32 && r.height >= 32, "{r:?}");
                assert!(r.left >= shown.left && r.top >= shown.top, "{r:?} in {shown:?}");
                assert!(r.left + r.width as i32 <= shown.left + shown.width as i32, "{r:?} in {shown:?}");
                assert!(r.top + r.height as i32 <= shown.top + shown.height as i32, "{r:?} in {shown:?}");
            }
        }
    }

    #[test]
    fn a_tap_is_measured_where_the_picture_shows_it() {
        // The Galaxy A52 records from a readout with another shape than its largest one.
        let (area, raw, target) = ((4624, 3468), (2000, 1128), (1920, 1088));
        for zoom in [1.0, 2.0, 10.0] {
            let crop = Some([0.5 - 0.5 / zoom, 0.5 - 0.5 / zoom, 1.0 / zoom, 1.0 / zoom]);
            let (app, shown) = (view(crop, area, target), view(crop, raw, target));
            // Fractions of the visible picture.
            for (x, y) in [(0.5, 0.5), (0.1, 0.05), (0.8, 0.95)] {
                let at = |start: i32, length: u32, f: f64| f64::from(start) + f64::from(length) * f;
                let size = 390.0 / zoom;
                let left = at(app.left, app.width, x) - size / 2.0;
                let top = at(app.top, app.height, y) - size / 2.0;
                let (w, h) = (f64::from(area.0), f64::from(area.1));
                let r = meter([left / w, top / h, size / w, size / h], (app, area), (shown, raw));
                let clamped = |v: f64, start: i32, length: u32, own: u32| {
                    v.clamp(f64::from(start) + f64::from(own) / 2.0, at(start, length, 1.0) - f64::from(own) / 2.0)
                };
                let want_x = clamped(at(shown.left, shown.width, x), shown.left, shown.width, r.width);
                let want_y = clamped(at(shown.top, shown.height, y), shown.top, shown.height, r.height);
                let (got_x, got_y) = (at(r.left, r.width, 0.5), at(r.top, r.height, 0.5));
                assert!((got_x - want_x).abs() <= 2.0 && (got_y - want_y).abs() <= 2.0, "{zoom} {x} {y}: {r:?}");
                assert!(r.width.abs_diff(r.height) <= 4, "{r:?} is not square");
            }
        }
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
                    raw: (1920, 1080),
                    aim: None,
                    size: 100,
                },
            }),
            worker: None,
            cancelled: Arc::default(),
            outputs: vec![],
            free: (0..OUTPUT_BUFFERS).collect(),
            processing: VecDeque::new(),
            used: None,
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
