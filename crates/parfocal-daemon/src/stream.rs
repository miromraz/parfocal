//! One camera from sensor to finished picture: raw capture, the 3A loop and the GPU.

use crate::{
    face_service::FACES,
    flash::{Flash, Led, Lighting},
    photos::{self, FrameReply, Order, Photos, Raw, RawReply, Taken, NIGHT_RAWS, RAWS},
    session::{self, Kept, Session},
    CameraStream, Controls, Mode, Part, Reply, SAME_APP,
};
use parfocal_3a::{
    ControlLoop, Decision, Exposure, FocusState, Manual, Processing, Reached, SensorRange, Settings, Touch, Tuning,
};
use parfocal_discovery::{Camera, ControlService, MediaGraph};
use parfocal_pipeline::{
    choice::{Plan, Scene, Wish},
    developer::enough_light,
    CaptureBackend, CaptureDevice, Error, FrameControls, HardwareIspBackend, IspSettings, PipelineBackend, SensorState,
    StreamConfig, StreamUse, WHOLE_WIDTH,
};
use parfocal_softisp::{output_format, Demosaic, IspParams, SoftIsp, VulkanIsp, ARGB8888, NV12, YUYV};
use parfocal_v4l2::{DmaBuf, Frame, PixelFormat, Rect};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{self, Read, Write},
    mem,
    os::{
        fd::BorrowedFd,
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};

const CAPTURE_BUFFERS: u32 = 4;
/// A photo beside a recording keeps the image processors busy for longer than a frame.
const RECORDER_BUFFERS: u32 = 6;
/// At 240 frames per second they last 67 ms.
const SLOW_BUFFERS: u32 = 16;
/// Two in the ISP, one on screen, and the rest for apps that hold on to frames.
const OUTPUT_BUFFERS: u32 = 8;
/// The encoder of the Galaxy A52 holds more pictures in 4K, and at high frame rates they do not
/// last long.
const MORE_BUFFERS: u32 = 16;
/// In the dark, frames may take this long.
const SLOW_FRAME_NS: f64 = 1e9 / 15.0;
/// The longest exposure by hand for the stream's frames in microseconds, as in Samsung's camera.
const BY_HAND_US: f64 = 100_000.0;
pub(crate) const PHOTO_US: u32 = 10_000_000;
/// 1080p in the steps of 16 lines that video encoders work in.
const VIDEO: (u32, u32) = (1920, 1088);
const UHD: (u32, u32) = (3840, 2176);
const HD: (u32, u32) = (1280, 736);
const SQUARE: (u32, u32) = (1536, 1440);
/// 2400x1080, the shape of a phone's screen.
const FULL: (u32, u32) = (2432, 1088);
/// The same for a viewfinder with photos beside it.
const FULL_VIEW: (u32, u32) = (2400, 1080);
/// The one of `WHOLE_WIDTH` with the most around the clip, for steady video while running.
pub(crate) const STEADIEST: (u32, u32) = (3264, 1840);
const PICTURES: usize = 16;
/// Larger pictures are photos, unless they have the shape of a video.
const PREVIEW_COLUMNS: u32 = 2048;
/// The image processors can enlarge a picture with fewer columns to that, but not from less.
const UHD_COLUMNS: u32 = 3264;
/// The ISP cannot measure less than this.
const METER: (u32, u32) = (32, 32);
// Main on the Galaxy A52 can need two seconds, even after waiting for a previous close.
const STARTUP: Duration = Duration::from_secs(8);
pub(crate) const STALLED: Duration = Duration::from_secs(2);
/// The GPU needs a tenth of this for the largest picture.
const GPU_STUCK: Duration = Duration::from_secs(1);
const PROCESSING: usize = 2;
const RESTARTS: u32 = 3;
/// Keep a photo's exposure from a control service for this many frames. If the stream lasts longer,
/// our own control has to do it.
const PHOTO_FRAMES: u32 = 30;
const FLAT: [u32; 128] = {
    let mut curve = [0; 128];
    let mut i = 0;
    while i < 64 {
        curve[i] = 4096;
        i += 1;
    }
    curve
};
/// A camera that was just closed can need this long to let go of shared hardware.
const CLOSING: Duration = Duration::from_millis(2500);
/// And this long to leave the control services to the next one.
const LEAVING: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct SharedDevice {
    path: PathBuf,
    open: Mutex<Weak<CaptureDevice>>,
    owners: Mutex<HashMap<u32, Weak<AtomicBool>>>,
    /// The last viewfinder's session, for a photo that follows. Services take one client at a time.
    kept: Mutex<Kept>,
    serving: Arc<Serving>,
}

/// The camera that the control services work for.
#[derive(Default)]
struct Serving(Mutex<Weak<AtomicBool>>);

impl Serving {
    /// `false` if another camera goes on using them.
    fn claim(&self, camera: &Arc<AtomicBool>, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        loop {
            let mut owner = self.0.lock().unwrap();
            if owner.upgrade().is_none_or(|o| Arc::ptr_eq(&o, camera) || o.load(Ordering::Relaxed)) {
                *owner = Arc::downgrade(camera);
                return true;
            }
            drop(owner);
            if Instant::now() >= deadline || camera.load(Ordering::Relaxed) {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl SharedDevice {
    pub fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self { path, ..Self::default() })
    }

    fn reserve(&self, sensor: u32, owner: &Arc<AtomicBool>) -> bool {
        let mut owners = self.owners.lock().unwrap();
        if owners.get(&sensor).is_some_and(|o| o.strong_count() > 0) {
            return false;
        }
        owners.insert(sensor, Arc::downgrade(owner));
        true
    }

    pub fn busy(&self) -> bool {
        self.owners.lock().unwrap().values().any(|o| o.strong_count() > 0)
    }

    fn get(&self) -> io::Result<Arc<CaptureDevice>> {
        let mut open = self.open.lock().unwrap();
        if let Some(device) = open.upgrade() {
            return Ok(device);
        }
        let device = CaptureDevice::open(&self.path).map_err(io::Error::other)?;
        *open = Arc::downgrade(&device);
        Ok(device)
    }
}

/// The manufacturer's settings, if the owner of the phone has exported them.
#[derive(Clone, Default)]
pub struct StockTuning {
    pictures: Option<Arc<[u8]>>,
    video: Option<Arc<[u8]>>,
    uhd: Option<Arc<[u8]>>,
    fast: Option<Arc<[u8]>>,
    slow: Option<Arc<[u8]>>,
    hdr: Option<Arc<[u8]>>,
    steady: Option<Arc<[u8]>>,
    photos: Option<Arc<[u8]>>,
    merged: Option<Arc<[u8]>>,
    all_pixels: Option<Arc<[u8]>>,
    /// Nothing of this is the manufacturer's.
    own: bool,
}

fn read_tree(path: &Path) -> io::Result<Arc<[u8]>> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let file = fs::File::options().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(io::Error::other("expected a regular file of at most 4 MiB"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("tuning exceeds 4 MiB"));
    }
    parfocal_pipeline::check_stock_tuning(&bytes).map_err(io::Error::other)?;
    Ok(bytes.into())
}

impl StockTuning {
    /// Files beside our tuning: `NAME.tree`, `NAME-video.tree` for recordings, `NAME-video4k.tree`,
    /// `NAME-video60.tree`, `NAME-slow.tree` for slow motion, `NAME-videohdr.tree` for merged
    /// exposures, `NAME-supersteady.tree`, `NAME-photo.tree`, `NAME-photo-merged.tree` for photos of
    /// several frames, and `NAME-photo-full.tree` for those with all pixels of the sensor.
    pub fn beside(tuning: &Path) -> Self {
        Self::scan(tuning, |message| eprintln!("{message}"))
    }

    pub fn scan(tuning: &Path, mut warn: impl FnMut(String)) -> Self {
        let name = tuning.file_stem().unwrap_or_default().to_string_lossy();
        let mut read = |what: &str| {
            let path = tuning.with_file_name(format!("{name}{what}.tree"));
            read_tree(&path)
                .inspect_err(|e| {
                    if e.kind() != io::ErrorKind::NotFound {
                        warn(format!("{}: {e}", path.display()));
                    }
                })
                .ok()
        };
        Self {
            pictures: read(""),
            video: read("-video"),
            uhd: read("-video4k"),
            fast: read("-video60"),
            slow: read("-slow"),
            hdr: read("-videohdr"),
            steady: read("-supersteady"),
            photos: read("-photo"),
            merged: read("-photo-merged"),
            all_pixels: read("-photo-full"),
            own: false,
        }
    }

    /// Our own settings, unless there is something from the manufacturer.
    pub fn or_own(self, tuning: Option<&Tuning>, raw: (u32, u32)) -> Self {
        let none = self.pictures.is_none() && self.video.is_none() && self.photos.is_none();
        let own = tuning.filter(|_| none).and_then(|t| parfocal_pipeline::own_tuning(t, raw));
        let Some(own) = own else { return self };
        let all_pixels = tuning.and_then(|t| parfocal_pipeline::own_all_pixels(t, raw)).map(Into::into);
        let [live, photos, uhd] = own.map(|tree| Some(tree.into()));
        let [pictures, video, fast, slow] = [(); 4].map(|_| live.clone());
        Self { pictures, video, uhd, fast, slow, photos, all_pixels, own: true, ..self }
    }

    pub fn merges(&self, raw: &[(u32, u32)], services: &[ControlService]) -> bool {
        self.hdr.is_some() && services.iter().any(|s| s.hdr && raw.contains(&s.readout))
    }

