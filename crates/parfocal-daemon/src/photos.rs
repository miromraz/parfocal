//! Photos while a stream runs. Its newest raw frames wait here, so that a photo shows the moment
//! when somebody asked for it. A thread develops it, and the stream goes on.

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
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Buffers for raw frames: a photo takes up to seven of them, and one for the night twelve.
/// The driver needs some to miss none.
pub(crate) const RAWS: u32 = 7 + CAPTURING as u32;
pub(crate) const NIGHT_RAWS: u32 = 12 + CAPTURING as u32;
const CAPTURING: usize = 3;
/// Merged photos want this many frames from before the shutter.
const HELD: usize = 5;
/// After this time a photo gets made from the frames that are there.
const PATIENCE: Duration = Duration::from_secs(10);
/// The original takes every third frame for a burst.
const EVERY: i32 = 3;
/// Photos of a burst in the works at once. While the hardware finishes one, it develops the next.
const WORKERS: usize = 6;
/// How many photos of a burst can wait for their frames.
const WAITING: usize = 16;
/// How many frames later than asked an exposure can show.
const LATE: u32 = 6;

/// A finished photo with all that the sensor sees.
#[derive(Debug)]
pub struct Photo {
    /// Ordinary memory, which programs can read like a file.
    pub picture: OwnedFd,
    /// Without padding.
    pub format: PixelFormat,
    /// The part that the stream showed.
    pub shown: Rect,
    pub exposure_us: f64,
    pub gain: f32,
    pub frames: u32,
    pub kind: Kind,
    /// Android's measure of the light, higher in the dark.
    pub light_index: f32,
    /// How many times longer the original exposes the shadows than the highlights in this light, 1 without a
    /// control service that says it.
    pub contrast: f32,
    /// The scene has more range than one exposure, by the original's rule.
    pub wide: bool,
    /// Made twice as wide and high after the noise was gone.
    pub enlarged: bool,
    /// Faces that the stream showed when somebody asked for the photo, as parts of it.
    pub faces: Vec<Part>,
    /// The phone's lamp lit it.
    pub flash: bool,
    /// Start of the frame, in CLOCK_MONOTONIC.
    pub timestamp_ns: i64,
}

/// The newest raw frames, for a program that makes photos of its own.
pub struct RawFrames {
    /// Oldest first.
    pub frames: Vec<RawFrame>,
    /// The sensor gets the buffers back when every copy of this is closed.
    pub lease: OwnedFd,
}

/// A frame as the sensor sent it, and what the stream's picture of it was made with.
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

/// For programs.
pub(crate) fn name_of(state: FocusState) -> &'static str {
    match state {
        FocusState::Scanning => "scanning",
        FocusState::Focused => "focused",
        FocusState::Failed => "failed",
    }
}

pub type RawReply = Box<dyn FnOnce(io::Result<RawFrames>) + Send>;

/// Gets one raw frame that belongs to nobody else.
pub type FrameReply = Box<dyn FnOnce(io::Result<RawFrame>) + Send>;

/// Gets the photo, or why there is none. It runs in some thread and must not wait.
pub type Reply = Box<dyn FnOnce(io::Result<Photo>) + Send>;

/// What somebody wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Order {
    #[default]
    Normal,
    /// All pixels of a sensor that has four of them for each colour filter. The stream stops for
    /// it. In little light a normal photo is better, and gets enlarged.
    Full,
    /// One frame, at least `EVERY` after that of the last order like this. Several can wait.
    Burst,
}

/// A photo that somebody waits for.
struct Wanted {
    reply: Reply,
    enlarge: bool,
    /// As parts of the readout.
    faces: Vec<Part>,
}

/// Raw frames for a photo, while they come.
struct Series {
    /// Without a photo, another program borrows the frames one after the other.
    wanted: Option<Wanted>,
    plan: Plan,
    /// Exposures other than the stream's. The number of a frame says which one it has.
    exposures: Vec<Decision>,
    /// The exposures that the photo still needs, in the order of the plan.
    missing: VecDeque<Option<u8>>,
    frames: Vec<(Frame, Processing)>,
    since: Instant,
    /// The newest frame when the exposures were asked for.
    asked: Option<u32>,
    /// For a photo with flash: when it is on, in CLOCK_MONOTONIC. That is never before `light` was called.
    lit: Option<Range<i64>>,
}

