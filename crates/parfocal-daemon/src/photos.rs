//! Photos while a stream runs. Its newest raw frames wait here, so that a photo shows the moment
//! when somebody asked for it.

use crate::{shading_service::PhotoShading, stream::isp_settings, Part};
use parfocal_3a::{light_index, ControlLoop, Decision, FocusState, Processing, Tuning};
use parfocal_pipeline::{
    choice::{Choice, Plan, Scene, Wish},
    developer::{Developer, Kind},
    HardwareIspBackend,
};
use parfocal_softisp::output_format;
use parfocal_v4l2::{BayerOrder, DmaBuf, Frame, PixelFormat, Rect};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read, Seek, Write},
    mem,
    ops::Range,
    os::{
        fd::{AsFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

/// A photo takes up to seven raw frames, and one for the night twelve. The driver needs the rest.
pub(crate) const RAWS: u32 = 7 + CAPTURING as u32;
pub(crate) const NIGHT_RAWS: u32 = 12 + CAPTURING as u32;
const CAPTURING: usize = 3;
/// Merged photos want this many frames from before the shutter.
const HELD: usize = 5;
const PATIENCE: Duration = Duration::from_secs(10);
/// So long a photo waits at most for the exposure after the first start of a camera.
const SETTLING: Duration = Duration::from_millis(1500);
/// The original takes every third frame for a burst.
const EVERY: i32 = 3;
/// Photos of a burst at once. While the hardware finishes one, it develops the next.
const WORKERS: usize = 6;
const PHOTOS: usize = 3;
const WAITING: usize = 16;
/// How many frames later than asked an exposure can show.
const LATE: u32 = 6;

#[derive(Debug)]
pub struct Photo {
    /// Ordinary memory, which programs can read like a file.
    pub picture: OwnedFd,
    pub format: PixelFormat,
    pub shown: Rect,
    pub exposure_us: f64,
    pub gain: f32,
    pub frames: u32,
    pub kind: Kind,
    pub light_index: f32,
    /// How many times longer the original exposes the shadows than the highlights, 1 if unknown.
    pub contrast: f32,
    pub wide: bool,
    pub enlarged: bool,
    pub faces: Vec<Part>,
    pub flash: bool,
    /// Start of the frame, in CLOCK_MONOTONIC.
    pub timestamp_ns: i64,
}

pub struct RawFrames {
    pub frames: Vec<RawFrame>,
    /// The sensor gets the buffers back when every copy of this is closed.
    pub lease: OwnedFd,
}

pub struct RawFrame {
    /// A DMA-BUF.
    pub buffer: OwnedFd,
    pub format: PixelFormat,
    pub order: BayerOrder,
    /// Start of the frame, in CLOCK_MONOTONIC.
    pub timestamp_ns: i64,
    /// From the first line to the last.
    pub readout_ns: i64,
    pub used: Processing,
    pub exposure_us: f64,
    /// Now, not when the frame was taken. `None` without automatic focus, and for all pixels.
    pub focus: Option<FocusState>,
}

pub(crate) fn name_of(state: FocusState) -> &'static str {
    match state {
        FocusState::Scanning => "scanning",
        FocusState::Focused => "focused",
        FocusState::Failed => "failed",
    }
}

pub type RawReply = Box<dyn FnOnce(io::Result<RawFrames>) + Send>;

pub type FrameReply = Box<dyn FnOnce(io::Result<RawFrame>) + Send>;

/// Runs in some thread and must not wait.
pub type Reply = Box<dyn FnOnce(io::Result<Photo>) + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Order {
    #[default]
    Normal,
    /// All pixels of a sensor that has four of them for each colour filter. The stream stops for
    /// it. In little light a normal photo gets enlarged.
    Full,
    /// One frame, at least `EVERY` after that of the last order like this. Several can wait.
    Burst,
}

struct Wanted {
    since: Instant,
    reply: Reply,
    enlarge: bool,
    faces: Vec<Part>,
}

struct Series {
    wanted: Option<Wanted>,
    plan: Plan,
    /// Exposures other than the stream's. The number of a frame says which one it has.
    exposures: Vec<Decision>,
    missing: VecDeque<Option<u8>>,
    frames: Vec<(Frame, Processing)>,
    since: Instant,
    asked: Option<u32>,
    /// When the flash is on, in CLOCK_MONOTONIC. That is never before `light` was called.
    lit: Option<Range<i64>>,
}

/// Workers can outlive a stream.
#[derive(Default)]
pub(crate) struct Queue {
    normal: Arc<()>,
    burst: Arc<()>,
    alone: Arc<()>,
}

impl Queue {
    fn workers(&self) -> usize {
        Arc::strong_count(&self.normal) + Arc::strong_count(&self.burst) - 2
    }
}

#[derive(Default)]
pub(crate) struct Photos {
    tuning: Option<Arc<[u8]>>,
    merged: Option<Arc<[u8]>>,
    choice: Option<Choice>,
    pub mode: Wish,
    scene: Option<Scene>,
    wanted: Option<Wanted>,
    series: Option<Series>,
    queue: Arc<Queue>,
    whole: Arc<()>,
    held: VecDeque<(Frame, Processing)>,
    unused: Vec<u32>,
    burst: VecDeque<Reply>,
    burst_frame: Option<u32>,
    pub hold: usize,
    borrower: Option<(usize, RawReply)>,
    away: Vec<(UnixStream, Vec<u32>)>,
    lent: Vec<(u32, Weak<()>)>,
}

pub(crate) struct Taken<'a> {
    pub recording: bool,
    pub tuning: Option<&'a Tuning>,
    pub line_ns: f64,
    pub shown: Rect,
    pub shading: Option<PhotoShading>,
}