    fn plan(&self, mode: Mode) -> (Option<StreamUse>, Option<Arc<[u8]>>) {
        let size = (mode.format.width, mode.format.height);
        // The image processor has the same program for all these. The GPU makes both FULL sizes of its picture.
        let large = [FULL, FULL_VIEW].contains(&size) || size.0 >= UHD.0 && records(mode);
        if let Some(video) = self.video.as_ref().filter(|_| large) {
            return (Some(StreamUse::Processed { size }), Some(self.uhd.as_ref().unwrap_or(video).clone()));
        }
        if let Some(photos) = self.photos.as_ref().filter(|_| size.0 > PREVIEW_COLUMNS && !records(mode)) {
            return (Some(StreamUse::Photo { size }), Some(photos.clone()));
        }
        let video = match mode.fps.0 / mode.fps.1 {
            0..=30 if size == STEADIEST && self.steady.is_some() => &self.steady,
            0..=30 => &self.video,
            31..=60 => &self.fast,
            _ => &self.slow,
        };
        let video = video.as_ref().filter(|_| records(mode));
        // The program for recordings has these lines, and the GPU shrinks its picture.
        let size = if size == HD && !fast(mode) { VIDEO } else { size };
        (hardware_fits(mode).then_some(StreamUse::Processed { size }), video.or(self.pictures.as_ref()).cloned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Finished {
    pub buffer: u32,
    pub sequence: u32,
    pub timestamp_ns: i64,
    /// For a program that applies the tones: the exposure in milliseconds times the gain of the sensor,
    /// the gain of the image processor, and the notes of the control service.
    pub light: Option<[f32; 18]>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Status {
    pub exposure_us: f64,
    pub gain: f32,
    pub white_balance: [f32; 3],
    pub focus: Option<i32>,
    pub focus_state: Option<FocusState>,
    pub temperature_k: Option<f32>,
    pub light_index: f32,
    pub touch: Touch,
    pub too_close: bool,
    pub face_count: usize,
    /// Left, top, width and height as shares of the picture that the stream shows.
    pub faces: [Option<Part>; FACES],
    pub gpu_ms: Option<f64>,
    pub processed: bool,
}

#[derive(Default)]
struct Chosen {
    shown: Option<Part>,
    focus: Option<Part>,
    light: Option<Part>,
}

pub struct SoftIspCamera {
    device: Arc<SharedDevice>,
    graph: Arc<MediaGraph>,
    camera: Camera,
    tuning: Option<Tuning>,
    manual: Manual,
    controls: Controls,
    chosen: Chosen,
    area: (u32, u32),
    reached: Option<(Reached, f64)>,
    stopped: Option<Instant>,
    pub processor: bool,
    generic: bool,
    pub stock: StockTuning,
    pub services: Vec<ControlService>,
    /// Our own control makes exposures without bands from lamps at this mains frequency.
    pub mains_hz: Option<u32>,
    pub flash: Option<PathBuf>,
    manual_exposure: bool,
    halves: bool,
    focus_wanted: bool,
    queue: Arc<photos::Queue>,
    photos_wanted: bool,
    photo_mode: Wish,
    lending: u32,
    hdr_wanted: bool,
    painter: Option<UnixStream>,
    /// Until when `chosen`, `photos_wanted` and `hdr_wanted` count. PipeWire can end and start a stream
    /// while it negotiates, and an app does it between two pictures.
    expires: Option<Instant>,
    running: Option<Running>,
}

/// The types are parameters so that tests can make each part fail.
struct Running<C = CaptureBackend, I = VulkanIsp> {
    mode: Mode,
    /// `None` while `worker` has them.
    parts: Option<Parts<C, I>>,
    /// Starts capture. That takes two seconds for sensors with a long register list.
    worker: Option<Receiver<io::Result<Parts<C, I>>>>,
    start_by: Instant,
    cancelled: Arc<AtomicBool>,
    outputs: Arc<[DmaBuf]>,
    free: VecDeque<u32>,
    /// Those that clients have.
    lent: HashSet<u32>,
    /// Frames that no ISP had time for yet. A recording waits for it, a viewfinder skips them.
    waiting: VecDeque<Frame>,
    processing: VecDeque<Submitted>,
    photos: Photos,
    all_pixels: Option<Whole>,
    flash: Option<Lighting>,
    led: Led,
    raws: u32,
    hdr: bool,
    used: Option<Processing>,
    pictures: VecDeque<Picture>,
    last_frame: Instant,
    restarts: u32,
    /// The sensor counts from 0 after a restart. Clients see one continuous count.
    first_sequence: u32,
    next_sequence: u32,
}

/// Time, exposure time in microseconds and zoom of a picture.
pub type Picture = (i64, u32, f64);

struct Submitted {
    frame: Frame,
    output: u32,
    zoom: f64,
    since: Instant,
    used: Processing,
}

struct Parts<C, I> {
    // Before `capture`, because fields drop in this order and the ISP waits for its work.
    isp: I,
    capture: C,
    started: Started,
    session: Option<Session>,
}

struct Started {
    control: ControlLoop,
    line_ns: f64,
    processed: bool,
    /// The image processor writes into `outputs`, without the GPU.
    direct: bool,
    raw: (u32, u32),
    aim: Aim,
    size: u32,
}

/// The part to show, and those for the focus and for the light.
type Aim = (Rect, Option<Rect>, Option<Rect>);

impl SoftIspCamera {
    pub fn use_generic(&mut self) {
        self.generic = true;
        self.processor = false;
    }

    pub fn set_stock(&mut self, stock: StockTuning) {
        if !stock.own && (stock.pictures.is_some() || stock.video.is_some() || stock.photos.is_some()) {
            if let Some(t) = &mut self.tuning {
                t.noise = None;
                t.calibration = None;
            }
        }
        self.stock = stock;
    }

    pub fn new(
        device: Arc<SharedDevice>,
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
            chosen: Chosen::default(),
            area,
            reached: None,
            stopped: None,
            processor: true,
            generic: false,
            stock: StockTuning::default(),
            services: vec![],
            mains_hz: Some(50),
            flash: None,
            manual_exposure: false,
            halves: false,
            focus_wanted: false,
            queue: Arc::default(),
            photos_wanted: false,
            photo_mode: Wish::default(),
            lending: 0,
            hdr_wanted: false,
            painter: None,
            expires: None,
            running: None,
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
        Manual { flat: self.painter.is_some(), ..merge(self.manual, self.controls(), self.halves) }
    }

    pub fn leave_tones(&mut self, to: UnixStream) {
        self.painter = Some(to);
        self.set_manual(self.manual);
    }

    fn tell_painter(&mut self, finished: &[Finished]) {
        let Some(painter) = &mut self.painter else { return };
        let gone = matches!(painter.read(&mut [0]), Ok(0));
        let told = finished.iter().filter_map(|f| Some((f.sequence, f.light?))).try_for_each(|(sequence, light)| {
            painter.write_all(&[&sequence.to_le_bytes()[..], &light.map(f32::to_le_bytes).concat()].concat())
        });
        if gone || told.is_err() {
            self.painter = None;
            self.set_manual(self.manual);
        }
    }

    fn controls(&self) -> Controls {
        let Chosen { shown, focus, light } = self.chosen;
        Controls { crop: shown.or(self.controls.crop), window: focus.or(self.controls.window), light, ..self.controls }
    }

    pub fn show(&mut self, part: Option<Part>) {
        self.forget();
        self.chosen.shown = part;
        self.look();
    }

    fn look(&mut self) {
        if let Err(e) = self.aim() {
            eprintln!("{}: zoom: {e}", self.camera.id);
        }
    }

    fn of_area(&self, part: Option<Part>) -> Option<Part> {
        match &self.running {
            Some(r) => part.map(|part| of_area(part, self.area, r.mode)),
            None => part,
        }
    }

    pub fn focus_on(&mut self, part: Option<Part>) {
        self.forget();
        (self.chosen.focus, self.chosen.light) = (self.of_area(part), None);
        self.set_manual(self.manual);
        self.look();
        self.trigger_focus();
    }

    pub fn meter_on(&mut self, part: Option<Part>) {
        self.forget();
        self.chosen.light = self.of_area(part);
        self.look();
    }

    pub fn status(&self) -> Option<Status> {
        let r = self.running.as_ref()?;
        let (Parts { isp, started, session, .. }, used) = (r.parts.as_ref()?, r.used?);
        if started.line_ns == 0.0 {
            return None;
        }
        let automatic = started.control.manual().focus.is_none();
        let size = (r.mode.format.width, r.mode.format.height);
        let shown = |face| moved(face, (started.aim.0, started.raw), (whole(size), size));
        let mut faces = r.faces().into_iter().filter_map(shown);
        Some(Status {
            exposure_us: f64::from(used.exposure.lines) * started.line_ns / 1000.0,
            gain: used.exposure.gain * used.digital_gain,
            white_balance: used.white_balance,
            focus: used.focus,
            focus_state: started.control.focus_state().filter(|_| used.focus.is_some()),
            temperature_k: used.light.map(|light| light.temperature_k),
            light_index: photos::light_index_of(&used, started.line_ns),
            touch: started.control.touch(),
            too_close: automatic && session.as_ref().is_some_and(Session::too_close),
            face_count: session.as_ref().map_or(0, Session::face_count),
            faces: std::array::from_fn(|_| faces.next()),
            gpu_ms: isp.last_gpu_ms(),
            processed: started.processed,
        })
    }

    pub fn pictures(&self) -> Vec<Picture> {
        self.running.iter().flat_map(|r| &r.pictures).copied().collect()
    }

    pub fn trigger_focus(&mut self) {
        match self.running.as_mut().and_then(|r| r.parts.as_mut()) {
            Some(parts) => {
                parts.started.control.trigger_focus();
                parts.session.iter_mut().for_each(Session::trigger_focus);
            }
            None => {
                self.focus_wanted = true;
                // Whatever happens to that request, an older result no longer fits.
                if let Some((reached, _)) = &mut self.reached {
                    reached.focus = None;
                }
            }
        }
    }

    pub fn prepare_photos(&mut self, mode: Wish, lending: u32) -> io::Result<()> {
        self.forget();
        (self.photo_mode, self.lending) = (mode, lending);
        if let Some(r) = &mut self.running {
            (r.photos.mode, r.photos.hold) = (mode, lending as usize);
        }
        self.keep_raws()
    }

    fn keep_raws(&mut self) -> io::Result<()> {
        self.photos_wanted = true;
        self.suit()
    }

    pub fn prepare_video(&mut self, hdr: bool) -> io::Result<()> {
        self.forget();
        self.hdr_wanted = hdr;
        self.suit()
    }

    /// Before a new wish and before each start: those of an app that is gone end.
    fn forget(&mut self) {
        if self.expires.take().is_some_and(|at| at < Instant::now()) {
            (self.chosen, self.photos_wanted, self.photo_mode) = (Chosen::default(), false, Wish::default());
            (self.lending, self.hdr_wanted) = (0, false);
        }
    }

    fn suit(&mut self) -> io::Result<()> {
        let other = |r: &Running| r.raws != self.raws(r.mode) || r.hdr != self.merges(r.mode);
        if let Some(r) = self.running.as_ref().filter(|r| r.parts.is_some() && other(r)) {
            // The first Take can itself start the raw stream.
            if r.raws == 0 && self.raws(r.mode) > 0 {
                return self.restart_after(None);
            }
            self.restart()?;
        }
        Ok(())
    }

    fn merges(&self, mode: Mode) -> bool {
        let size = (mode.format.width, mode.format.height);
        let there = || self.services.iter().any(|s| s.hdr && s.exposure.exists());
        self.processor
            && self.hdr_wanted
            && [VIDEO, HD, SQUARE].contains(&size)
            && !fast(mode)
            && self.stock.hdr.is_some()
            && there()
    }

    fn raws(&self, mode: Mode) -> u32 {
        // The stream goes on with five while a program has the others.
        let lending = if self.lending > 0 { self.lending + 5 } else { 0 };
        match self.photo_mode {
            _ if !self.photos_wanted || fast(mode) => 0,
            _ if self.stock.photos.is_none() => lending,
            Wish::Night => NIGHT_RAWS.max(lending),
            _ => RAWS.max(lending),
        }
    }

    pub fn lend_raws(&mut self, count: u32, reply: RawReply) {
        match &mut self.running {
            Some(r) if r.raws > 0 => r.photos.lend(count as usize, reply),
            _ => reply(Err(io::Error::new(io::ErrorKind::Unsupported, "no raw frames beside this stream"))),
        }
    }

    /// In microseconds and gains. [`Self::lend_raws`] gives the frames.
    pub fn expose_raws(&mut self, frames: &[(f64, f64)]) -> io::Result<()> {
        let r = self.running.as_mut().filter(|r| r.raws > 0);
        let r = r.ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no raw frames beside this stream"))?;
        if r.flash.is_some() || r.photos.busy() && !r.photos.exposes() {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, "a photo is not finished"));
        }
        let parts = r.parts.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        let session = parts.session.as_ref().ok_or_else(|| io::Error::other("no control service"))?;
        if session.decision().merge.is_some() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "the sensor merges exposures"));
        }
        let control = &mut parts.started.control;
        control.series([]);
        let exposed = |(us, gain): &(f64, f64)| control.exposed(*session.decision(), *us, *gain as f32);
        r.photos.expose(&frames.iter().map(exposed).collect::<Vec<_>>());
        Ok(())
    }

    pub fn collecting(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.all_pixels.is_some() || r.flash.is_some() || r.photos.collecting())
    }

    /// The stream goes on, or for all pixels pauses for two seconds. A photo with flash shows the
    /// moment about three seconds later. A burst has none.
    pub fn take_photo(&mut self, order: Order, flash: Flash, reply: Reply) {
        let no = |why: &str| Err(io::Error::new(io::ErrorKind::Unsupported, why));
        let Some(r) = &mut self.running else { return reply(no("no stream runs")) };
        let hardware = self.stock.plan(r.mode).0.filter(|_| self.processor);
        if self.stock.photos.is_none() || fast(r.mode) || !matches!(hardware, Some(StreamUse::Processed { .. })) {
            return reply(no("this stream has no photos beside it"));
        }
        let burst = order == Order::Burst;
        let waits = r.all_pixels.is_some() || r.flash.is_some();
        let exclusive = order == Order::Full || flash != Flash::Off;
        if waits || !r.photos.fits(if exclusive { Order::Full } else { order }) {
            return reply(Err(io::Error::new(io::ErrorKind::ResourceBusy, "another photo is not finished")));
        }
        let reply = if exclusive { r.photos.alone(reply) } else { reply };
        if order == Order::Full {
            if self.stock.all_pixels.is_none() {
                return reply(no("no tuning for photos with all pixels"));
            }
            if flash == Flash::Off {
                r.all_pixels = Some(Whole::Photo(reply));
                return;
            }
        }
        if flash != Flash::Off && !burst {
            r.flash = Some(Lighting::new(reply, order == Order::Full, flash));
        } else if burst {
            r.photos.ask_burst(reply);
        } else {
            r.photos.ask(reply, false, r.faces());
        }
        if let Err(e) = self.keep_raws() {
            eprintln!("{}: {e}", self.camera.id);
        }
    }

    /// With all pixels, in any light. The stream pauses for two seconds.
    pub fn take_raw(&mut self, reply: FrameReply) {
        let no = |why: &str| Err(io::Error::new(io::ErrorKind::Unsupported, why));
        let r = self.running.as_mut().filter(|r| self.stock.all_pixels.is_some() && !fast(r.mode));
        let Some(r) = r else { return reply(no("no stream with all pixels beside it")) };
        if r.all_pixels.is_some() || r.flash.is_some() || r.photos.busy() {
            return reply(Err(io::Error::new(io::ErrorKind::ResourceBusy, "another photo is not finished")));
        }
        r.all_pixels = Some(Whole::Raw(r.photos.alone(reply)));
    }

    pub fn poll_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        let parts = self.running.iter().flat_map(|r| &r.parts);
        parts.flat_map(|p| p.capture.poll_fds().into_iter().chain(p.isp.poll_fd()))
    }

    /// Also call it without events, every few hundredths of a second.
    /// After an error the stream has to be stopped.
    pub fn process(&mut self) -> io::Result<Vec<Finished>> {
        let Some(r) = &mut self.running else { return Ok(vec![]) };
        if r.parts.is_none() {
            if Instant::now() >= r.start_by {
                r.cancelled.store(true, Ordering::Relaxed);
                return Err(io::Error::new(io::ErrorKind::TimedOut, "camera startup timed out"));
            }
            let Some(worker) = &r.worker else {
                self.try_start()?;
                return Ok(vec![]);
            };
            r.parts = Some(match worker.try_recv() {
                Ok(parts) => parts?,
                Err(TryRecvError::Empty) => return Ok(vec![]),
                Err(TryRecvError::Disconnected) => return Err(io::Error::other("starting the camera panicked")),
            });
            r.worker = None;
            r.last_frame = Instant::now();
            self.halves = r.parts.as_ref().is_some_and(|p| p.started.control.shares());
            self.aim()?;
            let all = self.wanted();
            let Some(r) = &mut self.running else { return Ok(vec![]) };
            r.control(|c| c.set_manual(all));
            if mem::take(&mut self.focus_wanted) {
                self.trigger_focus();
            }
            self.suit()?;
        }
        let Some(r) = &mut self.running else { return Ok(vec![]) };
        let mut finished = vec![];
        let failure = match r.advance(self.tuning.as_ref(), &mut finished) {
            Ok(()) if r.worker.is_some() || r.last_frame.elapsed() < r.patience() => {
                self.tell_painter(&finished);
                self.take_all_pixels()?;
                return Ok(finished);
            }
            Ok(()) => io::Error::new(io::ErrorKind::TimedOut, "the sensor sends no frames"),
            Err(e) => e,
        };
        if r.restarts == RESTARTS {
            return Err(failure);
        }
        eprintln!("{}: {failure}, restarting", self.camera.id);
        r.restarts += 1;
        self.restart()?;
        Ok(finished)
    }

    /// In little light, take a normal photo that gets enlarged, like the original.
    fn take_all_pixels(&mut self) -> io::Result<()> {
        let (controls, area) = (self.controls(), self.area);
        let Some(r) = &mut self.running else { return Ok(()) };
        let (Some(Parts { started, .. }), Some(used), Some(stock)) = (&r.parts, &r.used, &self.stock.all_pixels) else {
            return Ok(());
        };
        let Some(reply) = r.all_pixels.take() else { return Ok(()) };
        let settings = isp_settings(self.tuning.as_ref(), used, started.raw, started.line_ns, started.aim);
        let reply = match reply {
            Whole::Raw(_) => reply,
            Whole::Photo(reply) => match enough_light(stock, &settings) {
                Ok(true) => Whole::Photo(reply),
                Ok(false) => {
                    r.photos.ask(reply, true, r.faces());
                    return self.keep_raws();
                }
                Err(e) => {
                    reply(Err(io::Error::other(e)));
                    return Ok(());
                }
            },
        };
        let size = all_pixels_size(area);
        let target = (aim(controls, area, size, r.mode).0, size);
        let faces = r.faces().into_iter().filter_map(|f| moved(f, (started.aim.0, started.raw), target));
        let photo = AllPixels { stock: stock.clone(), collecting: r.photos.reserve(), faces: faces.collect(), reply };
        self.photos_wanted |= matches!(photo.reply, Whole::Photo(_));
        self.restart_after(Some(photo))
    }

    pub fn restart(&mut self) -> io::Result<()> {
        if let Some(r) = &mut self.running {
            r.photos.cancel();
            r.flash = None;
            r.all_pixels = None;
        }
        self.restart_after(None)
    }

    fn restart_after(&mut self, photo: Option<AllPixels>) -> io::Result<()> {
        let Some(mut r) = self.running.take() else { return Ok(()) };
        // The GPU must not touch raw buffers that are about to go away.
        if let Err(e) = r.drain() {
            // Nobody knows which buffers a stuck GPU still uses, so this stream is over.
            let _ = r.close();
            return Err(e);
        }
        if let Some(Parts { isp, mut capture, started, session }) = r.parts.take() {
            if let Some(session) = session.filter(|_| photo.is_some()) {
                *self.device.kept.lock().unwrap() = session.keep();
            }
            self.reached = Some((started.control.reached(), started.line_ns));
            r.first_sequence = r.next_sequence;
            r.photos.forget_frames();
            r.used = None;
            let job = self.job(r.mode, r.cancelled.clone(), r.outputs.clone());
            (r.raws, r.hdr) = (job.raws, job.plain.is_some());
            let exposure =
                if photo.is_some() { STALLED + 2 * Duration::from_micros(PHOTO_US.into()) } else { Duration::ZERO };
            r.start_by = Instant::now() + STARTUP + exposure;
            r.worker = Some(start_worker(r.cancelled.clone(), move || {
                capture.teardown().map_err(io::Error::other)?;
                if let Some(photo) = photo {
                    photo.take(&job, &mut capture);
                }
                job.run(isp, capture)
            })?);
        }
        self.running = Some(r);
        Ok(())
    }

    fn aim(&mut self) -> io::Result<()> {
        let controls = self.controls();
        let Some(Running { mode, parts: Some(Parts { isp, started, .. }), .. }) = &mut self.running else {
            return Ok(());
        };
        let aim = aim(controls, self.area, started.raw, *mode);
        if started.aim == aim {
            return Ok(());
        }
        started.aim = aim;
        started.control.view_changed();
        if started.direct {
            return self.restart();
        }
        if started.processed {
            return Ok(());
        }
        isp.set_crop(Some(aim.0))
    }

    fn try_start(&mut self) -> io::Result<()> {
        let Some(r) = &self.running else { return Ok(()) };
        if !self.device.reserve(self.camera.sensor, &r.cancelled) {
            return Ok(());
        }
        let job = self.job(r.mode, r.cancelled.clone(), r.outputs.clone());
        let (device, generic) = (self.device.clone(), self.generic);
        let worker = start_worker(r.cancelled.clone(), move || {
            job.check()?;
            let device = device.get()?;
            job.check()?;
            let backend = if generic { CaptureBackend::generic(device) } else { CaptureBackend::new(device) };
            let mut isp = VulkanIsp::new()?;
            isp.import_output(&job.outputs, job.mode.format)?;
            job.run(isp, backend)
        })?;
        self.running.as_mut().unwrap().worker = Some(worker);
        Ok(())
    }

    fn job(&self, mode: Mode, cancelled: Arc<AtomicBool>, outputs: Arc<[DmaBuf]>) -> Job {
        let (hardware, stock) = self.stock.plan(mode);
        let plain = (stock, services_for(&self.services, mode, false));
        let merged = self.merges(mode).then(|| (self.stock.hdr.clone(), services_for(&self.services, mode, true)));
        let ((stock, services), plain) = match merged {
            Some(merged) => (merged, Some(plain)),
            None => (plain, None),
        };
        Job {
            graph: self.graph.clone(),
            camera: self.camera.clone(),
            tuning: self.tuning.clone(),
            manual: self.wanted(),
            controls: self.controls(),
            area: self.area,
            reached: self.reached,
            mode,
            hardware: hardware.filter(|_| self.processor),
            stock,
            raws: self.raws(mode),
            services,
            plain,
            mains_hz: self.mains_hz,
            kept: self.device.kept.lock().unwrap().clone(),
            serving: self.device.serving.clone(),
            cancelled,
            outputs,
        }
    }
}