#[derive(Default)]
pub(crate) struct Photos {
    tuning: Option<Arc<[u8]>>,
    /// For photos of several frames.
    merged: Option<Arc<[u8]>>,
    choice: Option<Choice>,
    /// What the app is set to.
    pub mode: Wish,
    scene: Option<Scene>,
    wanted: Option<Wanted>,
    series: Option<Series>,
    /// Somebody else has it while a photo with all pixels is in the works, which needs a lot of
    /// memory.
    alone: Arc<()>,
    /// Oldest first.
    held: VecDeque<(Frame, Processing)>,
    /// Photos of a burst that wait for their frames, and the frame of the last one.
    burst: VecDeque<Reply>,
    burst_frame: Option<u32>,
    /// How many raw frames another program wants to get at once.
    pub hold: usize,
    /// One that waits for them, and for how many.
    borrower: Option<(usize, RawReply)>,
    /// Raw frames that other programs have, until they close the other end.
    away: Vec<(UnixStream, Vec<u32>)>,
    /// Photos in the works, and the raw frames that these threads read.
    workers: Vec<(JoinHandle<()>, Vec<u32>)>,
}

/// What a stream knows about its frames.
pub(crate) struct Taken<'a> {
    pub tuning: Option<&'a Tuning>,
    pub line_ns: f64,
    pub shown: Rect,
    pub shading: Option<PhotoShading>,
}

impl Photos {
    /// `tuning` is for photos of one frame, and `merged` for the others.
    pub fn new(tuning: &Option<Arc<[u8]>>, merged: &Option<Arc<[u8]>>, mode: Wish, hold: u32) -> Self {
        let choice = merged.as_ref().map(|data| Choice::new(data)).transpose();
        let choice = choice.inspect_err(|e| eprintln!("photos of one frame only: {e}")).ok().flatten();
        Self { tuning: tuning.clone(), merged: merged.clone(), choice, mode, hold: hold as usize, ..Default::default() }
    }

    pub fn busy(&self) -> bool {
        self.collects() || !self.burst.is_empty() || !self.workers.is_empty()
    }

    /// Somebody else needs the raw frames or the memory.
    fn collects(&self) -> bool {
        self.wanted.is_some() || self.series.is_some() || Arc::strong_count(&self.alone) > 1
    }

    /// `enlarge`: with twice the width and height. The caller checks `busy`.
    pub fn ask(&mut self, reply: Reply, enlarge: bool, faces: Vec<Part>) {
        self.wanted = Some(Wanted { reply, enlarge, faces });
    }

    /// Take the first raw frame with this exposure that has the light of the flash from its first line
    /// to its last. The caller checks `busy`, and gives the exposure to the next frames as number 0.
    pub fn ask_lit(&mut self, reply: Reply, enlarge: bool, faces: Vec<Part>, exposure: Decision) {
        self.series = Some(Series {
            wanted: Some(Wanted { reply, enlarge, faces }),
            plan: Plan::single(),
            exposures: vec![exposure],
            missing: [Some(0)].into(),
            frames: vec![],
            since: Instant::now(),
            asked: None,
            lit: Some(0..0),
        });
    }

    /// The flash is on for this time.
    pub fn light(&mut self, time: Range<i64>) {
        self.series.iter_mut().for_each(|series| series.lit = Some(time.clone()));
    }

    pub fn waits_for_light(&self) -> bool {
        self.series.as_ref().is_some_and(|series| series.lit.is_some())
    }