impl Photos {
    pub fn new(
        tuning: &Option<Arc<[u8]>>,
        merged: &Option<Arc<[u8]>>,
        mode: Wish,
        hold: u32,
        queue: Arc<Queue>,
    ) -> Self {
        let choice = merged.as_ref().map(|data| Choice::new(data)).transpose();
        let choice = choice.inspect_err(|e| eprintln!("photos of one frame only: {e}")).ok().flatten();
        Self {
            tuning: tuning.clone(),
            merged: merged.clone(),
            choice,
            mode,
            queue,
            hold: hold as usize,
            ..Default::default()
        }
    }

    pub fn collecting(&self) -> bool {
        self.wanted.is_some()
            || self.series.as_ref().is_some_and(|s| s.wanted.is_some())
            || !self.burst.is_empty()
            || Arc::strong_count(&self.whole) > 1
    }

    pub fn busy(&self) -> bool {
        !self.fits(Order::Full)
    }

    pub fn fits(&self, order: Order) -> bool {
        if self.wanted.is_some()
            || self.series.is_some()
            || self.borrower.is_some()
            || Arc::strong_count(&self.queue.alone) > 1
        {
            return false;
        }
        let workers = self.queue.workers();
        match order {
            Order::Burst => self.burst.len() < WAITING && Arc::strong_count(&self.queue.normal) == 1,
            Order::Normal => self.burst.is_empty() && Arc::strong_count(&self.queue.burst) == 1 && workers < PHOTOS,
            Order::Full => self.burst.is_empty() && workers == 0,
        }
    }