/// Those for the frame rate, and only those that name the size of the pictures if any does.
fn services_for(services: &[ControlService], mode: Mode, hdr: bool) -> Vec<ControlService> {
    let size = (mode.format.width, mode.format.height);
    let fps = fast(mode).then_some(mode.fps.0);
    let mut found: Vec<_> = services.iter().filter(|s| s.fps == fps && s.hdr == hdr).cloned().collect();
    if found.iter().any(|s| s.sizes.contains(&size)) {
        found.retain(|s| s.sizes.contains(&size));
    }
    found
}

/// The user's settings go first. `halves`: a control service can see to the time while the gain is
/// by hand, and the other way round.
fn merge(user: Manual, app: Controls, halves: bool) -> Manual {
    let by_user = user.exposure_us.is_some() || user.gain.is_some();
    let (exposure_us, gain) = if by_user { (user.exposure_us, user.gain) } else { (app.exposure_us, app.gain) };
    // Over D-Bus, one manual value freezes the other without such a service, also for apps.
    let locks = if by_user {
        [!halves || user.lock_time, !halves || user.lock_gain]
    } else {
        [user.lock_time || app.lock_time, user.lock_gain || app.lock_gain]
    };
    let compensation = Some(user.exposure_compensation).filter(|v| *v != 0.0);
    Manual {
        exposure_us,
        gain,
        exposure_compensation: compensation.unwrap_or(app.exposure_compensation),
        lock_time: locks[0],
        lock_gain: locks[1],
        spot: app.window.is_some(),
        focus_once: app.focus_once,
        ..user
    }
}

fn start_worker<T: Send + 'static>(
    owner: Arc<AtomicBool>,
    start: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<Receiver<io::Result<T>>> {
    // A cancelled start drops its hardware here, even if it finished just before Stop.
    let (send, receive) = mpsc::sync_channel(0);
    thread::Builder::new().name("parfocal-start".into()).spawn(move || {
        drop(send.send(start()));
        drop(owner);
    })?;
    Ok(receive)
}

type Guides = (Option<Arc<[u8]>>, Vec<ControlService>);

struct Job {
    graph: Arc<MediaGraph>,
    camera: Camera,
    tuning: Option<Tuning>,
    manual: Manual,
    controls: Controls,
    area: (u32, u32),
    reached: Option<(Reached, f64)>,
    mode: Mode,
    hardware: Option<StreamUse>,
    stock: Option<Arc<[u8]>>,
    raws: u32,
    services: Vec<ControlService>,
    /// Without merged exposures, for when the sensor cannot merge them.
    plain: Option<Guides>,
    mains_hz: Option<u32>,
    kept: Kept,
    serving: Arc<Serving>,
    cancelled: Arc<AtomicBool>,
    outputs: Arc<[DmaBuf]>,
}

impl Job {
    fn prepare(&self, backend: &mut CaptureBackend) {
        if let Some(Err(e)) = self.stock.as_ref().map(|data| backend.set_tuning(data)) {
            eprintln!("{}: {e}, going on without it", self.camera.id);
        }
        backend.keep_raw(self.raws);
        backend.record(records(self.mode));
        // The sensors have phase images only at their usual rate.
        let phase = session::focuses(&self.services) && !fast(self.mode);
        let fps = self.mode.fps.0 / self.mode.fps.1;
        backend.set_readouts(session::readouts(&self.services), fps, phase, self.plain.is_some());
    }

    fn run(mut self, mut isp: VulkanIsp, mut backend: CaptureBackend) -> io::Result<Parts<CaptureBackend, VulkanIsp>> {
        let served = self.services.iter().any(|s| !s.exposure.as_os_str().is_empty());
        if served && !self.serving.claim(&self.cancelled, LEAVING) {
            eprintln!("{}: the control services work for another camera, using our own control", self.camera.id);
            self.go_without_services();
        }
        self.prepare(&mut backend);
        let deadline = Instant::now() + CLOSING;
        let mut retried = false;
        let mut hardware = self.hardware;
        loop {
            let e = match capture(&mut backend, &mut isp, &self, hardware) {
                Ok((started, session)) => return Ok(Parts { isp, capture: backend, started, session }),
                Err(e) => e,
            };
            backend.teardown().map_err(io::Error::other)?;
            if self.check().is_err() {
                return Err(e);
            }
            if hardware.is_some() && e.kind() == io::ErrorKind::Unsupported {
                eprintln!("{}: {e}, the GPU makes the pictures", self.camera.id);
                hardware = None;
                self.plain = None;
                continue;
            }
            let closing = e.kind() == io::ErrorKind::ResourceBusy && Instant::now() < deadline;
            if let Some((stock, services)) = self.plain.take_if(|_| !closing) {
                eprintln!("{}: {e}, going on without merged exposures", self.camera.id);
                (self.stock, self.services) = (stock, services);
                self.prepare(&mut backend);
                continue;
            }
            if !closing && retried && hardware.is_some() {
                eprintln!("{}: {e}, going on without the image processor", self.camera.id);
                (hardware, retried) = (None, false);
            } else if !closing {
                if mem::replace(&mut retried, true) {
                    return Err(e);
                }
                eprintln!("{}: {e}, trying again", self.camera.id);
            }
            // Some power supplies need a moment after the previous stream.
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Keeps the readouts, which the frame rate can need.
    fn go_without_services(&mut self) {
        if let Some((stock, services)) = self.plain.take() {
            (self.stock, self.services) = (stock, services);
        }
        for service in &mut self.services {
            (service.exposure, service.focus) = (PathBuf::new(), None);
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "closed while starting"));
        }
        Ok(())
    }
}

enum Whole {
    Photo(Reply),
    Raw(FrameReply),
}

struct AllPixels {
    stock: Arc<[u8]>,
    collecting: Arc<()>,
    faces: Vec<Part>,
    reply: Whole,
}

impl AllPixels {
    fn take(self, job: &Job, backend: &mut CaptureBackend) {
        let Self { stock, collecting, faces, reply } = self;
        let raw = all_pixels(job, backend, faces);
        drop(collecting);
        let _ = backend.teardown();
        let develop = move || match reply {
            Whole::Photo(reply) => {
                let photo = raw.and_then(|raw| raw.develop(&stock, None, false));
                reply(photo);
            }
            Whole::Raw(reply) => {
                reply(raw.and_then(Raw::frame));
            }
        };
        if let Err(e) = thread::Builder::new().name("parfocal-photo".into()).spawn(develop) {
            eprintln!("{}: {e}", job.camera.id);
        }
    }
}

fn all_pixels_size(area: (u32, u32)) -> (u32, u32) {
    (2 * area.0, 2 * area.1)
}

fn all_pixels(job: &Job, backend: &mut CaptureBackend, faces: Vec<Part>) -> io::Result<Raw> {
    let size = all_pixels_size(job.area);
    let mut ready = ready(backend, job, StreamUse::Preview { min_size: size }, true)?;
    ready.control.allow(PHOTO_US.into());
    ready.expose_like_viewfinder(job);
    ready.write(backend)?;
    let Ready { config, line_ns, control, .. } = ready;
    let format = config.format;
    if config.bayer.is_none() || (format.width, format.height) != size {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "the sensor has no mode with all pixels"));
    }
    let buffers = backend.allocate_dmabufs(1).map_err(io::Error::other)?;
    let buffers = buffers.iter().map(DmaBuf::try_clone).collect::<Result<Vec<_>, _>>().map_err(io::Error::other)?;
    for index in 0..buffers.len() as u32 {
        backend.queue_request(index, &FrameControls::default()).map_err(io::Error::other)?;
    }
    job.check()?;
    backend.start().map_err(io::Error::other)?;
    // The sensor may drop one.
    let deadline = Instant::now() + STALLED + 2 * Duration::from_nanos(control.longest_frame_ns() as u64);
    let frame = loop {
        job.check()?;
        match backend.handle_frame_done().map_err(io::Error::other)? {
            Some(f) if !f.corrupt && f.bytes_used >= format.stride * format.height => break f,
            Some(bad) => requeue(backend, &bad)?,
            None if Instant::now() > deadline => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the sensor sends no frame with all pixels"));
            }
            None => thread::sleep(Duration::from_millis(2)),
        }
    };
    let buffer = buffers.into_iter().nth(frame.index as usize).ok_or(io::ErrorKind::NotFound)?;
    Ok(Raw {
        frames: vec![(frame, buffer, control.processing(frame.sequence))],
        plan: Plan::single(),
        format,
        tuning: job.tuning.clone(),
        line_ns,
        shown: aim(job.controls, job.area, size, job.mode).0,
        // The shading of the tuning, until a recording shows what the original measures for these photos.
        shading: None,
        faces,
        flash: false,
    })
}

/// Recorders ask for these sizes. Larger ones in the shape of a video are the whole readout, for
/// those that steady the picture.
fn records(mode: Mode) -> bool {
    let size @ (width, height) = (mode.format.width, mode.format.height);
    fast(mode)
        || [VIDEO, HD, SQUARE].contains(&size)
        || WHOLE_WIDTH.contains(&size)
        || width > VIDEO.0 && width * 10 > height * 16 && size != FULL_VIEW
}

fn fast(mode: Mode) -> bool {
    mode.fps.0 > 30 * mode.fps.1
}

fn pool(mode: Mode) -> u32 {
    let uhd = records(mode) && mode.format.width >= UHD.0;
    if uhd || fast(mode) {
        MORE_BUFFERS
    } else {
        OUTPUT_BUFFERS
    }
}

/// Too fast for a display. Every frame counts.
fn slow(mode: Mode) -> bool {
    mode.fps.0 > 60 * mode.fps.1
}

/// Titan 170's lines have at most 4096 pixels.
fn hardware_fits(mode: Mode) -> bool {
    let (width, height) = (mode.format.width, mode.format.height);
    width <= 4096 && width % 16 == 0 && height % 8 == 0
}

struct Ready {
    config: StreamConfig,
    raw: (u32, u32),
    line_ns: f64,
    control: ControlLoop,
    digital_gain: Option<i32>,
}

impl Ready {
    fn expose_like_viewfinder(&mut self, job: &Job) {
        let Some(mut last) = session::take(&job.kept) else { return };
        if let Err(e) = last.photo(self.line_ns, &mut self.control) {
            eprintln!("{}: the control service has no exposure for a photo: {e}", job.camera.id);
        }
    }

    fn write(&mut self, backend: &mut CaptureBackend) -> io::Result<()> {
        if self.line_ns == 0.0 {
            return Ok(());
        }
        let initial = self.control.initial();
        // The last program may have left some digital gain. The driver's default is none.
        let digital_gain = initial.digital_gain.or(self.digital_gain);
        let asked = FrameControls { digital_gain, ..controls(initial) };
        let taken = backend.set_controls(&asked).map_err(io::Error::other)?;
        self.control.accepted(settings(&taken, initial), 0.0);
        Ok(())
    }
}

/// `filtered`: the hardware's noise filters run, on which a plan for the exposure counts.
fn ready(backend: &mut CaptureBackend, job: &Job, stream: StreamUse, filtered: bool) -> io::Result<Ready> {
    let mode = job.mode;
    let config = backend.configure_streams(&job.graph, &job.camera, stream).map_err(|e| match e {
        Error::Busy(_) => io::Error::new(io::ErrorKind::ResourceBusy, e),
        Error::Unsupported(_) => io::Error::new(io::ErrorKind::Unsupported, e),
        _ => io::Error::other(e),
    })?;
    let frame_ns = 1e9 * f64::from(mode.fps.1) / f64::from(mode.fps.0);
    let state = backend.optional_state().map_err(io::Error::other)?;
    let range = state.and_then(|s| sensor_range(&config, &s));
    if backend.is_generic() && range.is_none_or(|r| r.min_exposure_lines < 1 || r.exposure_margin < 0) {
        eprintln!("{}: no manual sensor timing or exposure, leaving sensor controls alone", job.camera.id);
        let mut control = ControlLoop::software(frame_ns).ok_or_else(|| io::Error::other("invalid frame rate"))?;
        control.set_manual(job.manual);
        let raw = (config.format.width, config.format.height);
        return Ok(Ready { config, raw, line_ns: 0.0, control, digital_gain: None });
    }
    let raw = config.sensor.ok_or_else(|| io::Error::other("the sensor mode is unknown"))?.size;
    let mut range = range.ok_or_else(|| io::Error::other("the sensor timing is unknown"))?;
    if backend.is_generic() {
        if let Some(tuning) = &job.tuning {
            range.gain_code.0 = range.gain_code.0.max(tuning.gain.code(1.0));
        } else if let Some(state) = state {
            let gain = state.analogue_gain.default;
            range.gain_code = (gain, gain);
        }
    }
    let start = job.reached.map(|(r, line_ns)| {
        let lines = (f64::from(r.exposure.lines) * line_ns / range.line_ns) as u32;
        Reached { exposure: Exposure { lines, ..r.exposure }, ..r }
    });
    let tuning = job.tuning.clone().map(|t| {
        let plan = if records(mode) { t.video_exposure.or(t.exposure) } else { t.exposure };
        Tuning { exposure: plan.filter(|_| filtered), video_exposure: None, ..t }
    });
    let margin = f64::from(range.exposure_margin) * range.line_ns;
    let longest =
        tuning.as_ref().and_then(|t| t.exposure.as_ref()?.steps.last()).map_or(0.0, |s| f64::from(s.1) * 1e3 + margin);
    let slowest = if records(mode) { frame_ns } else { SLOW_FRAME_NS.max(frame_ns).max(longest) };
    let mut control = ControlLoop::new(range, tuning.as_ref(), (frame_ns, slowest), start)
        .ok_or_else(|| io::Error::other("the sensor's control ranges make no sense"))?;
    if let Some(hz) = job.mains_hz {
        control.avoid_bands(hz);
    }
    control.set_manual(job.manual);
    // A recording keeps its frame rate.
    if !records(mode) {
        control.allow(BY_HAND_US);
    }
    let digital_gain = state.and_then(|s| s.digital_gain).map(|g| g.default);
    Ok(Ready { config, raw, line_ns: range.line_ns, control, digital_gain })
}