    /// There is no light, so make the photo without. Frames from before can have had some.
    pub fn no_light(&mut self, capture: &mut impl HardwareIspBackend) -> io::Result<()> {
        if let Some(series) = self.series.take_if(|series| series.lit.is_some()) {
            self.wanted = series.wanted;
        }
        self.held.drain(..).try_for_each(|(frame, _)| capture.give_raw(frame.index)).map_err(io::Error::other)
    }

    /// Whether one more photo of a burst can wait now.
    pub fn burst_fits(&self) -> bool {
        !self.collects() && self.burst.len() < WAITING
    }

    /// The caller checks `burst_fits`.
    pub fn ask_burst(&mut self, reply: Reply) {
        self.burst.push_back(reply);
    }

    /// Lend the newest raw frames to another program.
    pub fn lend(&mut self, count: usize, reply: RawReply) {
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
        self.series = Some(series).filter(|_| !frames.is_empty());
    }

    /// Whether the frames go to another program one after the other.
    pub fn exposes(&self) -> bool {
        self.series.as_ref().is_some_and(|series| series.wanted.is_none())
    }

    /// As if the photo had been asked for that much earlier.
    #[cfg(test)]
    pub fn age(&mut self, by: Duration) {
        self.series.as_mut().unwrap().since -= by;
    }

    /// This is busy until the result is gone.
    pub fn reserve(&self) -> Arc<()> {
        self.alone.clone()
    }

    /// The stream starts over with other buffers. A photo in the thread still gets finished.
    pub fn forget_frames(&mut self) {
        self.held.clear();
        self.workers.iter_mut().for_each(|(_, lent)| lent.clear());
        self.burst_frame = None;
        self.away.clear();
        if let Some(series) = self.series.take() {
            self.wanted = series.wanted;
        }
    }

    /// The scene of the newest frame, for the choice of the next photo.
    pub fn look(&mut self, scene: Scene) {
        if self.scene.replace(scene) != Some(scene) {
            self.choice.iter_mut().for_each(|choice| drop(choice.frame(&scene, self.mode)));
        }
    }