    pub fn alone<T: 'static>(&self, reply: Box<dyn FnOnce(T) + Send>) -> Box<dyn FnOnce(T) + Send> {
        let reservation = self.queue.alone.clone();
        Box::new(move |result| {
            drop(reservation);
            reply(result);
        })
    }

    pub fn ask(&mut self, reply: Reply, enlarge: bool, faces: Vec<Part>) {
        self.wanted = Some(Wanted { since: Instant::now(), reply, enlarge, faces });
    }

    /// Take the first raw frame with this exposure that has the light of the flash from its first line
    /// to its last. The caller checks `busy`, and gives the exposure to the next frames as number 0.
    pub fn ask_lit(&mut self, reply: Reply, enlarge: bool, faces: Vec<Part>, exposure: Decision) {
        self.series = Some(Series {
            wanted: Some(Wanted { since: Instant::now(), reply, enlarge, faces }),
            plan: Plan::single(),
            exposures: vec![exposure],
            missing: [Some(0)].into(),
            frames: vec![],
            since: Instant::now(),
            asked: None,
            lit: Some(0..0),
        });
    }

    pub fn light(&mut self, time: Range<i64>) {
        self.series.iter_mut().for_each(|series| series.lit = Some(time.clone()));
    }

    pub fn waits_for_light(&self) -> bool {
        self.series.as_ref().is_some_and(|series| series.lit.is_some())
    }

    /// Make the photo without flash. Frames from before can have had some light.
    pub fn no_light(&mut self, capture: &mut impl HardwareIspBackend) -> io::Result<()> {
        if let Some(series) = self.series.take_if(|series| series.lit.is_some()) {
            self.wanted = series.wanted;
        }
        self.held.drain(..).try_for_each(|(frame, _)| capture.give_raw(frame.index)).map_err(io::Error::other)
    }

    pub fn ask_burst(&mut self, reply: Reply) {
        self.burst.push_back(reply);
    }

    pub fn lend(&mut self, count: usize, reply: RawReply) {
        if self.collecting() {
            return reply(Err(io::Error::new(io::ErrorKind::ResourceBusy, "a photo needs the raw frames")));
        }
        self.borrower = Some((count, reply));
    }

    /// Take the next frames with these exposures, one each. Until all are lent, `lend` gives
    /// only those, oldest first, and waits for them. The caller checks `busy`.
    pub fn expose(&mut self, frames: &[Decision]) {
        let mut exposures: Vec<Decision> = vec![];
        let mut missing = VecDeque::new();
        for frame in frames {
            let known = exposures.iter().position(|e| e == frame).unwrap_or(exposures.len());
            if known == exposures.len() {
                exposures.push(*frame);
            }
            missing.push_back(Some(known as u8));
        }
        let plan = Plan::equal(Kind::Night, frames.len());
        let series = Series {
            wanted: None,
            plan,
            exposures,
            missing,
            frames: vec![],
            since: Instant::now(),
            asked: None,
            lit: None,
        };
        if let Some(previous) = self.series.take() {
            self.unused.extend(previous.frames.into_iter().map(|(frame, _)| frame.index));
        }
        self.series = Some(series).filter(|_| !frames.is_empty());
    }

    pub fn exposes(&self) -> bool {
        self.series.as_ref().is_some_and(|series| series.wanted.is_none())
    }

    #[cfg(test)]
    pub fn age(&mut self, by: Duration) {
        self.series.as_mut().unwrap().since -= by;
    }

    pub fn reserve(&self) -> Arc<()> {
        self.whole.clone()
    }

    pub fn cancel(&mut self) {
        self.wanted = None;
        self.series = None;
        self.burst.clear();
        self.borrower = None;
    }

    /// The stream starts over with other buffers. A photo in the thread still gets finished.
    pub fn forget_frames(&mut self) {
        self.held.clear();
        self.unused.clear();
        self.lent.clear();
        self.burst_frame = None;
        self.away.clear();
        if let Some(series) = self.series.take() {
            self.wanted = series.wanted;
        }
    }

    pub fn look(&mut self, scene: Scene) {
        if self.scene.replace(scene) != Some(scene) {
            self.choice.iter_mut().for_each(|choice| drop(choice.frame(&scene, self.mode)));
        }
    }

    fn loan(&mut self, index: u32) -> Arc<()> {
        let loan = Arc::new(());
        self.lent.push((index, Arc::downgrade(&loan)));
        loan
    }

    fn reclaim(&mut self) {
        self.lent.retain(|(index, loan)| {
            if loan.strong_count() == 0 {
                self.unused.push(*index);
                return false;
            }
            true
        });
    }

    pub fn advance(
        &mut self,
        capture: &mut impl HardwareIspBackend,
        control: &mut ControlLoop,
        taken: Taken,
        expose: impl FnOnce(&[f32]) -> io::Result<Vec<Decision>>,
    ) -> io::Result<()> {
        self.reclaim();
        for index in self.unused.drain(..) {
            capture.give_raw(index).map_err(io::Error::other)?;
        }
        for (mut lease, indices) in mem::take(&mut self.away) {
            if matches!(lease.read(&mut [0]), Ok(0)) {
                for index in indices {
                    capture.give_raw(index).map_err(io::Error::other)?;
                }
            } else {
                self.away.push((lease, indices));
            }
        }
        let away: usize = self.away.iter().map(|(_, indices)| indices.len()).sum();
        let Some((raw, order, buffers)) = capture.raw_frames() else {
            if let Some((_, reply)) = self.borrower.take() {
                reply(Err(io::Error::new(io::ErrorKind::Unsupported, "no raw frames beside this stream")));
            }
            if let Some(series) = self.series.take() {
                control.series([]);
                self.wanted = series.wanted;
            }
            let wanted = self.wanted.take().map(|wanted| wanted.reply);
            for reply in wanted.into_iter().chain(self.burst.drain(..)) {
                reply(Err(io::Error::new(io::ErrorKind::Unsupported, "no raw frames beside this stream")));
            }
            return Ok(());
        };
        let buffers = buffers.iter().map(DmaBuf::try_clone).collect::<Result<Vec<_>, _>>().map_err(io::Error::other)?;
        let lent = self.lent.len();
        let room = buffers.len().saturating_sub(CAPTURING + lent + away);
        let settling = |w: &Wanted| !control.settled() && w.since.elapsed() < SETTLING;
        if let Some(wanted) = self.wanted.take_if(|w| !settling(w)) {
            self.begin(wanted, &taken, control, expose);
        }
        let short = |s: &mut Series| s.wanted.is_some() && s.frames.len() + s.missing.len() > room + lent;
        if let Some(series) = self.series.take_if(short) {
            self.unused.extend(series.frames.into_iter().map(|(frame, _)| frame.index));
            control.series([]);
            if let Some(wanted) = series.wanted {
                (wanted.reply)(Err(io::Error::new(io::ErrorKind::ResourceBusy, "too few raw buffers")));
            }
        }
        if let Some(s) = self.series.as_mut().filter(|s| s.wanted.is_some() && s.frames.len() >= room) {
            s.since = Instant::now();
        }
        while let Some(frame) = capture.take_raw().map_err(io::Error::other)? {
            let used = control.processing(frame.sequence);
            let unused = match &mut self.series {
                // A slow borrower leaves the driver without buffers. Those frames come once more.
                Some(s) if s.frames.len() >= room => Some((frame, used)),
                Some(series) if !series.lit(&frame, &used, taken.line_ns, raw.height) => Some((frame, used)),
                Some(series) => series.take(frame, used, control),
                None => Some((frame, used)),
            };
            match unused {
                Some((frame, used)) if used.series.is_none() => self.held.push_back((frame, used)),
                Some((frame, _)) => capture.give_raw(frame.index).map_err(io::Error::other)?,
                None => {}
            }
            let collected = self.series.as_ref().map_or(0, |series| series.frames.len());
            while self.held.len() > HELD.max(self.hold).min(room.saturating_sub(collected)) {
                let oldest = self.held.pop_front().map(|(frame, _)| frame.index);
                oldest.map_or(Ok(()), |index| capture.give_raw(index)).map_err(io::Error::other)?;
            }
        }
        let mut exposed = self.series.as_mut().filter(|series| series.wanted.is_none());
        let there = exposed.as_ref().is_none_or(|series| !series.frames.is_empty());
        if let Some((count, reply)) = self.borrower.take_if(|_| there) {
            let newest: VecDeque<_> = match &mut exposed {
                Some(series) => {
                    series.since = Instant::now();
                    series.frames.drain(..count.min(series.frames.len())).collect()
                }
                None => self.held.split_off(self.held.len().saturating_sub(count)),
            };
            let indices = newest.iter().map(|(frame, _)| frame.index).collect();
            let frame = |(frame, used): (Frame, Processing)| {
                Ok(RawFrame {
                    buffer: buffers[frame.index as usize].as_fd().try_clone_to_owned()?,
                    format: raw,
                    order,
                    timestamp_ns: frame.timestamp_ns,
                    readout_ns: (f64::from(raw.height) * taken.line_ns) as i64,
                    used,
                    exposure_us: f64::from(used.exposure.lines) * taken.line_ns / 1000.0,
                    focus: control.focus_state(),
                })
            };
            let (ours, theirs) = UnixStream::pair()?;
            ours.set_nonblocking(true)?;
            let frames = newest.into_iter().map(frame).collect::<io::Result<Vec<_>>>()?;
            self.away.push((ours, indices));
            reply(match frames.is_empty() {
                true => Err(io::Error::new(io::ErrorKind::ResourceBusy, "no raw frames yet")),
                false => Ok(RawFrames { frames, lease: theirs.into() }),
            });
        }
        let done = |s: &mut Series| s.wanted.is_none() && (s.late() || s.missing.is_empty() && s.frames.is_empty());
        if let Some(series) = self.series.take_if(done) {
            control.series([]);
            if let Some((_, reply)) = self.borrower.take() {
                reply(Err(io::ErrorKind::TimedOut.into()));
            }
            for (frame, _) in series.frames {
                capture.give_raw(frame.index).map_err(io::Error::other)?;
            }
        }
        let newest = self.held.back().map(|(frame, _)| frame.sequence).filter(|_| self.queue.workers() < WORKERS);
        let later = |n: u32| self.burst_frame.is_none_or(|last| n.wrapping_sub(last) as i32 >= EVERY);
        if newest.is_some_and(later) {
            if let Some(reply) = self.burst.pop_front() {
                self.burst_frame = newest;
                let frames = self.held.pop_back().into_iter().collect();
                return self.develop(
                    Wanted { since: Instant::now(), reply, enlarge: false, faces: vec![] },
                    Plan::single(),
                    frames,
                    false,
                    &buffers,
                    raw,
                    &taken,
                    self.queue.burst.clone(),
                );
            }
        }
        let patience = 2 * PATIENCE + Duration::from_nanos(control.longest_frame_ns() as u64);
        let lost = |s: &mut Series| s.frames.is_empty() && !s.missing.is_empty() && s.since.elapsed() > patience;
        if let Some(wanted) = self.series.take_if(|s| s.wanted.is_some() && lost(s)).and_then(|s| s.wanted) {
            control.series([]);
            (wanted.reply)(Err(io::Error::new(io::ErrorKind::TimedOut, "no raw frames came for the photo")));
        }
        let Some(mut series) = self.series.take_if(|s| s.wanted.is_some() && (s.missing.is_empty() || s.late())) else {
            return Ok(());
        };
        if !series.missing.is_empty() {
            control.series([]);
            series.shorten(&mut self.unused);
        }
        let Series { wanted, plan, frames, lit, .. } = series;
        wanted.map_or(Ok(()), |wanted| {
            self.develop(wanted, plan, frames, lit.is_some(), &buffers, raw, &taken, self.queue.normal.clone())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn develop(
        &mut self,
        Wanted { reply, enlarge, faces, .. }: Wanted,
        plan: Plan,
        frames: Vec<(Frame, Processing)>,
        flash: bool,
        buffers: &[DmaBuf],
        format: PixelFormat,
        taken: &Taken,
        worker: Arc<()>,
    ) -> io::Result<()> {
        let loans = frames.iter().map(|(frame, _)| self.loan(frame.index)).collect();
        let own = |(frame, used): (Frame, Processing)| Ok((frame, buffers[frame.index as usize].try_clone()?, used));
        let photo = Raw {
            frames: frames
                .into_iter()
                .map(own)
                .collect::<Result<_, parfocal_v4l2::Error>>()
                .map_err(io::Error::other)?,
            plan,
            format,
            tuning: taken.tuning.cloned(),
            line_ns: taken.line_ns,
            shown: taken.shown,
            shading: taken.shading.clone(),
            faces,
            flash,
        };
        let (data, merged) = (self.tuning.clone().unwrap_or_default(), self.merged.clone());
        let develop = move || {
            let mut photo = photo;
            let result = if photo.frames.len() > 1 {
                photo.save_raws(loans).and_then(|()| {
                    // One merge at a time: its buffers and libraries can take almost a gigabyte.
                    static MERGE: Mutex<()> = Mutex::new(());
                    let _turn = MERGE.lock().unwrap_or_else(|e| e.into_inner());
                    photo.develop(&data, merged.as_deref(), enlarge)
                })
            } else {
                let result = photo.develop(&data, merged.as_deref(), enlarge);
                drop(loans);
                result
            };
            drop(worker);
            reply(result);
        };
        thread::Builder::new().name("parfocal-photo".into()).spawn(develop)?;
        Ok(())
    }

    fn begin(
        &mut self,
        wanted: Wanted,
        taken: &Taken,
        control: &mut ControlLoop,
        expose: impl FnOnce(&[f32]) -> io::Result<Vec<Decision>>,
    ) {
        let manual = control.manual();
        let recording = taken.recording;
        let noise = taken.tuning.and_then(|tuning| tuning.processor.as_ref());
        let correction = manual.exposure_compensation.clamp(-2.0, 2.0);
        let manual = manual.exposure_us.is_some() || manual.gain.is_some();
        let (own, wide) = (self.choice.is_none(), control.wide());
        let mut plan = |wish| {
            let Some(scene) = self.scene.as_ref().filter(|_| !manual) else { return Plan::single() };
            match (&mut self.choice, noise) {
                (Some(choice), _) => choice.frame(scene, wish),
                (None, Some(noise)) => {
                    let wish = if wish == Wish::Automatic && wide { Wish::HighDynamicRange } else { wish };
                    Plan::against_noise(noise, scene.gain, wish)
                }
                (None, None) => Plan::single(),
            }
        };
        // The libraries for high dynamic range do not take enlarged pictures.
        let mut chosen = plan(if wanted.enlarge && self.mode != Wish::Night { Wish::Plain } else { self.mode });
        // For a control service, a correction of a photo takes the place of the user's.
        chosen.correction = correction;
        let mut stops: Vec<f32> = vec![];
        for stop in chosen.exposures().into_iter().flatten() {
            if !stops.contains(&stop) {
                stops.push(stop);
            }
        }
        let mut exposures = vec![];
        // The stream hides frames with a photo's exposure. A recording needs them all.
        if recording && !stops.is_empty() {
            chosen = plan(Wish::Plain);
        } else if !stops.is_empty() {
            let found = if own { Ok(stops.iter().map(|s| control.stops(*s)).collect()) } else { expose(&stops) };
            match found {
                Ok(found) => exposures = found,
                Err(e) => {
                    // Only a control service knows these exposures.
                    eprintln!("a photo with the exposure of the viewfinder: {e}");
                    chosen = plan(Wish::Plain);
                }
            }
        }
        let number = |stop: Option<f32>| stop.and_then(|s| stops.iter().position(|v| *v == s)).map(|i| i as u8);
        let mut missing: VecDeque<_> = match chosen.exposures() {
            all if exposures.is_empty() => all.iter().map(|_| None).collect(),
            all => all.into_iter().map(number).collect(),
        };
        if let Some(long) = control.long().filter(|_| !recording) {
            (exposures, missing) = (vec![long], [Some(0)].into());
        }
        let mut series = Series {
            wanted: Some(wanted),
            plan: chosen,
            exposures,
            missing,
            frames: vec![],
            since: Instant::now(),
            asked: None,
            lit: None,
        };
        if series.plan.before || series.plan.kind == Kind::Single && series.exposures.is_empty() {
            let old = self.held.len().saturating_sub(series.missing.len());
            series.frames = self.held.split_off(old).into();
            series.missing.drain(..series.frames.len());
        }
        self.series = Some(series);
    }
}

impl Series {
    fn late(&self) -> bool {
        self.since.elapsed() > PATIENCE && (self.wanted.is_none() || !self.frames.is_empty())
    }

    fn shorten(&mut self, unused: &mut Vec<u32>) {
        let usual = self.frames[0].1.series;
        let count = match self.frames.iter().take_while(|(_, used)| used.series == usual).count() {
            5.. => 5,
            3.. => 3,
            _ => 1,
        };
        eprintln!("a photo of {count} frames, because {} others did not come", self.missing.len());
        unused.extend(self.frames.drain(count..).map(|(frame, _)| frame.index));
        let wide = self.plan.wide;
        self.plan = if count > 1 { Plan::equal(Kind::Merged, count) } else { Plan::single() };
        self.plan.wide = wide;
    }

    /// The sensor reads one line after the other, and each of them has seen its exposure time until
    /// then.
    fn lit(&self, frame: &Frame, used: &Processing, line_ns: f64, height: u32) -> bool {
        let lines = |count: u32| (f64::from(count) * line_ns) as i64;
        let (first, last) = (frame.timestamp_ns - lines(used.exposure.lines), frame.timestamp_ns + lines(height));
        self.lit.as_ref().is_none_or(|lit| lit.start <= first && last <= lit.end)
    }

    fn take(&mut self, frame: Frame, used: Processing, control: &mut ControlLoop) -> Option<(Frame, Processing)> {
        // An exposure number left in the sensor from the previous series can mean a different exposure.
        let ours = used.series.is_none() || self.asked.is_some() || self.lit.is_some();
        if ours && self.missing.front() == Some(&used.series) {
            self.missing.pop_front();
            self.frames.push((frame, used));
            return None;
        }
        let left = self.missing.len() as u32;
        if self.missing.iter().any(Option::is_some) && self.asked.is_none_or(|n| frame.sequence > n + left + LATE) {
            self.asked = Some(frame.sequence);
            let exposure = |number: u8| Some((number, *self.exposures.get(usize::from(number))?));
            control.series(self.missing.iter().flatten().filter_map(|number| exposure(*number)));
        }
        Some((frame, used))
    }
}

pub(crate) fn scene(used: &Processing, line_ns: f64, zoom: f32) -> Scene {
    let gain = used.exposure.gain * used.digital_gain;
    let lux = light_index(f64::from(used.exposure.lines) * line_ns, gain.into()) as f32;
    Scene { lux, gain, contrast: 1.0, bright: None, zoom }
}

pub(crate) fn light_index_of(used: &Processing, line_ns: f64) -> f32 {
    used.light.map_or_else(|| scene(used, line_ns, 1.0).lux, |light| light.lux)
}

pub(crate) struct Raw {
    pub frames: Vec<(Frame, DmaBuf, Processing)>,
    pub plan: Plan,
    pub format: PixelFormat,
    pub tuning: Option<Tuning>,
    pub line_ns: f64,
    pub shown: Rect,
    pub shading: Option<PhotoShading>,
    pub faces: Vec<Part>,
    pub flash: bool,
}

impl Raw {
    // A processor failure can make the developer read all the frames again.
    fn save_raws(&mut self, loans: Vec<Arc<()>>) -> io::Result<()> {
        for ((_, raw, _), _loan) in self.frames.iter_mut().zip(loans) {
            let saved = DmaBuf::allocate(raw.size()).map_err(io::Error::other)?;
            // SAFETY: the loan excludes the driver, and only this worker knows the copy.
            unsafe { saved.write(&raw.map().map_err(io::Error::other)?).map_err(io::Error::other)? };
            *raw = saved;
        }
        Ok(())
    }

    pub fn frame(self) -> io::Result<RawFrame> {
        let format = self.format;
        let order = BayerOrder::ALL.into_iter().find(|order| order.packed() == format.fourcc);
        let (frame, buffer, used) = self.frames.into_iter().next().ok_or(io::ErrorKind::NotFound)?;
        Ok(RawFrame {
            buffer: buffer.as_fd().try_clone_to_owned()?,
            format,
            order: order.ok_or(io::ErrorKind::Unsupported)?,
            timestamp_ns: frame.timestamp_ns,
            readout_ns: (f64::from(format.height) * self.line_ns) as i64,
            used,
            exposure_us: f64::from(used.exposure.lines) * self.line_ns / 1000.0,
            focus: None,
        })
    }

    pub fn develop(self, stock: &[u8], merged: Option<&[u8]>, enlarge: bool) -> io::Result<Photo> {
        let Self { frames, plan, format: raw, tuning, line_ns, mut shown, shading, faces, flash } = self;
        let whole = Rect { left: 0, top: 0, width: raw.width, height: raw.height };
        let mut raws: Vec<_> = frames
            .iter()
            .map(|(_, buffer, used)| {
                (buffer, isp_settings(tuning.as_ref(), used, (raw.width, raw.height), line_ns, (whole, None, None)))
            })
            .collect();
        let (frame, _, used) = frames.get(plan.base(frames.len())).ok_or(io::ErrorKind::NotFound)?;
        let (mut developer, mut format) = Developer::open(stock, merged, raw).map_err(io::Error::other)?;
        if enlarge {
            format = developer.enlarge().map_err(io::Error::other)?;
            let Rect { left, top, width, height } = shown;
            shown = Rect { left: 2 * left, top: 2 * top, width: 2 * width, height: 2 * height };
        }
        // One correction for all frames, by the scene when the photo was asked for.
        let used_first = raws.first().map(|(_, settings)| settings);
        let gains = shading.zip(used_first).and_then(|(shading, settings)| {
            let lux = settings.light?.lux;
            let mesh = developer.shading_mesh(settings).map_err(io::Error::other);
            let gains = mesh.and_then(|mesh| shading.whole(developer.lines()).correct(lux, &mesh));
            gains.inspect_err(|e| eprintln!("a photo with the lens shading of the tuning: {e}")).ok()
        });
        raws.iter_mut().for_each(|(_, settings)| settings.shading_gains = gains.as_deref());
        developer.faces.clone_from(&faces);
        developer.noise = tuning.as_ref().and_then(|tuning| tuning.processor);
        let made = developer.make(&raws, &plan).map_err(io::Error::other)?;
        Ok(Photo {
            picture: copy(&made.picture, format)?,
            format: output_format(format.width, format.height, format.fourcc)?,
            shown,
            exposure_us: f64::from(used.exposure.lines) * line_ns / 1000.0,
            gain: used.exposure.gain * used.digital_gain,
            frames: made.frames as u32,
            kind: made.kind,
            light_index: light_index_of(used, line_ns),
            contrast: used.light.map_or(1.0, |light| light.contrast),
            wide: plan.wide,
            enlarged: enlarge,
            faces,
            flash,
            timestamp_ns: frame.timestamp_ns,
        })
    }
}

/// Programs cannot `read` a DMA-BUF.
fn copy(picture: &DmaBuf, format: PixelFormat) -> io::Result<OwnedFd> {
    // SAFETY: static, nul-terminated name. The new descriptor belongs to nobody else.
    let mut file = unsafe {
        match libc::memfd_create(c"parfocal-photo".as_ptr(), libc::MFD_CLOEXEC) {
            -1 => return Err(io::Error::last_os_error()),
            fd => File::from_raw_fd(fd),
        }
    };
    // SAFETY: the developer is done with it.
    let picture = unsafe { picture.map() }.map_err(io::Error::other)?;
    let (width, stride) = (format.width as usize, format.stride as usize);
    let lines = picture.chunks_exact(stride).take(format.height as usize * 3 / 2);
    if width == stride {
        file.write_all(&picture[..stride * lines.len()])?;
    } else {
        // One call for all is much faster than one for each line.
        file.write_all(&lines.flat_map(|line| &line[..width]).copied().collect::<Vec<_>>())?;
    }
    file.rewind()?;
    Ok(file.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::decision_for_tests;
    use parfocal_3a::{Cells, FrameStats, SensorRange};

    #[test]
    fn three_photos_can_develop_but_only_one_can_collect() {
        let mut photos = Photos::default();
        let mut workers = vec![];
        for _ in 0..3 {
            assert!(photos.fits(Order::Normal));
            photos.ask(Box::new(drop), false, vec![]);
            assert!(photos.collecting());
            assert!(!photos.fits(Order::Normal));
            photos.wanted.take();
            workers.push(photos.queue.normal.clone());
            assert!(!photos.collecting());
            assert!(!photos.fits(Order::Full));
            assert!(!photos.fits(Order::Burst));
        }
        assert!(!photos.fits(Order::Normal));
        photos.forget_frames();
        assert!(!photos.fits(Order::Normal));
        workers.remove(1);
        assert!(photos.fits(Order::Normal));
        drop(workers);
        assert!(!photos.busy());
        let reply = photos.alone::<()>(Box::new(drop));
        assert!(!photos.fits(Order::Normal) && !photos.fits(Order::Burst));
        reply(());
        assert!(!photos.busy());
        photos.ask_lit(Box::new(drop), false, vec![], decision_for_tests());
        assert!(photos.collecting());
        photos.cancel();
        assert!(!photos.collecting() && !photos.busy());
    }

    #[test]
    fn each_raw_returns_once_even_if_a_worker_fails_or_outlives_the_pool() {
        let mut photos = Photos::default();
        let mut loans: Vec<_> = (0..7).map(|i| photos.loan(i)).collect();
        loans.remove(2);
        photos.reclaim();
        assert_eq!(photos.unused, [2]);
        loans.drain(2..4);
        photos.reclaim();
        assert_eq!(photos.unused, [2, 3, 4]);
        drop(loans);
        photos.reclaim();
        photos.reclaim();
        photos.unused.sort_unstable();
        assert_eq!(photos.unused, [0, 1, 2, 3, 4, 5, 6]);
        let old = photos.loan(0);
        photos.forget_frames();
        let new = photos.loan(0);
        drop(old);
        photos.reclaim();
        assert!(photos.unused.is_empty());
        drop(new);
        photos.reclaim();
        assert_eq!(photos.unused, [0]);
    }

    #[test]
    fn discarded_raw_frames_go_back_to_the_driver() {
        let mut photos = Photos::default();
        photos.expose(&[decision_for_tests(); 5]);
        let series = photos.series.as_mut().unwrap();
        for index in 0..4 {
            let frame = Frame { index, sequence: index, timestamp_ns: 0, bytes_used: 1, corrupt: false };
            series.frames.push((frame, used()));
        }
        series.shorten(&mut photos.unused);
        assert_eq!(photos.unused, [3]);
        photos.expose(&[]);
        assert_eq!(photos.unused, [3, 0, 1, 2]);
        photos.forget_frames();
        assert!(photos.unused.is_empty());
    }

    #[test]
    fn a_raw_series_can_expire_without_a_frame() {
        let mut photos = Photos::default();
        photos.expose(&[decision_for_tests()]);
        photos.age(PATIENCE);
        assert!(photos.series.as_ref().unwrap().late());
    }

    #[test]
    fn every_line_of_a_photo_with_flash_has_the_whole_light() {
        const LINE: i64 = 10_000;
        let mut photos = Photos::default();
        photos.ask_lit(Box::new(drop), false, vec![], decision_for_tests());
        let mut used = used();
        for (height, exposure, frame) in [(3468, 2109, 3510), (3468, 4000, 4010), (1128, 100, 3510), (1734, 3500, 3510)]
        {
            for start in (0..2 * frame).step_by(97) {
                let lit = (100_000 + start) * LINE..(100_000 + start + 4 * frame + 5000) * LINE;
                photos.light(lit.clone());
                let series = photos.series.as_ref().unwrap();
                let found = (0..200).find(|n| {
                    let first = 90_000 + n * frame;
                    let whole = (0..height).all(|line| {
                        lit.start <= (first + line - exposure) * LINE && (first + line + 1) * LINE <= lit.end
                    });
                    used.exposure.lines = exposure as u32;
                    let raw =
                        Frame { index: 0, sequence: 0, timestamp_ns: first * LINE, bytes_used: 0, corrupt: false };
                    assert_eq!(series.lit(&raw, &used, LINE as f64, height as u32), whole, "{height} {exposure} {n}");
                    whole
                });
                let begin = 90_000 + found.expect("no frame") * frame - exposure - 100_000 - start;
                assert!((0..frame).contains(&begin), "the first one");
            }
        }
    }

    #[test]
    fn only_automatic_photos_choose_more_range_and_a_recording_never_waits_for_one() {
        let tuning = Tuning::parse(include_str!("../../../data/tuning/samsung,s5kgw1p.toml")).unwrap();
        let mut control = control();
        let used = control.processing(0);
        let cells = [[1.0; 3], [0.0; 3]].repeat(50);
        let stats = FrameStats {
            sequence: 0,
            luma_histogram: vec![1, 1],
            mean_rgb: [0.5; 3],
            sharpness: 0.0,
            cells: Cells { columns: 10, rgb: cells },
        };
        let kind = |control: &mut ControlLoop, mode, recording| {
            let mut photos = Photos { mode, scene: Some(scene(&used, 15_000.0, 1.0)), ..Default::default() };
            let taken = Taken {
                recording,
                tuning: Some(&tuning),
                line_ns: 15_000.0,
                shown: Rect { left: 0, top: 0, width: 0, height: 0 },
                shading: None,
            };
            let wanted = Wanted { since: Instant::now(), reply: Box::new(drop), enlarge: false, faces: vec![] };
            photos.begin(wanted, &taken, control, |_| unreachable!());
            let series = photos.series.unwrap();
            (series.plan.kind == Kind::Hdr, series.exposures.len())
        };
        assert_eq!(kind(&mut control, Wish::Automatic, false), (false, 0));
        (0..9).for_each(|_| control.measured(&stats, &used));
        assert_eq!(kind(&mut control, Wish::Automatic, false), (true, 1));
        for (mode, recording) in [(Wish::Plain, false), (Wish::Automatic, true), (Wish::HighDynamicRange, true)] {
            assert_eq!(kind(&mut control, mode, recording), (false, 0));
        }
    }

    fn used() -> Processing {
        control().processing(0)
    }

    fn control() -> ControlLoop {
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
            digital_gain: None,
            focus: None,
        };
        ControlLoop::new(range, None, (33e6, 66e6), None).unwrap()
    }
}