fn capture(
    backend: &mut CaptureBackend,
    isp: &mut VulkanIsp,
    job: &Job,
    hardware: Option<StreamUse>,
) -> io::Result<(Started, Option<Session>)> {
    job.check()?;
    let mode = job.mode;
    let size = (mode.format.width, mode.format.height);
    let processed = hardware.is_some();
    let stream = hardware.unwrap_or(StreamUse::Preview { min_size: size });
    let mut ready = ready(backend, job, stream, processed)?;
    let mut session = if matches!(hardware, Some(StreamUse::Processed { .. })) {
        drop(session::take(&job.kept));
        let Ready { raw, line_ns, control, .. } = &mut ready;
        let light = job.tuning.as_ref().and_then(|t| t.shading_light);
        Session::open(&job.camera.id, &job.services, *raw, *line_ns, records(mode).then_some(size), control, light)
    } else {
        ready.expose_like_viewfinder(job);
        None
    };
    if job.plain.is_some() && session.is_none() {
        return Err(io::Error::other("no control service for merged exposures"));
    }
    ready.write(backend)?;
    let Ready { config, raw, line_ns, control, .. } = ready;
    let aim = aim(job.controls, job.area, raw, mode);
    let count = match mode {
        _ if slow(mode) => SLOW_BUFFERS,
        _ if records(mode) => RECORDER_BUFFERS,
        _ => CAPTURE_BUFFERS,
    };
    let direct = processed && records(mode) && config.format == mode.format && raw == size && aim.0 == whole(raw);
    let direct = direct && backend.write_into(&job.outputs).map_err(io::Error::other)?;
    let buffers = if direct { &job.outputs } else { backend.allocate_dmabufs(count).map_err(io::Error::other)? };
    let count = buffers.len() as u32;
    let frame = config.format.stride * config.format.height;
    let bytes = if !processed {
        isp.import_sensor(buffers, config.format, config.bayer)?;
        let tuning = job.tuning.as_ref();
        isp.set_shading_pair(
            tuning.and_then(Tuning::shading),
            tuning.and_then(|t| Some(&t.calibration.as_ref()?[1].shading)),
            config.view,
        )?;
        isp.set_crop(Some(aim.0))?;
        frame
    } else {
        if !direct {
            isp.import_processed(buffers, config.format)?;
        }
        if let Some(session) = &mut session {
            session.find_faces(&job.services, buffers, config.format);
        }
        frame * 3 / 2
    };
    if processed {
        backend
            .set_isp(&isp_settings(job.tuning.as_ref(), &control.processing(0), raw, line_ns, aim))
            .map_err(io::Error::other)?;
    }
    // `advance` gives the clients' buffers.
    for index in 0..if direct { 0 } else { count } {
        backend.queue_request(index, &FrameControls::default()).map_err(io::Error::other)?;
    }
    job.check()?;
    backend.start().map_err(io::Error::other)?;
    Ok((Started { control, line_ns, processed, direct, raw, aim, size: bytes }, session))
}

/// CLOCK_MONOTONIC, like the times of frames.
pub fn now_ns() -> i64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `now` is a valid timespec for the call to fill in.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec * 1_000_000_000 + now.tv_nsec
}

fn black_level(tuning: Option<&Tuning>, raw: (u32, u32), gain: f32) -> [f32; 4] {
    tuning.map_or([0.0; 4], |t| {
        let black = t.black_at(raw, gain).unwrap_or_default();
        black.map(|b| b / ((1u32 << t.bit_depth) - 1) as f32)
    })
}

pub(crate) fn isp_settings<'a>(
    tuning: Option<&'a Tuning>,
    used: &Processing,
    raw: (u32, u32),
    line_ns: f64,
    (crop, meter, _): Aim,
) -> IspSettings<'a> {
    IspSettings {
        black_level: black_level(tuning, raw, used.exposure.gain),
        exposure_ns: f64::from(used.exposure.lines) * line_ns,
        gain: used.exposure.gain,
        digital_gain: used.digital_gain,
        white_balance: used.white_balance,
        light: used.light,
        colour_matrix: used.colour_matrix,
        lens_shading: tuning.and_then(Tuning::shading),
        daylight: tuning.and_then(|t| Some((&t.calibration.as_ref()?[1].shading, used.shading_mix))),
        tones: tuning.and_then(|t| t.tones),
        shading_gains: None,
        crop,
        meter,
        focus: None,
    }
}

fn sensor_range(config: &StreamConfig, state: &SensorState) -> Option<SensorRange> {
    let sensor = config.sensor?;
    let height = sensor.size.1;
    let frame = i32::try_from(height).ok()?.checked_add(state.vblank.value)?;
    Some(SensorRange {
        height,
        line_ns: sensor.line_ns,
        min_exposure_lines: state.exposure_lines.min,
        exposure_margin: frame.checked_sub(state.exposure_lines.max)?,
        vblank: (state.vblank.min, state.vblank.max),
        gain_code: (state.analogue_gain.min, state.analogue_gain.max),
        exposure_step: state.exposure_lines.step,
        vblank_step: state.vblank.step,
        gain_step: state.analogue_gain.step,
        digital_gain: state.digital_gain.filter(|g| g.default > 0).map(|g| (g.default, g.max)),
        focus: state.focus.map(|f| (f.min, f.max, f.default)),
    })
}

fn controls(s: Settings) -> FrameControls {
    FrameControls {
        exposure_lines: Some(s.exposure_lines),
        analogue_gain: Some(s.gain_code),
        digital_gain: s.digital_gain,
        vblank: Some(s.vblank),
        focus: s.focus,
        merge: s.merge,
    }
}

fn settings(taken: &FrameControls, asked: Settings) -> Settings {
    Settings {
        vblank: taken.vblank.unwrap_or(asked.vblank),
        exposure_lines: taken.exposure_lines.unwrap_or(asked.exposure_lines),
        gain_code: taken.analogue_gain.unwrap_or(asked.gain_code),
        digital_gain: taken.digital_gain,
        focus: taken.focus,
        merge: taken.merge,
    }
}

pub fn largest(raw: &[(u32, u32)]) -> Option<(u32, u32)> {
    // Larger readouts only add noise and take a third of a second in the ISP.
    const MAX_PIXELS: u32 = 20_000_000;
    raw.iter().copied().filter(|r| (1..=MAX_PIXELS).contains(&r.0.saturating_mul(r.1))).max_by_key(|r| r.0 * r.1)
}

impl StockTuning {
    pub fn output_modes(&self, raw: &[(u32, u32)], services: &[ControlService], enlarge: bool) -> Vec<Mode> {
        let least = if enlarge { (UHD_COLUMNS, 0) } else { UHD };
        let uhd = self.video.is_some() && raw.iter().any(|r| r.0 >= least.0 && r.1 >= least.1);
        let more = services.iter().filter(|s| raw.contains(&s.readout)).flat_map(|s| {
            let (tree, usual, fps) = match s.fps {
                None => (&self.video, None, 30),
                Some(60) => (&self.fast, Some(VIDEO), 60),
                Some(fps) => (&self.slow, Some(HD), fps),
            };
            let sizes = s.sizes.iter().copied().chain(usual.filter(|_| s.sizes.is_empty()));
            sizes.filter(|_| tree.is_some()).map(move |size| (size, fps))
        });
        let mut modes: Vec<Mode> = vec![];
        let named = services.iter().any(|s| !s.sizes.is_empty());
        let usual = if named { vec![UHD] } else { [&[UHD, HD, SQUARE, FULL, FULL_VIEW][..], &WHOLE_WIDTH].concat() };
        // With our settings the processor stalls when it enlarges.
        let enlarged = |size: &_| [UHD, FULL, FULL_VIEW].contains(size) && !raw.iter().any(|r| r.0 >= UHD.0);
        let usual = usual.into_iter().filter(|size| uhd && !(self.own && enlarged(size))).map(|size| (size, 30));
        for ((width, height), fps) in usual.chain(more) {
            // GPUs want lines in shared memory to be a multiple of 64 pixels long.
            let whole = output_format(width.next_multiple_of(64), height, NV12).ok();
            let mode = whole.map(|whole| Mode { format: PixelFormat { width, ..whole }, fps: (fps, 1) });
            modes.extend(mode.filter(|mode| !modes.contains(mode)));
        }
        modes
    }
}

pub fn output_modes(raw: &[(u32, u32)]) -> Vec<Mode> {
    // Every width is a multiple of 64, which GPUs want for lines in shared memory.
    const COMMON: [(u32, u32); 6] = [(1920, 1080), VIDEO, (1280, 720), (1440, 1080), (1280, 960), (640, 480)];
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

fn centre(width: u32, height: u32, target: (u32, u32)) -> Rect {
    let (w, h, tw, th) = (u64::from(width), u64::from(height), u64::from(target.0), u64::from(target.1));
    let (cut_w, cut_h) = if w * th > h * tw { (h * tw / th, h) } else { (w, w * th / tw) };
    let (cut_w, cut_h) = (cut_w as u32 & !1, cut_h as u32 & !1);
    Rect { left: ((width - cut_w) / 2) as i32, top: ((height - cut_h) / 2) as i32, width: cut_w, height: cut_h }
}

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

fn inside(r: Rect, outer: Rect) -> Rect {
    let (width, height) = (r.width.min(outer.width), r.height.min(outer.height));
    Rect {
        left: r.left.clamp(outer.left, outer.left + (outer.width - width) as i32),
        top: r.top.clamp(outer.top, outer.top + (outer.height - height) as i32),
        width,
        height,
    }
}

fn view(crop: Option<Part>, raw: (u32, u32), target: (u32, u32)) -> Rect {
    // The ISP enlarges up to 16 times.
    let least = (target.0.div_ceil(15), target.1.div_ceil(15));
    let part = pixels(crop.unwrap_or([0.0, 0.0, 1.0, 1.0]), raw, least);
    let cut = centre(part.width, part.height, target);
    Rect { left: part.left + cut.left, top: part.top + cut.top, ..cut }
}

fn aim(controls: Controls, area: (u32, u32), raw: (u32, u32), mode: Mode) -> Aim {
    let target = (mode.format.width, mode.format.height);
    let shown = view(controls.crop, raw, target);
    let app = view(controls.crop, area, target);
    let part = |w| meter(w, (app, area), (shown, raw));
    (shown, controls.window.map(part), controls.light.or(controls.window).map(part))
}

fn whole((width, height): (u32, u32)) -> Rect {
    Rect { left: 0, top: 0, width, height }
}

/// What a part of the unzoomed picture is of the largest raw size.
fn of_area(part: Part, area: (u32, u32), mode: Mode) -> Part {
    let shown = view(None, area, (mode.format.width, mode.format.height));
    let (width, height) = (f64::from(area.0), f64::from(area.1));
    let (across, down) = (f64::from(shown.width) / width, f64::from(shown.height) / height);
    let (left, top) = (f64::from(shown.left) / width, f64::from(shown.top) / height);
    [left + part[0] * across, top + part[1] * down, part[2] * across, part[3] * down]
}

/// The app shows `app`, a part of the largest raw size, and chose `window` there. This readout can
/// have another shape, but its part `shown` fills the same picture.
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

/// `None` if the other readout does not have it. The parts `from.0` and `to.0` show the same.
fn moved(part: Part, from: (Rect, (u32, u32)), to: (Rect, (u32, u32))) -> Option<Part> {
    let side = |start: f64, length: f64, from: (i32, u32, u32), to: (i32, u32, u32)| {
        let scale = f64::from(to.1) / f64::from(from.1);
        let at = |v: f64| (f64::from(to.0) + (v * f64::from(from.2) - f64::from(from.0)) * scale) / f64::from(to.2);
        let (begin, end) = (at(start).clamp(0.0, 1.0), at(start + length).clamp(0.0, 1.0));
        (end > begin).then_some((begin, end - begin))
    };
    let ((a, (aw, ah)), (b, (bw, bh))) = (from, to);
    let (left, width) = side(part[0], part[2], (a.left, a.width, aw), (b.left, b.width, bw))?;
    let (top, height) = side(part[1], part[3], (a.top, a.height, ah), (b.top, b.height, bh))?;
    Some([left, top, width, height])
}

impl<C, I> Running<C, I> {
    fn faces(&self) -> Vec<Part> {
        let session = self.parts.as_ref().and_then(|p| p.session.as_ref());
        session.map_or(vec![], |s| s.faces().to_vec())
    }

    /// How long the sensor may be silent. A photo by hand can take ten seconds.
    fn patience(&self) -> Duration {
        let longest = self.parts.as_ref().map_or(0.0, |p| p.started.control.longest_frame_ns());
        STALLED + Duration::from_nanos(longest as u64)
    }

    fn control(&mut self, change: impl FnOnce(&mut ControlLoop)) {
        if let Some(parts) = &mut self.parts {
            change(&mut parts.started.control);
        }
    }
}

impl<C: HardwareIspBackend, I: SoftIsp<Error = io::Error> + Send + 'static> Running<C, I> {
    fn advance(&mut self, tuning: Option<&Tuning>, finished: &mut Vec<Finished>) -> io::Result<()> {
        self.collect(finished)?;
        let Some(Parts { isp, capture, started, session }) = &mut self.parts else { return Ok(()) };
        if self.processing.front().is_some_and(|p| p.since.elapsed() > GPU_STUCK) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the GPU does not finish"));
        }
        if started.direct {
            for buffer in self.free.drain(..) {
                capture.queue_request(buffer, &FrameControls::default()).map_err(io::Error::other)?;
            }
        }
        let mut frames = vec![];
        while let Some(frame) = capture.handle_frame_done().map_err(io::Error::other)? {
            frames.push(frame);
        }
        if started.processed {
            while let Some(stats) = capture.take_statistics().map_err(io::Error::other)? {
                let used = started.control.processing(stats.sequence);
                started.control.measured(&stats, &used);
            }
        }
        let exchanged = session.as_mut().map(|s| s.advance(&mut started.control, capture, started.aim));
        if let Some(Err(e)) = exchanged {
            let failed = session.take();
            if failed.as_ref().is_some_and(|s| s.decision().merge.is_some()) {
                return Err(e);
            }
            failed.into_iter().for_each(|s| s.fail(&mut started.control, &e));
        }
        // The sensor's delay counts from the newest frame. Several can wait when the caller was busy.
        let captured = capture.captured();
        let newest = captured.map(|(sequence, _)| sequence);
        let since = |start: i64| now_ns().saturating_sub(start).max(0) as f64;
        if session.is_none() && newest.is_some_and(|sequence| sequence >= PHOTO_FRAMES) {
            started.control.unfollow();
        }
        if let Some((sequence, start)) = captured.filter(|_| started.line_ns > 0.) {
            if let Some(asked) = started.control.frame_done(sequence, since(start)) {
                let taken = capture.set_controls(&controls(asked)).map_err(io::Error::other)?;
                started.control.accepted(settings(&taken, asked), since(start));
            }
        }
        if let (true, Some(newest)) = (started.processed, newest) {
            // Both the sensor and the image processor show new settings in the second frame.
            let used = started.control.processing(newest + 2);
            let focus = session.as_ref().and_then(Session::windows);
            let shading_gains = session.as_ref().zip(used.decided_from).and_then(|(s, frame)| s.shading_gains(frame));
            let settings = IspSettings {
                focus,
                shading_gains,
                ..isp_settings(tuning, &used, started.raw, started.line_ns, started.aim)
            };
            capture.set_isp(&settings).map_err(io::Error::other)?;
        }
        if let Some(flash) = &mut self.flash {
            let faces = session.as_ref().map_or(vec![], |s| s.faces().to_vec());
            let control = &mut started.control;
            let goes_on = flash.advance(&mut self.led, session.as_mut(), control, &mut self.photos, newest, &faces);
            if !matches!(goes_on, Ok(true)) {
                self.led.off();
                if let Err(e) = goes_on {
                    eprintln!("a photo without flash: {e}");
                    if flash.began() {
                        control.series([]);
                        self.photos.no_light(capture)?;
                    }
                }
                match self.flash.take().and_then(Lighting::give_up) {
                    Some((reply, true)) => self.all_pixels = Some(Whole::Photo(reply)),
                    Some((reply, false)) => self.photos.ask(reply, false, faces),
                    None => {}
                }
            }
        }
        let (line_ns, shown) = (started.line_ns, started.aim.0);
        if let Some(newest) = newest {
            let zoom = (started.raw.0 as f32 / shown.width as f32).min(started.raw.1 as f32 / shown.height as f32);
            let own = || photos::scene(&started.control.processing(newest), line_ns, zoom);
            let service = |d: &Decision| Scene {
                lux: d.light.lux,
                gain: d.light.gain,
                contrast: d.light.contrast,
                bright: d.bright,
                zoom,
            };
            self.photos.look(session.as_ref().map_or_else(own, |s| service(s.decision())));
        }
        let shading = session.as_ref().and_then(Session::photo_shading);
        let taken = Taken { tuning, line_ns, shown, shading, recording: records(self.mode) };
        self.photos.advance(capture, &mut started.control, taken, |stops| {
            let session = session.as_mut().ok_or_else(|| io::Error::other("no control service"))?;
            session.series(stops)
        })?;
        if self.flash.as_ref().is_some_and(Lighting::shines) && !self.photos.waits_for_light() {
            self.led.off();
            started.control.series([]);
            self.flash = None;
        }
        let (good, bad): (Vec<_>, Vec<_>) =
            frames.into_iter().partition(|f| !f.corrupt && f.bytes_used >= started.size);
        if !good.is_empty() {
            self.last_frame = Instant::now();
        }
        // The viewfinder pauses while a photo needs other exposures.
        let (hidden, good): (Vec<_>, Vec<_>) =
            good.into_iter().partition(|f| started.control.processing(f.sequence).series.is_some());
        self.waiting.extend(good);
        let room =
            if started.direct { self.waiting.len() } else { (PROCESSING - self.processing.len()).min(self.free.len()) };
        let patience = match self.mode {
            mode if slow(mode) => SLOW_BUFFERS as usize / 2,
            mode if records(mode) => 2,
            _ => 0,
        };
        let skip = self.waiting.len().saturating_sub(room + patience);
        for frame in bad.into_iter().chain(hidden).chain(self.waiting.drain(..skip)) {
            requeue(capture, &frame)?;
        }
        let mut last = None;
        for frame in self.waiting.drain(..room.min(self.waiting.len())) {
            let output = if started.direct { frame.index } else { self.free[0] };
            let used = started.control.processing(frame.sequence);
            let whole = view(None, started.raw, (self.mode.format.width, self.mode.format.height));
            let mut zoom = f64::from(whole.width) / f64::from(started.aim.0.width);
            if started.processed && !started.direct {
                let mut locate = |part| capture.locate(frame.sequence, part).map_err(io::Error::other);
                let part = locate(started.aim.0)?;
                isp.set_crop(Some(part))?;
                let own = capture.shown(frame.sequence).map_err(io::Error::other)?;
                let all = capture.locate(frame.sequence, own).map_err(io::Error::other)?;
                let columns = f64::from(own.width) * f64::from(part.width) / f64::from(all.width);
                zoom = f64::from(whole.width) / columns;
            }
            let params = IspParams {
                black_level: black_level(tuning, started.raw, used.exposure.gain),
                digital_gain: used.digital_gain,
                white_balance: used.white_balance,
                colour_matrix: used.colour_matrix,
                shading_mix: used.shading_mix,
                noise: tuning.map_or([0.; 2], |t| t.variance(started.raw, used.exposure.gain)),
                demosaic: Demosaic::Bilinear,
                meter: started.aim.1,
            };
            if !started.direct {
                isp.submit(frame.sequence, frame.index, output, &params)?;
                self.free.pop_front();
            }
            self.processing.push_back(Submitted { frame, output, zoom, since: Instant::now(), used });
            last = Some(frame);
        }
        // This takes about as long as the GPU does for the same frame, so do it meanwhile. `collect`
        // gives the buffer back.
        if let (Some(session), Some(newest)) = (session, last) {
            session.look(&newest, capture);
        }
        self.collect(finished)
    }

    fn collect(&mut self, finished: &mut Vec<Finished>) -> io::Result<()> {
        let Some(Parts { isp, capture, started, .. }) = &mut self.parts else { return Ok(()) };
        while let Some(stats) =
            if started.direct { (!self.processing.is_empty()).then_some(None) } else { isp.finish()?.map(Some) }
        {
            let Submitted { frame, output: buffer, zoom, used, .. } =
                self.processing.pop_front().ok_or_else(|| io::Error::other("the ISP finished an unknown frame"))?;
            if let Some(stats) = stats {
                started.control.measured(&stats, &used);
            }
            self.used = Some(used);
            let exposure_us = f64::from(used.exposure.lines) * started.line_ns / 1000.0;
            self.pictures.push_back((frame.timestamp_ns, exposure_us.round() as u32, zoom.max(1.0)));
            self.pictures.drain(..self.pictures.len().saturating_sub(PICTURES));
            let sequence = self.first_sequence.wrapping_add(frame.sequence);
            self.next_sequence = sequence.wrapping_add(1);
            // Before `requeue`, which can fail. The picture is good in any case.
            let light = used.light.filter(|l| l.tones == Some(FLAT)).and_then(|l| l.notes).map(|notes| {
                let sensor = f64::from(used.exposure.lines) * started.line_ns / 1e6 * f64::from(used.exposure.gain);
                let mut light = [sensor as f32, used.digital_gain].to_vec();
                light.extend(notes);
                light.try_into().unwrap()
            });
            finished.push(Finished { buffer, sequence, timestamp_ns: frame.timestamp_ns, light });
            self.lent.insert(buffer);
            if !started.direct {
                requeue(capture, &frame)?;
            }
            self.restarts = 0;
        }
        Ok(())
    }

    fn drain(&mut self) -> io::Result<()> {
        self.led.off();
        match self.flash.take_if(|flash| flash.began()).and_then(Lighting::give_up) {
            Some((reply, true)) => self.all_pixels = Some(Whole::Photo(reply)),
            Some((reply, false)) => self.photos.ask(reply, false, vec![]),
            None => {}
        }
        self.waiting.clear();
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
        // The next start hands out those that the image processor had.
        self.free = (0..self.outputs.len() as u32).filter(|buffer| !self.lent.contains(buffer)).collect();
        Ok(())
    }

    fn close(self) -> (Option<(Reached, f64)>, io::Result<()>) {
        let Some(Parts { isp, mut capture, started, .. }) = self.parts else { return (None, Ok(())) };
        let stopped = capture.teardown().map_err(io::Error::other);
        if !self.processing.is_empty() {
            // The ISP waits for its work when it is dropped, forever if the GPU hangs. It
            // holds on to all buffers of that work.
            let _ = thread::Builder::new().name("parfocal-gpu".into()).spawn(move || drop(isp));
        }
        (Some((started.control.reached(), started.line_ns)), stopped)
    }
}