    /// `expose` says how to expose photos with these corrections in stops.
    pub fn advance(
        &mut self,
        capture: &mut impl HardwareIspBackend,
        control: &mut ControlLoop,
        taken: Taken,
        expose: impl FnOnce(&[f32]) -> io::Result<Vec<Decision>>,
    ) -> io::Result<()> {
        let (finished, others) = mem::take(&mut self.workers).into_iter().partition(|(thread, _)| thread.is_finished());
        self.workers = others;
        for index in Vec::into_iter(finished).flat_map(|(_, lent)| lent) {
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
            let wanted = self.wanted.take().map(|wanted| wanted.reply);
            for reply in wanted.into_iter().chain(self.burst.drain(..)) {
                reply(Err(io::Error::new(io::ErrorKind::Unsupported, "no raw frames beside this stream")));
            }
            return Ok(());
        };
        let buffers = buffers.iter().map(DmaBuf::try_clone).collect::<Result<Vec<_>, _>>().map_err(io::Error::other)?;
        let lent: usize = self.workers.iter().map(|(_, lent)| lent.len()).sum();
        if let Some(wanted) = self.wanted.take() {
            let room = buffers.len().saturating_sub(CAPTURING + lent + away);
            self.begin(wanted, room, control, expose);
        }
        while let Some(frame) = capture.take_raw().map_err(io::Error::other)? {
            let used = control.processing(frame.sequence);
            let unused = match &mut self.series {
                // A slow borrower leaves the driver without buffers. Those frames come once more.
                Some(s) if s.wanted.is_none() && s.frames.len() + CAPTURING + lent + away >= buffers.len() => {
                    Some((frame, used))
                }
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
            let others = CAPTURING + lent + away + collected;
            while self.held.len() > HELD.max(self.hold).min(buffers.len().saturating_sub(others)) {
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
            // Nobody has these if the reply fails, because that closes the other end.
            reply(match frames.is_empty() {
                true => Err(io::Error::new(io::ErrorKind::ResourceBusy, "no raw frames yet")),
                false => Ok(RawFrames { frames, lease: theirs.into() }),
            });
        }
        let done = |s: &mut Series| s.wanted.is_none() && (s.late() || s.missing.is_empty() && s.frames.is_empty());
        for (frame, _) in self.series.take_if(done).into_iter().flat_map(|series| series.frames) {
            // The borrower is gone.
            control.series([]);
            capture.give_raw(frame.index).map_err(io::Error::other)?;
        }
        let newest = self.held.back().map(|(frame, _)| frame.sequence).filter(|_| self.workers.len() < WORKERS);
        // Without a new frame since the last photo, the newest one is older than that.
        let later = |n: u32| self.burst_frame.is_none_or(|last| n.wrapping_sub(last) as i32 >= EVERY);
        if newest.is_some_and(later) {
            if let Some(reply) = self.burst.pop_front() {
                self.burst_frame = newest;
                let frames = self.held.pop_back().into_iter().collect();
                return self.develop(
                    Wanted { reply, enlarge: false, faces: vec![] },
                    Plan::single(),
                    frames,
                    false,
                    &buffers,
                    raw,
                    &taken,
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
            series.shorten();
        }
        let Series { wanted, plan, frames, lit, .. } = series;
        wanted.map_or(Ok(()), |wanted| self.develop(wanted, plan, frames, lit.is_some(), &buffers, raw, &taken))
    }

    /// Make a photo of these frames in a thread.
    #[allow(clippy::too_many_arguments)]
    fn develop(
        &mut self,
        Wanted { reply, enlarge, faces }: Wanted,
        plan: Plan,
        frames: Vec<(Frame, Processing)>,
        flash: bool,
        buffers: &[DmaBuf],
        format: PixelFormat,
        taken: &Taken,
    ) -> io::Result<()> {
        let lent = frames.iter().map(|(frame, _)| frame.index).collect();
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
        let develop = move || reply(photo.develop(&data, merged.as_deref(), enlarge));
        self.workers.push((thread::Builder::new().name("parfocal-photo".into()).spawn(develop)?, lent));
        Ok(())
    }

    /// Choose the kind of the photo, and collect its frames from now on. There are buffers for
    /// `room` of them.
    fn begin(
        &mut self,
        wanted: Wanted,
        room: usize,
        control: &mut ControlLoop,
        expose: impl FnOnce(&[f32]) -> io::Result<Vec<Decision>>,
    ) {
        let manual = control.manual();
        let correction = manual.exposure_compensation.clamp(-2.0, 2.0);
        let manual = manual.exposure_us.is_some() || manual.gain.is_some();
        let mut plan = |wish| {
            let choice = self.choice.as_mut().zip(self.scene.as_ref()).filter(|_| !manual);
            choice.map_or_else(Plan::single, |(choice, scene)| choice.frame(scene, wish))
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
        if !stops.is_empty() {
            match expose(&stops) {
                Ok(found) => exposures = found,
                Err(e) => {
                    // ponytail: only a control service knows these exposures. Without one, take them from
                    // `ControlLoop` when a phone without a service gets a library for them.
                    eprintln!("a photo with the exposure of the viewfinder: {e}");
                    chosen = plan(Wish::Plain);
                }
            }
        }
        if chosen.kind == Kind::Night && chosen.exposures().len() > room {
            chosen = Plan::equal(Kind::Night, room);
        }
        let number = |stop: Option<f32>| stop.and_then(|s| stops.iter().position(|v| *v == s)).map(|i| i as u8);
        let mut missing: VecDeque<_> = match chosen.exposures() {
            all if exposures.is_empty() => all.iter().map(|_| None).collect(),
            all => all.into_iter().map(number).collect(),
        };
        // The stream has no frame that was exposed for as long as the user wants.
        if let Some(long) = control.long() {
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
        // The newest one shows the moment when somebody asked.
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
        self.since.elapsed() > PATIENCE && !self.frames.is_empty()
    }

    /// Make do with the frames that are there and have the usual exposure, which come first.
    fn shorten(&mut self) {
        let usual = self.frames[0].1.series;
        let count = match self.frames.iter().take_while(|(_, used)| used.series == usual).count() {
            5.. => 5,
            3.. => 3,
            _ => 1,
        };
        eprintln!("a photo of {count} frames, because {} others did not come", self.missing.len());
        self.frames.truncate(count);
        let wide = self.plan.wide;
        self.plan = if count > 1 { Plan::equal(Kind::Merged, count) } else { Plan::single() };
        self.plan.wide = wide;
    }

    /// Whether a frame has all the light that the photo needs. The sensor reads one line after the
    /// other, and each of them has seen its exposure time until then.
    fn lit(&self, frame: &Frame, used: &Processing, line_ns: f64, height: u32) -> bool {
        let lines = |count: u32| (f64::from(count) * line_ns) as i64;
        let (first, last) = (frame.timestamp_ns - lines(used.exposure.lines), frame.timestamp_ns + lines(height));
        self.lit.as_ref().is_none_or(|lit| lit.start <= first && last <= lit.end)
    }

    /// Returns a frame that the photo does not need.
    fn take(&mut self, frame: Frame, used: Processing, control: &mut ControlLoop) -> Option<(Frame, Processing)> {
        if self.missing.front() == Some(&used.series) {
            self.missing.pop_front();
            self.frames.push((frame, used));
            return None;
        }
        // Ask for the exposures, and once more for those that got lost.
        let left = self.missing.len() as u32;
        if self.missing.iter().any(Option::is_some) && self.asked.is_none_or(|n| frame.sequence > n + left + LATE) {
            self.asked = Some(frame.sequence);
            let exposure = |number: u8| Some((number, *self.exposures.get(usize::from(number))?));
            control.series(self.missing.iter().flatten().filter_map(|number| exposure(*number)));
        }
        Some((frame, used))
    }
}

/// What the choice of a photo looks at, without a control service.
pub(crate) fn scene(used: &Processing, line_ns: f64, zoom: f32) -> Scene {
    let gain = used.exposure.gain * used.digital_gain;
    let lux = light_index(f64::from(used.exposure.lines) * line_ns, gain.into()) as f32;
    // ponytail: nothing measures the range of the scene here, so only the user chooses more of it.
    Scene { lux, gain, contrast: 1.0, bright: None, zoom }
}

/// Android's measure of the light. The control service knows it best.
pub(crate) fn light_index_of(used: &Processing, line_ns: f64) -> f32 {
    used.light.map_or_else(|| scene(used, line_ns, 1.0).lux, |light| light.lux)
}

/// Raw frames and all that a photo of them needs.
pub(crate) struct Raw {
    /// In the order of the plan.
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
    /// The first frame as it is.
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

    /// `stock` is the manufacturer's tuning for this size, and `merged` that for several frames.
    pub fn develop(self, stock: &[u8], merged: Option<&[u8]>, enlarge: bool) -> io::Result<Photo> {
        let Self { frames, plan, format: raw, tuning, line_ns, mut shown, shading, faces, flash } = self;
        let whole = Rect { left: 0, top: 0, width: raw.width, height: raw.height };
        let mut raws: Vec<_> = frames
            .iter()
            .map(|(_, buffer, used)| (buffer, isp_settings(tuning.as_ref(), used, line_ns, (whole, None))))
            .collect();
        // The one that decides what the photo shows.
        let last = plan.before || plan.kind == Kind::Single;
        let (frame, _, used) = if last { frames.last() } else { frames.first() }.ok_or(io::ErrorKind::NotFound)?;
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
    use parfocal_3a::SensorRange;

    #[test]
    fn every_line_of_a_photo_with_flash_has_the_whole_light() {
        const LINE: i64 = 10_000;
        let mut photos = Photos::default();
        photos.ask_lit(Box::new(drop), false, vec![], decision_for_tests());
        let mut used = used();
        // Lines of the readout, of the exposure and of the frame, as in a short and a long one.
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

    fn used() -> Processing {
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
        ControlLoop::new(range, None, (33e6, 66e6), None).unwrap().processing(0)
    }
}