fn requeue(capture: &mut impl PipelineBackend, frame: &Frame) -> io::Result<()> {
    capture.queue_request(frame.index, &FrameControls::default()).map_err(io::Error::other)?;
    Ok(())
}

impl SoftIspCamera {
    pub(crate) fn start_with(&mut self, mode: Mode, outputs: Arc<[DmaBuf]>) -> io::Result<()> {
        self.stop();
        if self.stopped.is_some_and(|at| at.elapsed() > SAME_APP) {
            let automatic = self.reached.filter(|_| !self.manual_exposure);
            self.reached = automatic.map(|(r, line_ns)| (r.exposure.into(), line_ns));
        }
        self.forget();
        self.starting(mode, outputs);
        self.try_start()
    }

    fn starting(&mut self, mode: Mode, outputs: Arc<[DmaBuf]>) {
        let (raws, hdr) = (self.raws(mode), self.merges(mode));
        self.running = Some(Running {
            mode,
            parts: None,
            worker: None,
            start_by: Instant::now() + STARTUP,
            cancelled: Arc::default(),
            free: (0..outputs.len() as u32).collect(),
            lent: HashSet::new(),
            outputs,
            waiting: VecDeque::new(),
            processing: VecDeque::new(),
            photos: Photos::new(
                &self.stock.photos,
                &self.stock.merged,
                self.photo_mode,
                self.lending,
                self.queue.clone(),
            ),
            all_pixels: None,
            flash: None,
            led: Led::new(self.flash.clone()),
            raws,
            hdr,
            used: None,
            pictures: VecDeque::new(),
            last_frame: Instant::now(),
            restarts: 0,
            first_sequence: 0,
            next_sequence: 0,
        });
    }
}

pub(crate) fn allocate(mode: Mode) -> io::Result<Arc<[DmaBuf]>> {
    // From the heap and not from the GPU, whose memory has no CPU cache: recorders copy every picture.
    let output = |_| DmaBuf::allocate(mode.format.size as usize).map_err(io::Error::other);
    (0..pool(mode)).map(output).collect()
}

impl CameraStream for SoftIspCamera {
    fn start(&mut self, mode: Mode) -> io::Result<()> {
        self.start_with(mode, allocate(mode)?)
    }

    fn buffers(&self) -> &[DmaBuf] {
        self.running.as_ref().map_or(&[], |r| &r.outputs)
    }

    fn release(&mut self, buffer: u32) -> io::Result<()> {
        let Some(r) = &mut self.running else { return Ok(()) };
        if buffer as usize >= r.outputs.len() || !r.lent.remove(&buffer) {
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
        self.expires = Some(Instant::now() + SAME_APP);
        let used = self.wanted();
        self.manual_exposure = used.exposure_us.is_some() || used.gain.is_some();
        r.cancelled.store(true, Ordering::Relaxed);
        if r.parts.is_none() {
            return;
        }
        if let Some(session) = r.parts.as_mut().and_then(|p| p.session.take()) {
            *self.device.kept.lock().unwrap() = session.keep();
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
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::service::{
        tests::{greeting, reply, serve},
        Fields, COMPLETE, LENS, PHOTO,
    };
    use parfocal_3a::FrameStats;
    use parfocal_discovery::FocusSocket;
    use parfocal_pipeline::{ControlTiming, PhaseFrame, RawStatistics, FOCUS_BLOCK};
    use parfocal_v4l2::BayerOrder;

    pub(crate) fn camera() -> SoftIspCamera {
        use parfocal_discovery::Roots;
        use parfocal_v4l2::{DeviceInfo, RawTopology};

        let info =
            DeviceInfo { driver: "test".into(), model: String::new(), bus_info: String::new(), media_version: 0 };
        let graph =
            MediaGraph::build(&Roots::default(), (1, 3), info, RawTopology::default().parse().unwrap()).unwrap();
        let camera = Camera { id: "test".into(), sensor: 1, csiphy: None, lens: None, flash: None };
        SoftIspCamera::new(SharedDevice::new("unused".into()), Arc::new(graph), camera, None, (1280, 720))
    }

    fn blocked_start(camera: &mut SoftIspCamera) -> mpsc::Sender<()> {
        let (hold, wait) = mpsc::channel::<()>();
        camera.starting(output_modes(&[(1280, 720)])[0], [].into());
        let r = camera.running.as_mut().unwrap();
        assert!(camera.device.reserve(1, &r.cancelled));
        r.worker = Some(
            start_worker(r.cancelled.clone(), move || {
                let _ = wait.recv_timeout(Duration::from_secs(2));
                Err(io::ErrorKind::Interrupted.into())
            })
            .unwrap(),
        );
        hold
    }

    #[test]
    fn a_stuck_start_has_its_own_deadline() {
        let mut camera = camera();
        let _hold = blocked_start(&mut camera);
        let r = camera.running.as_mut().unwrap();
        r.last_frame -= STALLED;
        r.start_by -= STALLED;
        assert!(camera.process().unwrap().is_empty());
        camera.running.as_mut().unwrap().start_by -= STARTUP;
        assert_eq!(camera.process().unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(camera.running.as_ref().unwrap().cancelled.load(Ordering::Relaxed));
    }

    #[test]
    fn dropping_a_camera_during_start_does_not_wait_for_the_driver() {
        let mut camera = camera();
        let hold = blocked_start(&mut camera);
        let device = camera.device.clone();
        let begin = Instant::now();
        camera.stop();
        camera.starting(output_modes(&[(1280, 720)])[0], [].into());
        assert!(camera.process().unwrap().is_empty());
        assert!(camera.running.as_ref().unwrap().worker.is_none());
        drop(camera);
        assert!(begin.elapsed() < Duration::from_millis(500));
        assert!(!device.reserve(1, &Arc::default()));
        assert!(device.reserve(2, &Arc::default()));
        drop(hold);
        while !device.reserve(1, &Arc::default()) {
            assert!(begin.elapsed() < Duration::from_secs(1));
            thread::yield_now();
        }
    }

    #[test]
    fn the_control_services_work_for_one_camera() {
        let (serving, first, second) = (Serving::default(), Arc::default(), Arc::default());
        assert!(serving.claim(&first, Duration::ZERO) && serving.claim(&first, Duration::ZERO));
        assert!(!serving.claim(&second, Duration::ZERO));
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(50));
                first.store(true, Ordering::Relaxed);
            });
            assert!(serving.claim(&second, Duration::from_secs(5)));
        });
        drop(second);
        assert!(serving.claim(&Arc::default(), Duration::ZERO));
    }

    #[test]
    fn damaged_stock_tuning_does_not_enable_a_mode() {
        let dir = std::env::temp_dir().join(format!("parfocal-{}-stock", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("test.toml");
        fs::write(dir.join("test.tree"), b"d\0\0\0\0").unwrap();
        fs::write(dir.join("test-videohdr.tree"), b"d\x01").unwrap();
        fs::write(dir.join("test-video60.tree"), b"n").unwrap();
        fs::write(dir.join("test-video4k.tree"), b"d\0\0\0\0trailing").unwrap();
        fs::File::create(dir.join("test-photo.tree")).unwrap().set_len(4 * 1024 * 1024 + 1).unwrap();
        fs::create_dir(dir.join("test-video.tree")).unwrap();
        let mut warnings = Vec::new();
        let stock = StockTuning::scan(&path, |warning| warnings.push(warning));
        fs::remove_dir_all(dir).unwrap();
        assert!(stock.pictures.is_some() && stock.slow.is_none());
        assert!(stock.hdr.is_none() && stock.photos.is_none() && stock.video.is_none());
        assert!(stock.fast.is_none() && stock.uhd.is_none());
        assert_eq!(warnings.len(), 5);
        for what in ["video", "video60", "video4k", "videohdr", "photo"] {
            assert!(warnings.iter().any(|w| w.contains(&format!("test-{what}.tree: "))));
        }
    }

    #[test]
    fn offered_sizes_fit_the_sensor() {
        let sizes = |raw: &[(u32, u32)]| -> Vec<_> {
            output_modes(raw).iter().step_by(3).map(|m| (m.format.width, m.format.height)).collect()
        };
        let s5kgw1p = sizes(&[(4624, 3468), (2000, 1128), (9248, 6936)]);
        assert_eq!(s5kgw1p, [(1920, 1080), VIDEO, (1280, 720), (1440, 1080), (1280, 960), (640, 480), (4608, 3456)]);
        assert_eq!(sizes(&[(1296, 972)]), [(1280, 720), (1280, 960), (640, 480)]);
        assert_eq!(sizes(&[]), []);
        assert_eq!(sizes(&[(0, 480), (640, 0)]), []);
    }

    #[test]
    fn each_size_gets_its_processors() {
        let tree = |name: &str| Some(Arc::from(name.as_bytes()));
        let all = StockTuning {
            pictures: tree("pictures"),
            video: tree("video"),
            uhd: tree("uhd"),
            fast: tree("fast"),
            slow: tree("slow"),
            hdr: None,
            steady: tree("steady"),
            photos: tree("photos"),
            merged: None,
            all_pixels: None,
            own: false,
        };
        let plan =
            |stock: &StockTuning, w, h| stock.plan(Mode { format: output_format(w, h, NV12).unwrap(), fps: (30, 1) });
        let size = (1440, 1080);
        assert_eq!(plan(&all, 1440, 1080), (Some(StreamUse::Processed { size }), all.pictures.clone()));
        assert_eq!(plan(&all, VIDEO.0, VIDEO.1), (Some(StreamUse::Processed { size: VIDEO }), all.video.clone()));
        assert_eq!(plan(&all, UHD.0, UHD.1), (Some(StreamUse::Processed { size: UHD }), all.uhd.clone()));
        assert_eq!(plan(&StockTuning { uhd: None, ..all.clone() }, UHD.0, UHD.1).1, all.video);
        let size = (2016, 1512);
        assert_eq!(plan(&all, 2016, 1512), (Some(StreamUse::Processed { size }), all.pictures.clone()));
        let size = (2016, 1136);
        assert_eq!(plan(&all, 2016, 1136), (Some(StreamUse::Processed { size }), all.video.clone()));
        let sixty = Mode { format: output_format(VIDEO.0, VIDEO.1, NV12).unwrap(), fps: (60, 1) };
        assert_eq!(all.plan(sixty), (Some(StreamUse::Processed { size: VIDEO }), all.fast.clone()));
        let slow = Mode { format: output_format(HD.0, HD.1, NV12).unwrap(), fps: (240, 1) };
        assert_eq!(all.plan(slow), (Some(StreamUse::Processed { size: HD }), all.slow.clone()));
        assert_eq!(plan(&all, HD.0, HD.1), (Some(StreamUse::Processed { size: VIDEO }), all.video.clone()));
        assert_eq!(plan(&all, SQUARE.0, SQUARE.1), (Some(StreamUse::Processed { size: SQUARE }), all.video.clone()));
        for (size, recording) in [(FULL, true), (FULL_VIEW, false)] {
            assert_eq!(plan(&all, size.0, size.1), (Some(StreamUse::Processed { size }), all.uhd.clone()));
            let mode = Mode { format: output_format(size.0, size.1, NV12).unwrap(), fps: (30, 1) };
            assert_eq!(records(mode), recording);
        }
        for size in WHOLE_WIDTH {
            let tree = if size == STEADIEST { &all.steady } else { &all.video };
            assert_eq!(plan(&all, size.0, size.1), (Some(StreamUse::Processed { size }), tree.clone()));
        }
        let modes = all.output_modes(&[(4624, 2604)], &[], true);
        let unsteady = modes.iter().find(|m| (m.format.width, m.format.height) == WHOLE_WIDTH[0]).unwrap().format;
        assert_eq!((unsteady.stride, unsteady.size), (2432, 2432 * 2028));
        let size = (4608, 3456);
        assert_eq!(plan(&all, 4608, 3456), (Some(StreamUse::Photo { size }), all.photos.clone()));
        assert_eq!(plan(&StockTuning { photos: None, ..all }, 4608, 3456).0, None);
    }

    #[test]
    fn own_settings_fill_in_for_missing_ones() {
        let tuning = Tuning::parse(include_str!("../../../data/tuning/samsung,s5kgw1p.toml")).unwrap();
        let filled = |stock: StockTuning| stock.or_own(Some(&tuning), (4624, 3468));
        let own = filled(StockTuning::default());
        for tree in [&own.pictures, &own.photos, &own.uhd, &own.all_pixels] {
            parfocal_pipeline::check_stock_tuning(tree.as_ref().unwrap()).unwrap();
        }
        assert!(own.own && own.video == own.pictures && own.uhd != own.video);
        let sizes = |raw| own.output_modes(&[raw], &[], true).iter().map(|m| m.format.width).collect::<Vec<_>>();
        assert!(sizes((4000, 3000)).contains(&UHD.0) && sizes((4000, 3000)).contains(&FULL.0));
        assert!(
            sizes((3264, 2448)).contains(&HD.0) && sizes((3264, 2448)).iter().all(|w| ![UHD.0, FULL.0].contains(w))
        );
        let imported = filled(StockTuning { video: Some(Arc::from(&b"video"[..])), ..Default::default() });
        assert!(!imported.own && imported.pictures.is_none());
        assert!(StockTuning::default().or_own(None, (4624, 3468)).pictures.is_none());
    }

    #[test]
    fn fast_and_large_video_needs_a_readout() {
        let tree = Some(Arc::from(&b"tree"[..]));
        let stock = StockTuning { video: tree.clone(), fast: tree.clone(), slow: tree, ..Default::default() };
        let service = |fps, sizes: &[(u32, u32)]| ControlService {
            readout: (2016, 1136),
            fps,
            sizes: sizes.to_vec(),
            exposure: Default::default(),
            exposure_video: None,
            exposure_uhd: None,
            exposure_steady: None,
            hdr: false,
            focus: None,
            shading: None,
            faces: None,
        };
        let whole = (2016, 1136);
        let services = [
            service(None, &[whole]),
            service(Some(60), &[]),
            service(Some(120), &[VIDEO, whole]),
            service(Some(240), &[]),
        ];
        let modes = |raw: &[(u32, u32)], enlarge| -> Vec<_> {
            let modes = stock.output_modes(raw, &services, enlarge);
            modes.iter().map(|m| ((m.format.width, m.format.height), m.fps.0)).collect()
        };
        let all = [(UHD, 30), (whole, 30), (VIDEO, 60), (VIDEO, 120), (whole, 120), (HD, 240)];
        assert_eq!(modes(&[(4032, 2272), (2016, 1136)], false), all);
        assert_eq!(modes(&[(3264, 2448)], true), all[..1]);
        assert_eq!(modes(&[(3264, 2448)], false), []);
        let other = ControlService { readout: (4032, 3024), ..service(None, &[]) };
        let services = [&services[..], &[other]].concat();
        let chosen = |(width, height), fps| {
            let mode = Mode { format: output_format(width, height, NV12).unwrap(), fps: (fps, 1) };
            services_for(&services, mode, false).iter().map(|s| (s.readout, s.fps)).collect::<Vec<_>>()
        };
        assert_eq!(chosen(whole, 30), [(whole, None)]);
        assert_eq!(chosen((1440, 1080), 30), [(whole, None), ((4032, 3024), None)]);
        assert_eq!(chosen(VIDEO, 120), [(whole, Some(120))]);
        let merged = ControlService { readout: (3264, 1836), hdr: true, ..service(None, &[]) };
        let services = [&services[..], &[merged]].concat();
        let mode = Mode { format: output_format(VIDEO.0, VIDEO.1, NV12).unwrap(), fps: (30, 1) };
        let found = |hdr| services_for(&services, mode, hdr).iter().map(|s| s.readout).collect::<Vec<_>>();
        assert_eq!((found(false), found(true)), (vec![whole, (4032, 3024)], vec![(3264, 1836)]));
        let stock = StockTuning { hdr: stock.video.clone(), ..stock };
        assert!(stock.merges(&[(3264, 1836)], &services) && !stock.merges(&[whole], &services));
        assert!(!StockTuning::default().merges(&[(3264, 1836)], &services));
    }

    #[test]
    fn the_user_wins_over_apps() {
        let app = Controls { gain: Some(8.0), lock_gain: true, exposure_compensation: 1.0, ..Default::default() };
        let one_axis = merge(Manual::default(), app, false);
        assert_eq!((one_axis.gain, one_axis.lock_gain, one_axis.lock_time), (Some(8.0), true, false));
        let user = Manual { exposure_us: Some(5000), ..Default::default() };
        let frozen = merge(user, app, false);
        assert_eq!((frozen.exposure_us, frozen.gain), (Some(5000), None));
        assert!(frozen.lock_time && frozen.lock_gain);
        let half = merge(user, app, true);
        assert_eq!((half.exposure_us, half.gain, half.lock_time, half.lock_gain), (Some(5000), None, false, false));
        let locked = merge(Manual { lock_time: true, lock_gain: true, ..user }, app, true);
        assert!(locked.lock_time && locked.lock_gain);
    }

    #[test]
    fn zoom_stays_inside_the_raw_image() {
        let raw = (4624, 3468);
        let whole = view(None, raw, (1920, 1080));
        assert_eq!((whole.left, whole.width, whole.height), (0, 4624, 2600));
        let twice = view(Some([0.25, 0.25, 0.5, 0.5]), raw, (1920, 1080));
        assert_eq!((twice.width, twice.height), (2312, 1300));
        assert!((twice.left + 1156 - 2312).abs() <= 2 && (twice.top + 650 - 1734).abs() <= 2, "{twice:?}");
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
    fn a_tap_over_dbus_counts_from_the_edges_of_the_picture() {
        let (area, raw) = ((4624, 3468), (2000, 1128));
        let mode = Mode { format: output_format(VIDEO.0, VIDEO.1, NV12).unwrap(), fps: (30, 1) };
        for zoom in [1.0, 4.0] {
            let crop = Some([0.5 - 0.5 / zoom, 0.5 - 0.5 / zoom, 1.0 / zoom, 1.0 / zoom]);
            for at in [0.2, 0.5, 0.7] {
                let part = [
                    0.5 + (at - 0.5) / zoom - 0.05 / zoom,
                    0.5 + (at - 0.5) / zoom - 0.05 / zoom,
                    0.1 / zoom,
                    0.1 / zoom,
                ];
                let controls = Controls { crop, window: Some(of_area(part, area, mode)), ..Default::default() };
                let (shown, metered, light) = aim(controls, area, raw, mode);
                assert_eq!(light, metered);
                let apart = Controls { light: Some(of_area([0.5; 4], area, mode)), ..controls };
                let (_, focus, light) = aim(apart, area, raw, mode);
                assert!(focus == metered && light != metered);
                let r = metered.unwrap();
                let y = (f64::from(r.top - shown.top) + f64::from(r.height) / 2.0) / f64::from(shown.height);
                assert!((y - at).abs() < 0.01, "{zoom} {at}: {y}");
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
    fn a_face_is_at_the_same_place_in_a_photo_with_all_pixels() {
        let (area, all) = ((4624, 3468), (9248, 6936));
        // The wide readout is a little too low for 1088 lines, which moves the edges by 14 pixels.
        for (raw, target) in [((4624, 2604), VIDEO), ((4624, 3468), (1440, 1080)), ((4624, 3468), VIDEO)] {
            for zoom in [1.0, 2.0] {
                let crop = Some([0.5 - 0.5 / zoom, 0.5 - 0.5 / zoom, 1.0 / zoom, 1.0 / zoom]);
                let (from, to) = ((view(crop, raw, target), raw), (view(crop, all, target), all));
                let (w, h) = (f64::from(raw.0), f64::from(raw.1));
                for (x, pixels) in [(1812.0, 1000.0), (4124.0, 500.0)] {
                    let face = [x / w, (h / 2.0 - 500.0) / h, 1000.0 / w, 1000.0 / h];
                    let got = moved(face, from, to).unwrap();
                    let want = [x / 4624.0, 1234.0 / 3468.0, pixels / 4624.0, 1000.0 / 3468.0];
                    assert!(
                        got.iter().zip(want).all(|(a, b)| (a - b).abs() < 4e-3),
                        "{raw:?} {zoom}: {got:?} {want:?}"
                    );
                }
            }
        }
        let whole = |(width, height)| Rect { left: 0, top: 0, width, height };
        let top = Rect { left: 0, top: 434, ..whole((4624, 2600)) };
        assert_eq!(moved([0.1, 0.0, 0.1, 0.1], (top, area), (whole((4624, 2600)), (4624, 2600))), None);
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
        statistics: VecDeque<FrameStats>,
        captured: Option<(u32, i64)>,
        gains: Vec<f32>,
        raws: Vec<DmaBuf>,
        raws_ready: VecDeque<u32>,
        raw_times: VecDeque<i64>,
        raw_statistics: VecDeque<RawStatistics>,
        raws_given: Vec<u32>,
        crop: Option<u32>,
    }

    #[derive(Default)]
    struct FakeIsp {
        busy: VecDeque<u32>,
        works: bool,
        fail_submit: bool,
        hang: Hang,
        crop: Option<Rect>,
    }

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
        ) -> parfocal_pipeline::Result<StreamConfig> {
            unreachable!()
        }
        fn allocate_dmabufs(&mut self, _: u32) -> parfocal_pipeline::Result<&[DmaBuf]> {
            unreachable!()
        }
        fn set_controls(&mut self, controls: &FrameControls) -> parfocal_pipeline::Result<FrameControls> {
            self.writes.push(*controls);
            Ok(*controls)
        }
        fn queue_request(&mut self, buffer: u32, _: &FrameControls) -> parfocal_pipeline::Result<ControlTiming> {
            if self.fail_queue {
                return Err(parfocal_pipeline::Error::Unsupported("test".into()));
            }
            self.queued.push(buffer);
            Ok(ControlTiming::Delayed)
        }
        fn sensor_state(&self) -> parfocal_pipeline::Result<SensorState> {
            unreachable!()
        }
        fn start(&mut self) -> parfocal_pipeline::Result<()> {
            unreachable!()
        }
        fn poll_fds(&self) -> Vec<BorrowedFd<'_>> {
            vec![]
        }
        fn handle_frame_done(&mut self) -> parfocal_pipeline::Result<Option<Frame>> {
            self.captured = self.ready.back().map(|sequence| (*sequence, now_ns())).or(self.captured);
            Ok(self.ready.pop_front().map(|sequence| Frame {
                index: sequence % CAPTURE_BUFFERS,
                sequence,
                timestamp_ns: sequence.into(),
                bytes_used: 100,
                corrupt: false,
            }))
        }
        fn teardown(&mut self) -> parfocal_pipeline::Result<()> {
            Ok(())
        }
    }

    impl HardwareIspBackend for FakeCapture {
        fn set_tuning(&mut self, _: &[u8]) -> parfocal_pipeline::Result<()> {
            unreachable!()
        }
        fn captured(&mut self) -> Option<(u32, i64)> {
            self.captured.take()
        }
        fn set_isp(&mut self, settings: &IspSettings) -> parfocal_pipeline::Result<()> {
            self.gains.push(settings.digital_gain);
            Ok(())
        }
        fn locate(&mut self, sequence: u32, part: Rect) -> parfocal_pipeline::Result<Rect> {
            let width = (part.width * 1920 / self.crop.unwrap_or(1920)).min(1920);
            Ok(Rect { left: sequence as i32, width, ..part })
        }
        fn shown(&mut self, _: u32) -> parfocal_pipeline::Result<Rect> {
            Ok(Rect { left: 0, top: 0, width: self.crop.unwrap_or(1920), height: 1080 })
        }
        fn take_statistics(&mut self) -> parfocal_pipeline::Result<Option<FrameStats>> {
            Ok(self.statistics.pop_front())
        }
        fn raw_frames(&self) -> Option<(PixelFormat, BayerOrder, &[DmaBuf])> {
            let format = PixelFormat { width: 4, height: 2, fourcc: BayerOrder::RGGB.packed(), stride: 8, size: 16 };
            (!self.raws.is_empty()).then_some((format, BayerOrder::RGGB, &self.raws))
        }
        fn take_raw(&mut self) -> parfocal_pipeline::Result<Option<Frame>> {
            let Some(n) = self.raws_ready.pop_front() else { return Ok(None) };
            let timestamp_ns = self.raw_times.pop_front().unwrap_or(n.into());
            let index = if self.raws.is_empty() { n } else { n % self.raws.len() as u32 };
            Ok(Some(Frame { index, sequence: n, timestamp_ns, bytes_used: 16, corrupt: false }))
        }
        fn give_raw(&mut self, buffer: u32) -> parfocal_pipeline::Result<()> {
            self.raws_given.push(buffer);
            Ok(())
        }
        fn take_raw_statistics(&mut self) -> Option<RawStatistics> {
            self.raw_statistics.pop_front()
        }
        fn set_readouts(&mut self, _: Vec<(u32, u32)>, _: u32, _: bool, _: bool) {
            unreachable!()
        }
        fn take_phase(&mut self, _: u32) -> parfocal_pipeline::Result<Option<PhaseFrame>> {
            Ok(None)
        }
        fn has_phase(&self) -> bool {
            false
        }
    }

    impl SoftIsp for FakeIsp {
        type Error = io::Error;
        fn import_raw(&mut self, _: &[DmaBuf], _: PixelFormat, _: BayerOrder) -> io::Result<()> {
            unreachable!()
        }
        fn import_processed(&mut self, _: &[DmaBuf], _: PixelFormat) -> io::Result<()> {
            unreachable!()
        }
        fn import_output(&mut self, _: &[DmaBuf], _: PixelFormat) -> io::Result<()> {
            unreachable!()
        }
        fn set_crop(&mut self, crop: Option<Rect>) -> io::Result<()> {
            self.crop = crop;
            Ok(())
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
            let stats = |sequence| FrameStats {
                sequence,
                luma_histogram: vec![1, 0],
                mean_rgb: [0.0; 3],
                sharpness: 0.0,
                cells: Default::default(),
            };
            Ok(if self.works { self.busy.pop_front().map(stats) } else { None })
        }
    }

    fn range() -> SensorRange {
        SensorRange {
            height: 1080,
            line_ns: 15_000.0,
            min_exposure_lines: 1,
            exposure_margin: 10,
            vblank: (20, 9000),
            gain_code: (0, 0),
            exposure_step: 1,
            vblank_step: 1,
            gain_step: 1,
            digital_gain: None,
            focus: None,
        }
    }

    fn running() -> Running<FakeCapture, FakeIsp> {
        let range = range();
        let frame_ns = (1e9 / 30.0, SLOW_FRAME_NS);
        Running {
            mode: output_modes(&[(1920, 1080)])[0],
            parts: Some(Parts {
                isp: FakeIsp { works: true, ..Default::default() },
                capture: FakeCapture::default(),
                session: None,
                started: Started {
                    control: ControlLoop::new(range, None, frame_ns, None).unwrap(),
                    line_ns: range.line_ns,
                    processed: false,
                    direct: false,
                    raw: (1920, 1080),
                    aim: (Rect { left: 0, top: 0, width: 1920, height: 1080 }, None, None),
                    size: 100,
                },
            }),
            worker: None,
            start_by: Instant::now() + STARTUP,
            cancelled: Arc::default(),
            outputs: [].into(),
            free: (0..OUTPUT_BUFFERS).collect(),
            lent: HashSet::new(),
            waiting: VecDeque::new(),
            processing: VecDeque::new(),
            photos: Photos::default(),
            all_pixels: None,
            flash: None,
            led: Led::new(None),
            raws: 0,
            hdr: false,
            used: None,
            pictures: VecDeque::new(),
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
    fn hardware_statistics_set_the_next_frames() {
        let mut r = running();
        let p = parts(&mut r);
        p.started.processed = true;
        p.capture.ready.push_back(5);
        let black = FrameStats {
            sequence: 4,
            luma_histogram: vec![1, 0],
            mean_rgb: [0.0; 3],
            sharpness: 0.0,
            cells: Default::default(),
        };
        p.capture.statistics.push_back(black);
        r.advance(None, &mut vec![]).unwrap();
        let p = parts(&mut r);
        assert_eq!((p.capture.writes.len(), p.capture.gains.len()), (1, 1));
        assert!((p.capture.gains[0] - 1.33).abs() < 0.01, "{:?}", p.capture.gains);
        assert_eq!(p.isp.crop.unwrap().left, 5);
        p.capture.ready.push_back(6);
        r.advance(None, &mut vec![]).unwrap();
        assert_eq!(parts(&mut r).capture.gains.len(), 2);
    }

    #[test]
    fn borrowed_raw_frames_come_back_when_the_loan_is_closed() {
        let mut r = running();
        let (tx, rx) = mpsc::channel();
        let buffer = |_| DmaBuf::from_fd(fs::File::open("/proc/self/exe").unwrap().into()).unwrap();
        parts(&mut r).capture.raws = (0..RAWS + 7).map(buffer).collect();
        parts(&mut r).capture.raws_ready.extend(0..9);
        r.photos.hold = 7;
        r.photos.lend(6, Box::new(move |raws| tx.send(raws).unwrap()));
        r.advance(None, &mut vec![]).unwrap();
        let raws = rx.recv().unwrap().unwrap();
        assert_eq!(raws.frames.iter().map(|f| f.timestamp_ns).collect::<Vec<_>>(), [3, 4, 5, 6, 7, 8]);
        parts(&mut r).capture.raws_ready.extend(9..16);
        r.advance(None, &mut vec![]).unwrap();
        assert_eq!(parts(&mut r).capture.raws_given, [0, 1, 2]);
        drop(raws.lease);
        r.advance(None, &mut vec![]).unwrap();
        assert_eq!(parts(&mut r).capture.raws_given, [0, 1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn a_program_gets_the_exposures_it_asked_for_one_after_the_other() {
        let mut r = running();
        let buffer = |_| DmaBuf::from_fd(fs::File::open("/proc/self/exe").unwrap().into()).unwrap();
        parts(&mut r).capture.raws = (0..RAWS).map(buffer).collect();
        let base = crate::service::tests::decision_for_tests();
        let control = &parts(&mut r).started.control;
        let kinds = [1000.0, 4000.0].map(|us| control.exposed(base, us, 2.0));
        r.photos.expose(&[kinds[0], kinds[1], kinds[1]]);
        let mut got = vec![];
        let (tx, rx) = mpsc::channel();
        for frame in 0..RAWS {
            if !r.photos.exposes() {
                break;
            }
            let tx = tx.clone();
            r.photos.lend(1, Box::new(move |raws: io::Result<_>| tx.send(raws.unwrap()).unwrap()));
            parts(&mut r).capture.raws_ready.push_back(frame);
            parts(&mut r).capture.ready.push_back(frame);
            r.advance(None, &mut vec![]).unwrap();
            got.extend(rx.try_iter().flat_map(|raws| raws.frames).map(|f| f.used.exposure.lines));
        }
        assert_eq!(got, [0, 1, 1].map(|n: usize| kinds[n].exposure_lines));
        assert!(!r.photos.busy(), "photos can go on");
    }

    #[test]
    fn a_picture_without_tones_says_how_it_was_exposed() {
        let mut r = running();
        let mut decision = crate::service::tests::decision_for_tests();
        decision.light.notes = Some([2.0; 16]);
        let mut frame = 0;
        let mut light = |tones| {
            decision.light.tones = tones;
            parts(&mut r).started.control.follow(decision);
            let mut finished = vec![];
            for _ in 0..6 {
                parts(&mut r).capture.ready.push_back(frame);
                r.advance(None, &mut finished).unwrap();
                r.free.push_back(finished.last().unwrap().buffer);
                frame += 1;
            }
            finished[5].light
        };
        assert_eq!(light(None), None);
        let got = light(Some(FLAT)).unwrap();
        assert!(got[0] > 0.0 && got[1] > 0.0 && got[2..] == [2.0; 16], "{got:?}");
    }

    #[test]
    fn a_burst_takes_every_third_frame() {
        let mut r = running();
        let (tx, rx) = mpsc::channel();
        let buffer = |_| DmaBuf::from_fd(fs::File::open("/proc/self/exe").unwrap().into()).unwrap();
        parts(&mut r).capture.raws = (0..RAWS).map(buffer).collect();
        for frame in 0..2 {
            parts(&mut r).capture.raws_ready.push_back(frame);
            r.advance(None, &mut vec![]).unwrap();
        }
        for _ in 0..3 {
            let tx = tx.clone();
            r.photos.ask_burst(Box::new(move |photo| tx.send(photo.is_err()).unwrap()));
        }
        for frame in 2..11 {
            parts(&mut r).capture.raws_ready.push_back(frame);
            r.advance(None, &mut vec![]).unwrap();
            if frame % 3 == 2 {
                assert!(rx.recv().unwrap());
            }
            r.advance(None, &mut vec![]).unwrap();
            assert!(rx.try_recv().is_err(), "a photo of frame {frame}");
        }
        while r.photos.busy() {
            r.advance(None, &mut vec![]).unwrap();
        }
        let mut given = parts(&mut r).capture.raws_given.clone();
        given.sort();
        assert!([2, 5, 8].iter().all(|frame| given.contains(frame)), "{given:?}");
    }

    fn settle(r: &mut Running<FakeCapture, FakeIsp>) {
        let control = &mut parts(r).started.control;
        let start = Reached { settled: true, ..control.reached() };
        *control = ControlLoop::new(range(), None, (1e9 / 30.0, SLOW_FRAME_NS), Some(start)).unwrap();
    }

    #[test]
    fn a_photo_leaves_buffers_for_the_stream() {
        let mut r = running();
        let (tx, rx) = mpsc::channel();
        parts(&mut r).capture.raws =
            (0..3).map(|_| DmaBuf::from_fd(fs::File::open("/proc/self/exe").unwrap().into()).unwrap()).collect();
        r.photos.ask(Box::new(move |photo| tx.send(photo.unwrap_err().kind()).unwrap()), false, vec![]);
        r.advance(None, &mut vec![]).unwrap();
        assert!(rx.try_recv().is_err() && r.photos.collecting(), "waits for the first exposure");
        settle(&mut r);
        parts(&mut r).capture.raws_ready.extend(0..3);
        r.advance(None, &mut vec![]).unwrap();
        assert_eq!(rx.try_recv(), Ok(io::ErrorKind::ResourceBusy));
        assert_eq!(parts(&mut r).capture.raws_given, [0, 1, 2]);
        assert!(!r.photos.collecting());
    }

    #[test]
    fn a_photo_without_raw_frames_fails() {
        let mut r = running();
        settle(&mut r);
        let (tx, rx) = mpsc::channel();
        parts(&mut r).capture.raws =
            (0..RAWS).map(|_| DmaBuf::from_fd(fs::File::open("/proc/self/exe").unwrap().into()).unwrap()).collect();
        r.photos.ask(Box::new(move |photo| tx.send(photo.err().map(|e| e.kind())).unwrap()), false, vec![]);
        r.advance(None, &mut vec![]).unwrap();
        r.photos.age(Duration::from_secs(15));
        r.advance(None, &mut vec![]).unwrap();
        assert!(rx.try_recv().is_err() && r.photos.busy(), "ten seconds by hand are no reason to give up");
        r.photos.age(Duration::from_secs(10));
        r.advance(None, &mut vec![]).unwrap();
        assert_eq!(rx.try_recv(), Ok(Some(io::ErrorKind::TimedOut)));
        assert!(!r.photos.busy(), "the next one can come");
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

    #[test]
    fn recorders_in_4k_get_the_larger_pool() {
        let count =
            |width, height, fps| pool(Mode { format: output_format(width, height, NV12).unwrap(), fps: (fps, 1) });
        let large = [(3840, 2176, 30), (4032, 2272, 30), (1920, 1088, 60), (1280, 736, 240)];
        assert!(large.iter().all(|&(w, h, fps)| count(w, h, fps) == MORE_BUFFERS));
        assert!([(4032, 3024, 15), (2016, 1136, 30)].iter().all(|&(w, h, fps)| count(w, h, fps) == OUTPUT_BUFFERS));
    }

    #[test]
    fn a_direct_output_already_back_at_the_processor_cannot_be_returned_twice() {
        let mut camera = camera();
        let output = DmaBuf::from_fd(fs::File::open("/proc/self/exe").unwrap().into()).unwrap();
        camera.starting(output_modes(&[(1280, 720)])[0], [output].into());
        let r = camera.running.as_mut().unwrap();
        r.free.clear();
        r.lent.insert(0);
        camera.release(0).unwrap();
        camera.running.as_mut().unwrap().free.clear();
        assert_eq!(camera.release(0).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(camera.running.as_ref().unwrap().free.is_empty());
    }

    #[test]
    fn the_image_processor_writes_for_the_recorder() {
        let mut r = running();
        let p = parts(&mut r);
        (p.started.processed, p.started.direct, p.isp.fail_submit) = (true, true, true);
        let mut finished = vec![];
        r.advance(None, &mut finished).unwrap();
        assert_eq!(parts(&mut r).capture.queued, (0..OUTPUT_BUFFERS).collect::<Vec<_>>());
        parts(&mut r).capture.ready.extend(0..3);
        r.advance(None, &mut finished).unwrap();
        assert_eq!(finished.iter().map(|f| (f.buffer, f.sequence)).collect::<Vec<_>>(), [(0, 0), (1, 1), (2, 2)]);
        assert_eq!(parts(&mut r).capture.queued.len(), OUTPUT_BUFFERS as usize, "the clients have them");
        r.lent.remove(&1);
        r.free.push_back(1);
        r.advance(None, &mut finished).unwrap();
        assert_eq!(parts(&mut r).capture.queued.last(), Some(&1));
        r.outputs = (0..OUTPUT_BUFFERS)
            .map(|_| DmaBuf::from_fd(fs::File::open("/proc/self/exe").unwrap().into()).unwrap())
            .collect();
        r.drain().unwrap();
        assert_eq!(r.free, [1, 3, 4, 5, 6, 7], "for the next start");
    }

    #[test]
    fn slow_motion_keeps_a_backlog() {
        let mut r = running();
        let mut finished = vec![];
        r.mode.fps = (240, 1);
        parts(&mut r).capture.ready.extend(0..5);
        for _ in 0..3 {
            r.advance(None, &mut finished).unwrap();
        }
        assert_eq!(finished.iter().map(|f| f.sequence).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
        assert_eq!(parts(&mut r).capture.queued.len(), 5, "every raw buffer went back");
        assert_eq!(r.pictures.iter().map(|p| p.0).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn each_picture_says_its_zoom() {
        let mut r = running();
        let mut zoom = |processed, asked, sensor| {
            let p = parts(&mut r);
            p.started.processed = processed;
            p.started.aim.0.width = asked;
            p.capture.crop = Some(sensor);
            p.capture.ready.push_back(p.capture.queued.len() as u32);
            r.advance(None, &mut vec![]).unwrap();
            r.pictures.back().unwrap().2
        };
        assert_eq!(zoom(false, 1920, 1920), 1.0);
        assert_eq!(zoom(false, 640, 1920), 3.0);
        assert_eq!(zoom(true, 960, 1920), 2.0);
        assert_eq!(zoom(true, 960, 960), 2.0);
        assert_eq!(zoom(true, 1920, 960), 2.0);
        assert_eq!(zoom(true, 1920, 1920), 1.0);
    }

    #[test]
    fn a_recording_catches_up() {
        for (size, want) in [(UHD, vec![0, 1, 2, 3]), ((1440, 1080), vec![2, 3])] {
            let mut r = running();
            let mut finished = vec![];
            (r.mode.format.width, r.mode.format.height) = size;
            parts(&mut r).capture.ready.extend(0..4);
            for _ in 0..2 {
                r.advance(None, &mut finished).unwrap();
            }
            assert_eq!(finished.iter().map(|f| f.sequence).collect::<Vec<_>>(), want, "{size:?}");
        }
    }
    /// Number and current for one frame each. The service stays in the state of the lens until it hears
    /// that the search is over.
    const FLASH: [(u32, u32); 13] = [
        (8, 0),
        (1, 0),
        (1, 120),
        (1, 120),
        (LENS, 120),
        (LENS, 120),
        (4, 120),
        (4, 120),
        (4, 120),
        (COMPLETE, 0),
        (COMPLETE, 0),
        (PHOTO, 1500),
        (0, 0),
    ];
    const PHOTO_LINES: u32 = 2000;

    struct Stage {
        r: Running<FakeCapture, FakeIsp>,
        led: PathBuf,
        photo: mpsc::Receiver<io::Result<crate::Photo>>,
        heard: Arc<Mutex<Vec<(u32, u32)>>>,
        frame: u32,
        line_ns: f64,
    }

    impl Drop for Stage {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.led);
        }
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn play_exposure(
        mut client: UnixStream,
        script: Vec<(u32, u32)>,
        ends: Option<usize>,
        heard: Arc<Mutex<Vec<(u32, u32)>>>,
    ) {
        let mut hello = greeting();
        hello[20] = 2 | 4 | 8;
        client.write_all(&hello).unwrap();
        let (mut at, mut name) = (None, [0; 4]);
        while client.read_exact(&mut name).is_ok() {
            let length = match &name {
                b"A3Q3" => 24 + 8,
                b"A3P1" => 4,
                b"A3X1" => 16,
                _ => 24,
            };
            let mut rest = vec![0; length];
            client.read_exact(&mut rest).unwrap();
            let first = Fields(&rest).long(0);
            if &name == b"A3P1" {
                heard.lock().unwrap().push((at.map_or(0, |at: usize| script[at].0), first));
                at = at.or(Some(0));
            }
            if &name != b"A3Q3" {
                continue;
            }
            if at.is_some() && at == ends {
                return;
            }
            let state = at.map(|at| script[at.min(script.len() - 1)]);
            let photo = state.is_some_and(|s| s.0 == PHOTO);
            let (frame, lines) = if photo { (0, PHOTO_LINES) } else { (first + 4, 1000) };
            let mut answer = reply(first, frame, lines);
            answer[3] = b'3';
            answer.resize(84 + 12 + 612, 0);
            if let Some((state, ma)) = state {
                answer.extend([words(&[state, ma]), 5f32.to_le_bytes().to_vec()].concat());
            }
            if client.write_all(&answer).is_err() {
                return;
            }
            let searched = heard.lock().unwrap().iter().any(|h| h.1 == 8);
            let next = |at: usize| script.get(at + 1).is_some_and(|next| next.0 != 4 || script[at].0 == 4 || searched);
            at = at.map(|at| at + usize::from(next(at)));
        }
    }

    fn play_focus(mut client: UnixStream) {
        client.write_all(&[&b"A3H4"[..], &words(&[0, 300]), &[0; 84]].concat()).unwrap();
        let (mut name, mut search) = ([0; 4], 0);
        while client.read_exact(&mut name).is_ok() {
            let mut rest = vec![0; if &name == b"A3F2" { 44 + 8 } else { 36 }];
            client.read_exact(&mut rest).unwrap();
            let fields = Fields(&rest);
            if &name == b"A3F2" {
                search = if fields.long(4) & 16 != 0 { 3 } else { search - i32::from(search > 0) };
                let state = if search > 0 { 1 } else { 2 };
                let head = words(&[0, fields.long(0), 400, state, 0]);
                if client.write_all(&[&b"A3S2"[..], &head, &[0; FOCUS_BLOCK]].concat()).is_err() {
                    return;
                }
            }
        }
    }

    impl Stage {
        fn new(name: &str, script: &[(u32, u32)], ends: Option<usize>, delay: u8) -> Self {
            let led = std::env::temp_dir().join(format!("parfocal-{}-led-{name}", std::process::id()));
            fs::create_dir(&led).unwrap();
            let files = [("brightness", 0), ("max_brightness", 8), ("flash_strobe", 0), ("flash_brightness", 600_000)];
            let more = [("max_flash_brightness", 1_350_000), ("flash_timeout", 1000), ("max_flash_timeout", 1_280_000)];
            for (file, value) in files.into_iter().chain(more) {
                fs::write(led.join(file), format!("{value}\n")).unwrap();
            }
            let heard = Arc::<Mutex<Vec<_>>>::default();
            let (script, told) = (script.to_vec(), heard.clone());
            let (exposure, _) = serve(&format!("{name}-ae"), move |client| play_exposure(client, script, ends, told));
            let (focus, _) = serve(&format!("{name}-af"), play_focus);
            let service = ControlService {
                readout: (4624, 3468),
                fps: None,
                sizes: vec![],
                exposure,
                exposure_video: None,
                exposure_uhd: None,
                exposure_steady: None,
                hdr: false,
                focus: Some(FocusSocket { socket: focus, video: None, start: (365, 251) }),
                shading: None,
                faces: None,
            };
            let range = SensorRange {
                height: 3468,
                line_ns: 9481.0,
                min_exposure_lines: 1,
                exposure_margin: 4,
                vblank: (32, 60_000),
                gain_code: (32, 1024),
                exposure_step: 1,
                vblank_step: 1,
                gain_step: 1,
                digital_gain: Some((256, 4095)),
                focus: Some((187, 759, 251)),
            };
            let tuning = Tuning::parse(include_str!("../../../data/tuning/samsung,s5kgw1p.toml")).unwrap();
            let tuning = Tuning { exposure_delay: Some(delay), gain_delay: Some(delay), ..tuning };
            let mut r = running();
            let p = r.parts.as_mut().unwrap();
            p.started.control = ControlLoop::new(range, Some(&tuning), (33.3e6, 66.6e6), None).unwrap();
            p.started.line_ns = range.line_ns;
            let control = &mut p.started.control;
            p.session = Session::open("test", &[service], (4624, 3468), range.line_ns, None, control, None);
            assert!(p.session.is_some());
            let buffer = |_| DmaBuf::from_fd(fs::File::open("/proc/self/exe").unwrap().into()).unwrap();
            p.capture.raws = (0..RAWS).map(buffer).collect();
            r.led = Led::new(Some(led.clone()));
            Self { r, led, photo: mpsc::channel().1, heard, frame: 0, line_ns: range.line_ns }
        }

        fn ask(&mut self, flash: Flash) {
            let (tx, rx) = mpsc::channel();
            self.r.flash = Some(Lighting::new(Box::new(move |photo| drop(tx.send(photo))), false, flash));
            self.photo = rx;
        }

        fn frame(&mut self, start: i64) {
            let n = self.frame;
            self.frame += 1;
            let capture = &mut parts(&mut self.r).capture;
            capture.ready.push_back(n);
            capture.raws_ready.push_back(n);
            capture.raw_times.push_back(start);
            capture.raw_statistics.push_back(RawStatistics { sequence: n, data: vec![9; 8] });
            self.idle();
            let begin = Instant::now();
            while parts(&mut self.r).session.as_ref().is_some_and(|s| !s.answered()) {
                assert!(begin.elapsed() < Duration::from_secs(5), "no answer");
                thread::sleep(Duration::from_micros(100));
                self.idle();
            }
        }

        fn idle(&mut self) {
            let mut finished = vec![];
            self.r.advance(None, &mut finished).unwrap();
            self.r.free.extend(finished.iter().map(|f| f.buffer));
        }

        fn file(&self, name: &str) -> u32 {
            fs::read_to_string(self.led.join(name)).unwrap().trim().parse().unwrap()
        }

        fn light(&self) -> (u32, u32) {
            (self.file("brightness"), self.file("flash_strobe"))
        }

        fn series(&mut self, frame: u32) -> bool {
            parts(&mut self.r).started.control.processing(frame).series.is_some()
        }

        fn finish(&mut self) {
            for _ in 0..20 {
                self.frame(1);
                if let Ok(photo) = self.photo.try_recv() {
                    assert!(photo.is_err());
                    return;
                }
            }
            // The photo worker may not run during twenty simulated frames.
            assert!(self.photo.recv_timeout(Duration::from_secs(5)).expect("no photo").is_err(), "no tuning");
        }
    }

    #[test]
    fn a_photo_with_flash_is_the_first_frame_in_its_whole_light() {
        for delay in 1..=3 {
            let mut s = Stage::new(&format!("whole{delay}"), &FLASH, None, delay);
            s.frame(1);
            s.ask(Flash::On);
            let (mut torch, mut strobe) = (vec![], None);
            while strobe.is_none() {
                let before = now_ns();
                s.frame(1);
                let newest = s.frame - 1;
                match s.light() {
                    (0, 0) => {}
                    (8, 0) => torch.push(newest),
                    (0, 1) => strobe = Some((before, now_ns(), newest)),
                    other => panic!("{other:?}"),
                }
                assert!(newest < 40);
            }
            // The service hears of the photo after frame 1. Its answer to frame 4 is the first with a
            // current and counts from frame 8, which begins when frame 6 is complete.
            assert_eq!(torch[0], 6, "delay {delay}");
            assert!(torch.windows(2).all(|w| w[1] == w[0] + 1), "{torch:?}");
            let heard = s.heard.lock().unwrap().clone();
            assert_eq!(heard, [(0, 7), (LENS, 8)], "always, with a lens, and later that it is sharp");
            let (before, after, newest) = strobe.unwrap();
            assert!(!s.series(newest) && s.series(newest + 1) && s.series(newest + 2));
            assert_eq!(s.file("flash_brightness"), 1_350_000);
            let time = i64::from(s.file("flash_timeout")) * 1000;
            assert_eq!(time, (4.0 * 3500.0 * s.line_ns) as i64 / 1_000_000 * 1_000_000 + 50_000_000);
            let exposure = (f64::from(PHOTO_LINES) * s.line_ns) as i64;
            let readout = (2.0 * s.line_ns) as i64;
            for bad in [before + exposure - 1, after + time - readout + 1] {
                s.frame(bad);
                assert_eq!(s.light(), (0, 1));
                assert!(s.photo.try_recv().is_err());
            }
            s.frame(after + exposure);
            assert_eq!(s.light(), (0, 0), "off as soon as the photo is there");
            assert!(s.photo.recv_timeout(Duration::from_secs(5)).unwrap().is_err(), "no tuning");
            assert!(s.r.flash.is_none() && s.r.led.is_off());
            for _ in 0..=delay + 1 {
                s.frame(1);
            }
            let last = s.frame - 1;
            assert!(!s.series(last) && !s.r.photos.busy());
            assert_eq!(parts(&mut s.r).started.control.applied(last).exposure_lines, 1000);
            assert_eq!(s.light(), (0, 0));
        }
    }

    #[test]
    fn a_long_photo_by_hand_is_one_frame_and_the_stream_waits_for_it() {
        for (gain, wanted) in [(None, 1.0), (Some(3.0), 3.0)] {
            let mut s = Stage::new(&format!("long{wanted}"), &[(0, 0)], None, 2);
            let control = &mut parts(&mut s.r).started.control;
            control.allow(BY_HAND_US);
            control.set_manual(Manual { exposure_us: Some(500_000), gain, ..Default::default() });
            (0..8).for_each(|_| s.frame(1));
            let lines = |s: &mut Stage, n: u32| parts(&mut s.r).started.control.processing(n).exposure.lines;
            assert_eq!(lines(&mut s, 7), 10_547, "0.1 s");
            assert!(s.r.patience() < STALLED + Duration::from_millis(101));
            let (tx, rx) = mpsc::channel();
            s.r.photos.ask(Box::new(move |photo| drop(tx.send(photo))), false, vec![]);
            s.photo = rx;
            let (mut long, mut waits) = (vec![], Duration::ZERO);
            while s.r.photos.busy() {
                let n = s.frame;
                assert!(n < 20, "no photo");
                s.frame(1);
                waits = waits.max(s.r.patience());
                if s.series(n) {
                    let used = parts(&mut s.r).started.control.processing(n);
                    long.push((used.exposure.lines, (used.exposure.gain * 10.0).round() / 10.0));
                }
            }
            assert_eq!(long, [(52_737, wanted)]);
            assert!(s.photo.try_recv().is_ok() && waits > STALLED + Duration::from_millis(500), "{waits:?}");
            let next = s.frame;
            s.frame(1);
            assert_eq!((s.series(next), lines(&mut s, next)), (false, 10_547));
        }
    }

    #[test]
    fn enough_light_needs_no_flash() {
        let mut s = Stage::new("auto", &[(8, 0), (PHOTO, 0), (0, 0)], None, 2);
        s.ask(Flash::Auto);
        s.finish();
        assert_eq!(s.heard.lock().unwrap()[..], [(0, 5)]);
        assert_eq!((s.light(), s.file("flash_brightness"), s.file("flash_timeout")), ((0, 0), 600_000, 1000));
        assert!(s.r.led.is_off());
    }

    #[test]
    fn a_photo_with_flash_keeps_the_exposure_by_hand() {
        for (i, (exposure_us, flash, wanted)) in
            [(20_000, Flash::On, Some((2109, 2.0))), (20_000, Flash::Auto, None), (200_000, Flash::On, None)]
                .into_iter()
                .enumerate()
        {
            let mut s = Stage::new(&format!("hand{i}"), &FLASH, None, 2);
            let control = &mut parts(&mut s.r).started.control;
            control.allow(BY_HAND_US);
            control.set_manual(Manual { exposure_us: Some(exposure_us), gain: Some(2.0), ..Default::default() });
            s.frame(1);
            s.ask(flash);
            while s.frame < 40 && s.light().1 == 0 {
                s.frame(1);
            }
            assert_eq!(s.light().1, u32::from(wanted.is_some()), "{exposure_us:?} {flash:?}");
            if let Some(wanted) = wanted {
                let used = parts(&mut s.r).started.control.processing(s.frame + 1).exposure;
                assert_eq!((used.lines, (used.gain * 10.0).round() / 10.0), wanted);
            }
        }
    }

    fn play(s: &mut Stage, frames: u32) {
        s.ask(Flash::On);
        while s.frame < frames && s.light().1 == 0 {
            s.frame(1);
        }
    }

    #[test]
    fn a_fault_in_each_state_ends_the_flash() {
        for ends in 0..FLASH.len() - 1 {
            let mut s = Stage::new(&format!("ends{ends}"), &FLASH, Some(ends), 2);
            play(&mut s, 40);
            assert!(parts(&mut s.r).session.is_none());
            assert_eq!((s.light(), s.r.led.is_off()), ((0, 0), true), "{ends}");
            s.finish();
        }
        let whole = 24;
        let mut lit = 0;
        for frames in 1..=whole {
            let mut s = Stage::new(&format!("late{frames}"), &FLASH, None, 2);
            play(&mut s, frames);
            lit += u32::from(!s.r.led.is_off());
            s.r.flash.as_mut().unwrap().since -= Duration::from_secs(11);
            s.idle();
            assert_eq!((s.light(), s.r.led.is_off()), ((0, 0), true), "{frames}");
            s.finish();
            let mut s = Stage::new(&format!("stops{frames}"), &FLASH, None, 2);
            play(&mut s, frames);
            s.r.drain().unwrap();
            assert_eq!((s.light(), s.r.led.is_off()), ((0, 0), true), "{frames}");
            s.r.photos.forget_frames();
            assert!(s.r.photos.busy() || s.r.flash.as_ref().is_some_and(|f| !f.began()));
            let mut s = Stage::new(&format!("gone{frames}"), &FLASH, None, 2);
            play(&mut s, frames);
            s.r = running();
            assert_eq!(s.light(), (0, 0), "{frames}");
        }
        assert!((10..whole).contains(&lit), "the LED was on in {lit} of them");
    }

    #[test]
    fn a_flash_that_does_not_light_is_an_ordinary_photo() {
        // The driver refuses the main flash, for example at a charger.
        let mut s = Stage::new("refused", &FLASH, None, 2);
        fs::remove_file(s.led.join("flash_strobe")).unwrap();
        std::os::unix::fs::symlink("/dev/full", s.led.join("flash_strobe")).unwrap();
        s.ask(Flash::On);
        while s.r.flash.is_some() {
            s.frame(1);
            assert!(s.frame < 40);
        }
        assert_eq!(s.file("brightness"), 0);
        s.finish();
        let mut s = Stage::new("dark", &FLASH, None, 2);
        play(&mut s, 40);
        assert_eq!(s.light(), (0, 1));
        thread::sleep(Duration::from_micros(s.file("flash_timeout").into()) + Duration::from_millis(110));
        s.frame(1);
        assert_eq!((s.light(), s.r.flash.is_none()), ((0, 0), true));
        s.finish();
        let mut s = Stage::new("missing", &FLASH, None, 2);
        fs::remove_file(s.led.join("flash_timeout")).unwrap();
        s.ask(Flash::On);
        s.finish();
        assert!(s.heard.lock().unwrap().is_empty());
        let mut s = Stage::new("locked", &FLASH, None, 2);
        s.r.control(|c| c.set_manual(Manual { lock_time: true, lock_gain: true, ..Default::default() }));
        s.ask(Flash::On);
        s.finish();
        assert!(s.heard.lock().unwrap().is_empty());
    }
}
