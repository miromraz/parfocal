//! A client for services that decide exposure, white balance and focus instead of our own control.
//! The messages are described in `docs/control-service.md`.

use crate::zoom::Window;
use parfocal_3a::{Decision, Light, Metering, Touch};
use parfocal_v4l2::Rect;
use std::{
    collections::VecDeque,
    io::{self, ErrorKind, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    thread,
    time::{Duration, Instant},
};

/// The first answer can take a third of a second.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(2);
/// For the greeting. A service that systemd starts now has its libraries to load first.
pub(crate) const STARTING: Duration = Duration::from_secs(8);
/// Bytes of the statistics that a service takes, all blocks up to this type.
const STATISTICS: usize = 302_216;
const LAST_BLOCK: u16 = 0x8004;
/// Bytes of a decision, and of the greeting that has the first one in it.
const DECISION: usize = 84;
const GREETING: usize = 12 + DECISION;
/// Of three more numbers about bright parts of the picture.
const BRIGHT: usize = 12;
/// Of the colour matrix, the tone curve and the notes for photo programs behind those.
const LOOK: usize = 36 + 512 + 64;
/// Bytes of the state, current and light of a photo with flash.
const LAMP: usize = 12;
/// Of the numbers for a sensor that merges exposures, right behind each decision.
const MERGE: usize = 40;
pub const PHOTOS: usize = 4;
/// More waiting statistics would only make the answers late.
const WAITING: usize = 2;

pub(crate) struct Wire {
    socket: UnixStream,
    requests: Sender<Job>,
    answers: Receiver<io::Result<Vec<u8>>>,
    pub waiting: usize,
}

pub(crate) struct Job {
    pub before: Option<Box<dyn FnOnce() -> io::Result<()> + Send>>,
    pub request: Vec<u8>,
    pub answer: usize,
}

impl Wire {
    pub fn new(mut socket: UnixStream) -> io::Result<Self> {
        let (requests, jobs) = mpsc::channel::<Job>();
        let (results, answers) = mpsc::channel();
        socket.set_read_timeout(Some(TIMEOUT))?;
        let own = socket.try_clone()?;
        thread::Builder::new().name("parfocal-control".into()).spawn(move || {
            for Job { before, request, answer: length } in jobs {
                let mut answer = vec![0; length];
                let ready = before.map_or(Ok(()), |work| work());
                let sent = ready.and_then(|()| socket.write_all(&request));
                let result = sent.and_then(|()| socket.read_exact(&mut answer));
                let failed = result.is_err();
                if failed || length > 0 {
                    let _ = results.send(result.map(|()| answer));
                }
                if failed {
                    return;
                }
            }
        })?;
        Ok(Self { socket: own, requests, answers, waiting: 0 })
    }

    pub fn patience(&self, time: Duration) -> io::Result<()> {
        self.socket.set_read_timeout(Some(time))
    }

    /// Errors come with the next answer.
    pub fn send(&mut self, request: Vec<u8>, answer: usize) {
        self.run(Job { before: None, request, answer });
    }

    pub fn run(&mut self, job: Job) {
        self.waiting += usize::from(job.answer > 0);
        let _ = self.requests.send(job);
    }

    pub fn receive(&mut self) -> io::Result<Option<Vec<u8>>> {
        let answer = match self.answers.try_recv() {
            Err(TryRecvError::Empty) => return Ok(None),
            Err(TryRecvError::Disconnected) => return Err(ErrorKind::BrokenPipe.into()),
            Ok(answer) => answer?,
        };
        self.waiting -= 1;
        Ok(Some(answer))
    }

    pub fn ask(&mut self, request: Vec<u8>, answer: usize) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + TIMEOUT;
        self.send(request, answer);
        loop {
            let answer = match self.answers.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(answer) => answer?,
                Err(RecvTimeoutError::Disconnected) => return Err(ErrorKind::BrokenPipe.into()),
                Err(RecvTimeoutError::Timeout) => {
                    // A late photo reply cannot be read as a frame decision.
                    let _ = self.socket.shutdown(Shutdown::Both);
                    self.answers = mpsc::channel().1;
                    return Err(ErrorKind::TimedOut.into());
                }
            };
            self.waiting -= 1;
            if self.waiting == 0 {
                return Ok(answer);
            }
        }
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        // A service has one client at a time, so the next one must not wait for this thread.
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

pub(crate) fn connect(path: &Path) -> io::Result<UnixStream> {
    let socket = parfocal_discovery::ControlService::connect(path, TIMEOUT)?;
    socket.set_read_timeout(Some(STARTING))?;
    Ok(socket)
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Wishes {
    pub compensation: f32,
    pub lock: bool,
    pub flat: bool,
    pub metering: Metering,
    /// Left, top, width and height in fractions of the readout.
    pub touch: Option<[f32; 4]>,
    pub held: Held,
}

/// The half of the exposure that the user or an app holds, while the service sees to the other.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Held {
    #[default]
    Neither,
    Gain(f32),
    /// In nanoseconds.
    Time(u64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Lamp {
    pub state: u32,
    pub ma: u32,
    /// How many times brighter it makes the scene.
    pub share: f32,
}

/// The lens has to search in the light of the LED.
pub(crate) const LENS: u32 = 3;
/// All is known, and the LED goes off.
pub(crate) const COMPLETE: u32 = 5;
/// The decision is that of the photo, with the main flash if there is a current.
pub(crate) const PHOTO: u32 = 9;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhotoExposure {
    pub frame_lines: u32,
    pub exposure_lines: u32,
    pub gain_code: u32,
    pub digital_gain_code: u32,
    /// Of the sensor, analogue and digital together.
    pub gain: f32,
    pub isp_gain: f32,
    /// The gain that noise filters should count with.
    pub safe_gain: f32,
    pub contrast: f32,
}

pub struct ExposureService {
    wire: Wire,
    sequences: VecDeque<u32>,
    delay: u8,
    pub first: Decision,
    photos: bool,
    /// Takes the statistics as the driver wrote them, and decides on colours and tones, too.
    look: bool,
    flash: bool,
    pub(crate) halves: bool,
    touches: bool,
    asked: bool,
    merges: bool,
    pub(crate) lamp: Option<Lamp>,
    wishes: Wishes,
    window: Option<Window>,
    moved: bool,
}

impl ExposureService {
    /// Waits for the service to start. `merges`: it is one for a sensor that merges exposures.
    pub fn connect(path: &Path, merges: bool) -> io::Result<Self> {
        let mut socket = connect(path)?;
        let mut greeting = vec![0; GREETING + if merges { MERGE } else { 0 }];
        socket.read_exact(&mut greeting)?;
        let merge = merges.then(|| merge(&mut greeting, GREETING));
        let fields = Fields(&greeting);
        if &greeting[..4] != b"A3H3" || fields.long(4) != 0 {
            return Err(unknown("greeting"));
        }
        let first = Decision { merge, ..decision(&greeting[12..])? };
        let knows = Fields(&greeting[12..]).long(8);
        Ok(Self {
            wire: Wire::new(socket)?,
            sequences: VecDeque::new(),
            delay: fields.long(8).try_into().map_err(|_| unknown("frame delay"))?,
            first,
            photos: knows & 1 != 0,
            look: knows & 4 != 0,
            flash: knows & 2 != 0,
            halves: knows & 8 != 0,
            touches: knows & 16 != 0,
            asked: false,
            merges,
            lamp: None,
            wishes: Wishes::default(),
            window: None,
            moved: false,
        })
    }

    /// The part of the readout to show. A service that takes the statistics as the driver wrote them has
    /// a driver that measures only this part.
    pub(crate) fn look(&mut self, shown: Rect, readout: (u32, u32)) {
        let window = Window::around(shown, readout).filter(|_| !self.look);
        self.moved |= window != self.window;
        self.window = window;
    }

    pub fn submit(&mut self, sequence: u32, lines: u32, gain_code: u32, statistics: &[u8]) -> io::Result<()> {
        if self.wire.waiting >= WAITING {
            return Ok(());
        }
        let name = match (self.photos, self.look) {
            (_, true) => b"A3Q3",
            (true, _) => b"A3Q2",
            _ => b"A3Q1",
        };
        let size = if self.look { statistics.len() } else { STATISTICS };
        let (lines, gain_code) = if self.merges { (0, 0) } else { (lines, gain_code) };
        let mut request = Vec::with_capacity(28 + size);
        request.extend(name);
        request.extend(sequence.to_le_bytes());
        request.extend(0u64.to_le_bytes());
        request.extend([lines, gain_code, size as u32].map(u32::to_le_bytes).concat());
        if self.look {
            request.extend(statistics);
        } else {
            add_known_blocks(statistics, &mut request).ok_or_else(|| unknown("statistics"))?;
            if let Some(window) = &self.window {
                window.statistics(&mut request[28..]).ok_or_else(|| unknown("statistics"))?;
            }
        }
        let more = if self.asked { LAMP } else { 0 } + if self.merges { MERGE } else { 0 };
        self.sequences.push_back(sequence);
        self.wire.send(request, self.length() + more);
        Ok(())
    }

    fn length(&self) -> usize {
        match (self.photos, self.look) {
            (_, true) => DECISION + BRIGHT + LOOK,
            (true, _) => DECISION + BRIGHT,
            _ => DECISION,
        }
    }

    /// With the next statistics. `always`: also in good light.
    /// `focuses`: somebody can move the lens and says `focused` after that.
    pub(crate) fn flash(&mut self, always: bool, focuses: bool) -> io::Result<()> {
        if !self.flash {
            return Err(io::Error::new(ErrorKind::Unsupported, "the control service cannot plan a flash"));
        }
        self.asked = true;
        self.flash_message(1 + 2 * u32::from(always) + 4 * u32::from(focuses));
        Ok(())
    }

    #[cfg(test)]
    pub fn idle(&self) -> bool {
        self.wire.waiting == 0
    }

    pub(crate) fn focused(&mut self) {
        self.flash_message(8);
    }

    fn flash_message(&mut self, flags: u32) {
        self.wire.send([*b"A3P1", flags.to_le_bytes()].concat(), 0);
    }

    pub fn wish(&mut self, mut wishes: Wishes) {
        // Older A52 services treat any nonzero A3C1 flags as an exposure lock.
        wishes.flat &= self.look;
        let moved = std::mem::take(&mut self.moved) && wishes.touch.is_some();
        if self.wishes == wishes && !moved {
            return;
        }
        if self.halves && self.wishes.held != wishes.held {
            let (kind, ns, gain) = match wishes.held {
                Held::Neither => (0u32, 0, 0.0),
                // The service ends the session for anything else.
                Held::Gain(gain) => (1, 0, gain.clamp(1.0, 256.0)),
                Held::Time(ns) => (3, ns.clamp(10_000, 1_000_000_000), 0.0),
            };
            let message = [&b"A3X1"[..], &kind.to_le_bytes(), &ns.to_le_bytes(), &gain.to_le_bytes()];
            self.wire.send(message.concat(), 0);
        }
        self.wishes = wishes;
        let [left, top, width, height] =
            wishes.touch.map(|t| self.window.map_or(t, |w| w.region(t))).unwrap_or_default();
        let mut request = b"A3C1".to_vec();
        request.extend(wishes.compensation.clamp(-2.0, 2.0).to_le_bytes());
        let tell = self.touches && wishes.touch.is_some();
        let flags =
            u32::from(wishes.lock) + 2 * u32::from(wishes.flat) + 4 * wishes.metering as u32 + 16 * u32::from(tell);
        request.extend(flags.to_le_bytes());
        request.extend([left, top, width, height].map(f32::to_le_bytes).concat());
        self.wire.send(request, 0);
    }

    pub fn touched(&self) -> Option<[f32; 4]> {
        self.wishes.touch
    }

    pub fn faces(&mut self, message: &[u8]) {
        let mut message = message.to_vec();
        if let Some(window) = &self.window {
            window.faces(&mut message);
        }
        self.wire.send(message, 0);
    }

    pub fn receive(&mut self) -> io::Result<Option<Decision>> {
        let Some(mut answer) = self.wire.receive()? else { return Ok(None) };
        let merge = self.merges.then(|| merge(&mut answer, DECISION));
        let (answer, lamp) = answer.split_at(self.length());
        let lamp = Some(Fields(lamp)).filter(|_| lamp.len() == LAMP);
        // The share has no end when there is no other light, and `max` makes 0 of what is no number.
        self.lamp = lamp.map(|l| Lamp { state: l.long(0), ma: l.long(4), share: l.float(8).max(0.0) });
        let sequence = self.sequences.pop_front().ok_or_else(|| unknown("unsolicited decision"))?;
        let next = Decision { merge, ..decision(answer)? };
        if self.lamp.is_none_or(|l| l.state != PHOTO)
            && (next.sequence != sequence || next.frame != sequence.wrapping_add(self.delay.into()))
        {
            return Err(unknown("decision frame"));
        }
        Ok(Some(next))
    }

    /// Up to four photos, each with a correction in stops, or `None` for the exposure of a single photo.
    /// The result has `None` for a photo that the sensor cannot take. Waits about 20 milliseconds,
    /// and drops decisions that nobody has received yet.
    pub fn photos(&mut self, stops: &[Option<f32>]) -> io::Result<Vec<Option<PhotoExposure>>> {
        if !self.photos || stops.len() > PHOTOS {
            return Err(ErrorKind::Unsupported.into());
        }
        let mut request = b"A3B1".to_vec();
        for stop in (0..PHOTOS).map(|i| stops.get(i).copied().flatten()) {
            let tenths = (stop.unwrap_or(0.0) * 10.0).round() as i8;
            request.extend([u8::from(stop.is_some()), tenths as u8]);
        }
        let answer = self.wire.ask(request, 8 + 32 * PHOTOS)?;
        self.sequences.clear();
        let fields = Fields(&answer);
        if &answer[..4] != b"A3E1" || fields.long(4) != 0 {
            return Err(unknown("answer"));
        }
        let photo = |i: usize| {
            let at = 8 + 32 * i;
            let photo = PhotoExposure {
                frame_lines: fields.long(at),
                exposure_lines: fields.long(at + 4),
                gain_code: fields.long(at + 8),
                digital_gain_code: fields.long(at + 12),
                gain: fields.float(at + 16),
                isp_gain: fields.float(at + 20),
                safe_gain: fields.float(at + 24),
                contrast: fields.float(at + 28),
            };
            if photo.exposure_lines == 0 {
                return Ok(None);
            }
            let gains = [photo.gain, photo.isp_gain, photo.safe_gain];
            if !fields.sensor_controls(at)
                || !gains.iter().all(|v| v.is_finite() && *v > 0.0)
                || !photo.contrast.is_finite()
            {
                return Err(unknown("photo exposure"));
            }
            Ok(Some(photo))
        };
        (0..stops.len()).map(photo).collect()
    }
}

/// Leaves out the blocks that services do not know. `None` when the statistics are not what a
/// service expects.
fn add_known_blocks(data: &[u8], request: &mut Vec<u8>) -> Option<()> {
    let start = request.len();
    request.extend(data.get(..8)?);
    let mut rest = &data[8..];
    while !rest.is_empty() {
        let size = Fields(rest.get(..8)?).long(4) as usize;
        let (block, after) = rest.split_at_checked(size.max(8))?;
        if u16::from_le_bytes([block[0], block[1]]) <= LAST_BLOCK {
            request.extend(block);
        }
        rest = after;
    }
    let size = request.len() - start;
    request[start + 4..start + 8].copy_from_slice(&(size as u32 - 8).to_le_bytes());
    (size == STATISTICS).then_some(())
}

pub(crate) struct Fields<'a>(pub &'a [u8]);

impl Fields<'_> {
    fn sensor_controls(&self, at: usize) -> bool {
        let [frame, lines, analogue, digital] = [0, 4, 8, 12].map(|i| self.long(at + i));
        (1..=frame).contains(&lines) && [frame, analogue, digital].iter().all(|&v| i32::try_from(v).is_ok())
    }

    pub fn long(&self, at: usize) -> u32 {
        u32::from_le_bytes([0, 1, 2, 3].map(|i| self.0[at + i]))
    }

    pub fn wide(&self, at: usize) -> u64 {
        u64::from(self.long(at)) | (u64::from(self.long(at + 4)) << 32)
    }

    pub fn float(&self, at: usize) -> f32 {
        f32::from_bits(self.long(at))
    }
}

fn merge(answer: &mut Vec<u8>, at: usize) -> [u16; 20] {
    let bytes: Vec<u8> = answer.drain(at..at + MERGE).collect();
    std::array::from_fn(|i| u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]))
}

fn decision(data: &[u8]) -> io::Result<Decision> {
    let fields = Fields(data);
    let more = match &data[..4] {
        b"A3R1" => false,
        b"A3R2" => data.len() == DECISION + BRIGHT,
        b"A3R3" => data.len() == DECISION + BRIGHT + LOOK,
        _ => return Err(unknown("answer")),
    };
    if fields.long(4) != 0 {
        return Err(unknown("answer"));
    }
    let [gain, isp_gain, predictive, red, green, blue] = [40, 44, 48, 52, 56, 60].map(|at| fields.float(at));
    // The service sends zeros while it has none.
    let look = (data.len() == DECISION + BRIGHT + LOOK).then_some(DECISION + BRIGHT);
    let matrix = look.map(|at| std::array::from_fn(|i| fields.float(at + 4 * i))).filter(|m| *m != [0.0; 9]);
    let tones = look.map(|at| std::array::from_fn(|i| fields.long(at + 36 + 4 * i))).filter(|t| t[0] != 0);
    let notes = look.map(|at| std::array::from_fn(|i| fields.float(at + 548 + 4 * i)));
    let notes = notes.filter(|n| *n != [0.0; 16] && n.iter().all(|v| v.is_finite()));
    let light = Light {
        gain: fields.float(80),
        lux: fields.float(68),
        temperature_k: fields.long(64) as f32,
        contrast: fields.float(72).max(1.0),
        matrix,
        tones,
        notes,
        led: 0.0,
    };
    let decision = Decision {
        sequence: fields.long(8),
        frame: fields.long(12),
        frame_lines: fields.long(16),
        exposure_lines: fields.long(20),
        gain_code: fields.long(24),
        digital_gain_code: fields.long(28),
        exposure_ns: fields.wide(32),
        gain,
        isp_gain,
        predictive,
        white_balance: [red, green, blue],
        light,
        settled: fields.long(76) != 0,
        bright: (more && fields.long(92) & 1 != 0).then(|| (fields.long(84), fields.long(88))),
        touch: match if more { (fields.long(92) >> 4) & 3 } else { 0 } {
            0 => Touch::None,
            1 => Touch::Converging,
            2 => Touch::Done,
            _ => Touch::Changed,
        },
        merge: None,
    };
    let positive = [gain, isp_gain, predictive, red, blue, light.gain, light.temperature_k];
    let valid = positive.iter().all(|v| v.is_finite() && *v > 0.0)
        && green == 1.0
        && light.lux.is_finite()
        && light.contrast.is_finite()
        // What the image processor can take: 4 bits before the point, factors below 64
        && light.matrix.is_none_or(|m| m.iter().all(|v| v.abs() < 15.9))
        && light.tones.is_none_or(|t| t[..64].iter().all(|v| *v < 1 << 18) && t[64..].iter().all(|v| (*v as i32).unsigned_abs() < 1 << 25))
        && fields.sensor_controls(16);
    valid.then_some(decision).ok_or_else(|| unknown("decision"))
}

pub(crate) fn unknown(what: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, format!("unknown {what}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{os::unix::net::UnixListener, path::PathBuf, thread::JoinHandle, time::Instant};

    pub fn serve(name: &str, service: impl FnOnce(UnixStream) + Send + 'static) -> (PathBuf, JoinHandle<()>) {
        let path = std::env::temp_dir().join(format!("parfocal-{}-{name}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        (path, thread::spawn(move || service(listener.accept().unwrap().0)))
    }

    pub fn reply(sequence: u32, frame: u32, lines: u32) -> Vec<u8> {
        let mut data = b"A3R1".to_vec();
        data.extend([0, sequence, frame, 3500, lines, 64, 256].map(u32::to_le_bytes).concat());
        data.extend(20_000_000u64.to_le_bytes());
        data.extend([4.0f32, 1.5, 1.1, 1.8, 1.0, 2.2].map(f32::to_le_bytes).concat());
        data.extend(4100u32.to_le_bytes());
        data.extend([250.0f32, 0.5].map(f32::to_le_bytes).concat());
        data.extend(1u32.to_le_bytes());
        data.extend(3.5f32.to_le_bytes());
        data
    }

    fn bright(mut reply: Vec<u8>, numbers: [u32; 3]) -> Vec<u8> {
        reply[3] = b'2';
        reply.extend(numbers.map(u32::to_le_bytes).concat());
        reply
    }

    pub fn decision_for_tests() -> Decision {
        let mut decision = decision(&reply(1, 5, 1000)).unwrap();
        decision.light.lux = 250.5;
        decision
    }

    pub fn greeting() -> Vec<u8> {
        [b"A3H3".to_vec(), [0, 4].map(u32::to_le_bytes).concat(), reply(1, 0, 1000)].concat()
    }

    fn statistics() -> Vec<u8> {
        let block = |kind: u16, size: usize| {
            let mut block = vec![7; size];
            block[..4].copy_from_slice(&[kind, 0].map(u16::to_le_bytes).concat());
            block[4..8].copy_from_slice(&(size as u32).to_le_bytes());
            block
        };
        let blocks = [block(0x8001, STATISTICS - 8 - 100), block(0x8006, 816), block(0x8003, 100)].concat();
        [[1, blocks.len() as u32].map(u32::to_le_bytes).concat(), blocks].concat()
    }

    fn wait(service: &mut ExposureService) -> io::Result<Decision> {
        let begin = Instant::now();
        loop {
            if let Some(decision) = service.receive()? {
                return Ok(decision);
            }
            assert!(begin.elapsed() < Duration::from_secs(5), "no answer");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn statistics_go_out_and_decisions_come_back() {
        let (path, server) = serve("decide", |mut client| {
            client.write_all(&greeting()).unwrap();
            let mut wishes = [0; 28];
            client.read_exact(&mut wishes).unwrap();
            assert_eq!((&wishes[..4], Fields(&wishes).float(4), Fields(&wishes).long(8)), (&b"A3C1"[..], 2.0, 13));
            assert_eq!(Fields(&wishes).float(24), 0.25);
            for sequence in [5, 6] {
                let mut request = vec![0; 28 + STATISTICS];
                client.read_exact(&mut request).unwrap();
                let fields = Fields(&request);
                assert_eq!((&request[..4], fields.long(4), fields.wide(8)), (&b"A3Q2"[..], sequence, 0));
                assert_eq!([16, 20, 24].map(|at| fields.long(at)), [1000, 64, STATISTICS as u32]);
                assert_eq!((fields.long(28), fields.long(32)), (1, STATISTICS as u32 - 8));
                assert_eq!(fields.long(28 + STATISTICS - 100) & 0xffff, 0x8003);
                let reply = reply(sequence, sequence + 4, 2000);
                client.write_all(&bright(reply, [70, 180, if sequence == 5 { 0x20 } else { 1 }])).unwrap();
            }
        });
        let mut service = ExposureService::connect(&path, false).unwrap();
        assert_eq!((service.first.exposure_lines, service.first.settled), (1000, true));
        let wishes = Wishes {
            compensation: 3.0,
            lock: true,
            flat: true,
            metering: Metering::Spot,
            touch: Some([0.5, 0.5, 0.25, 0.25]),
            held: Held::Gain(2.0),
        };
        service.wish(wishes);
        service.wish(wishes);
        for sequence in [5, 6] {
            service.submit(sequence, 1000, 64, &statistics()).unwrap();
        }
        let got = wait(&mut service).unwrap();
        assert_eq!((got.sequence, got.frame, got.frame_lines, got.exposure_lines), (5, 9, 3500, 2000));
        assert_eq!((got.gain_code, got.digital_gain_code, got.exposure_ns), (64, 256, 20_000_000));
        assert_eq!((got.gain, got.isp_gain, got.predictive), (4.0, 1.5, 1.1));
        assert_eq!(got.white_balance, [1.8, 1.0, 2.2]);
        assert_eq!(
            got.light,
            Light {
                gain: 3.5,
                lux: 250.0,
                temperature_k: 4100.0,
                contrast: 1.0,
                matrix: None,
                tones: None,
                notes: None,
                led: 0.0
            }
        );
        assert_eq!((got.bright, got.touch), (None, Touch::Done), "not measured");
        let got = wait(&mut service).unwrap();
        assert_eq!((got.sequence, got.bright), (6, Some((70, 180))));
        server.join().unwrap();
        service.submit(7, 0, 0, &statistics()).unwrap();
        assert!(wait(&mut service).is_err());
        assert!(service.submit(7, 0, 0, &[0; 100]).is_err(), "these are not statistics");
    }

    #[test]
    fn leaving_the_tones_to_an_app_does_not_lock_touch_exposure() {
        let part = [0.125, 0.25, 0.25, 0.5];
        for (knows, tones) in [(0, 0), (11, 0), (5, 2), (21, 18)] {
            let (path, server) = serve(&format!("touch{knows}"), move |mut client| {
                client.set_read_timeout(Some(TIMEOUT)).unwrap();
                let mut greeting = greeting();
                greeting[20] = knows;
                client.write_all(&greeting).unwrap();
                for flags in [tones, tones | 1] {
                    let mut request = [0; 28];
                    client.read_exact(&mut request).unwrap();
                    let fields = Fields(&request);
                    assert_eq!(&request[..4], b"A3C1");
                    assert_eq!((fields.float(4), fields.long(8)), (-1.0, flags));
                    assert_eq!([12, 16, 20, 24].map(|i| fields.float(i)), part);
                }
            });
            let mut service = ExposureService::connect(&path, false).unwrap();
            for lock in [false, true] {
                service.wish(Wishes { compensation: -1.0, lock, flat: true, touch: Some(part), ..Default::default() });
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn a_touch_counts_from_the_corner_of_the_zoom() {
        let (whole, half) = ([0.5, 0.5, 0.25, 0.25], [0.5, 0.5, 0.5, 0.5]);
        for (knows, second) in [(17, Some(half)), (21, None)] {
            let (path, server) = serve(&format!("zoom{knows}"), move |mut client| {
                let mut greeting = greeting();
                greeting[20] = knows;
                client.write_all(&greeting).unwrap();
                let mut got = vec![];
                client.read_to_end(&mut got).unwrap();
                let parts: Vec<_> = got.chunks(28).map(|m| [12, 16, 20, 24].map(|i| Fields(m).float(i))).collect();
                assert_eq!(parts, [Some(whole), second].into_iter().flatten().collect::<Vec<_>>());
            });
            let mut service = ExposureService::connect(&path, false).unwrap();
            let all = Rect { left: 0, top: 0, width: 4624, height: 3468 };
            for shown in [all, Rect { left: 1156, top: 867, width: 2312, height: 1734 }] {
                service.look(shown, (4624, 3468));
                service.wish(Wishes { touch: Some(whole), ..Default::default() });
                service.wish(Wishes { touch: Some(whole), ..Default::default() });
            }
            assert_eq!(service.touched(), Some(whole));
            thread::sleep(Duration::from_millis(50));
            drop(service);
            server.join().unwrap();
        }
    }

    #[test]
    fn a_photo_with_flash_changes_the_answers_from_then_on() {
        let (path, server) = serve("flash", |mut client| {
            let mut greeting = greeting();
            greeting[20] = 3;
            client.write_all(&greeting).unwrap();
            for sequence in 5..8 {
                if sequence == 6 {
                    let mut request = [0; 16];
                    client.read_exact(&mut request).unwrap();
                    assert_eq!(request, *b"A3P1\x05\0\0\0A3P1\x08\0\0\0");
                }
                let mut request = vec![0; 28 + STATISTICS];
                client.read_exact(&mut request).unwrap();
                let mut reply = bright(reply(sequence, sequence + 4, 2000), [70, 180, 1]);
                if sequence > 5 {
                    reply.extend([LENS, 120].map(u32::to_le_bytes).concat());
                    reply.extend(if sequence == 6 { 2.5f32 } else { f32::NAN }.to_le_bytes());
                }
                client.write_all(&reply).unwrap();
            }
        });
        let mut service = ExposureService::connect(&path, false).unwrap();
        service.submit(5, 1000, 64, &statistics()).unwrap();
        service.flash(false, true).unwrap();
        service.focused();
        assert_eq!((wait(&mut service).unwrap().sequence, service.lamp), (5, None));
        service.submit(6, 1000, 64, &statistics()).unwrap();
        let got = wait(&mut service).unwrap();
        assert_eq!((got.sequence, got.bright), (6, Some((70, 180))));
        assert_eq!(service.lamp, Some(Lamp { state: LENS, ma: 120, share: 2.5 }));
        service.submit(7, 1000, 64, &statistics()).unwrap();
        assert!(wait(&mut service).is_ok_and(|got| got.sequence == 7));
        assert_eq!(service.lamp.unwrap().share, 0.0);
        server.join().unwrap();
        let (path, server) = serve("no-flash", |mut client| client.write_all(&super::tests::greeting()).unwrap());
        let error = ExposureService::connect(&path, false).unwrap().flash(true, false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        server.join().unwrap();
    }

    #[test]
    fn half_of_the_exposure_by_hand_goes_to_a_service_that_knows_it() {
        for knows in [0, 8] {
            let (path, server) = serve(&format!("half{knows}"), move |mut client| {
                let mut greeting = greeting();
                greeting[20] = knows;
                client.write_all(&greeting).unwrap();
                let mut got = vec![];
                client.read_to_end(&mut got).unwrap();
                let half = |kind: u32, ns: u64, gain: f32| {
                    [b"A3X1".to_vec(), kind.to_le_bytes().into(), ns.to_le_bytes().into(), gain.to_le_bytes().into()]
                        .concat()
                };
                let mut expected = vec![];
                if knows == 8 {
                    expected.extend([half(1, 0, 2.5), half(3, 20_000_000, 0.0), half(3, 10_000, 0.0), half(0, 0, 0.0)]);
                }
                let found: Vec<_> = got.windows(20).filter(|w| w.starts_with(b"A3X1")).map(<[u8]>::to_vec).collect();
                assert_eq!(found, expected);
            });
            let mut service = ExposureService::connect(&path, false).unwrap();
            assert_eq!(service.halves, knows == 8);
            for held in [Held::Gain(2.5), Held::Gain(2.5), Held::Time(20_000_000), Held::Time(1), Held::Neither] {
                service.wish(Wishes { held, ..Default::default() });
            }
            service.submit(1, 0, 0, &statistics()).unwrap();
            thread::sleep(Duration::from_millis(50));
            drop(service);
            server.join().unwrap();
        }
    }

    #[test]
    fn a_decision_is_for_the_statistics_we_sent() {
        let (path, server) = serve("delayed", |mut client| {
            client.write_all(&greeting()).unwrap();
            for (sequence, frame) in [(5, u32::MAX), (8, 12)] {
                let mut request = vec![0; 28 + STATISTICS];
                client.read_exact(&mut request).unwrap();
                client.write_all(&bright(reply(sequence, frame, 2000), [0; 3])).unwrap();
            }
        });
        let mut service = ExposureService::connect(&path, false).unwrap();
        for sequence in [5, 6] {
            service.submit(sequence, 1000, 64, &statistics()).unwrap();
            assert!(wait(&mut service).is_err());
        }
        server.join().unwrap();
    }

    #[test]
    fn sensor_controls_fit_signed_driver_values() {
        for at in [16, 20, 24, 28] {
            let mut answer = reply(5, 9, 2000);
            answer[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(decision(&answer).is_err());
        }
        assert!(decision(&reply(5, 9, 3501)).is_err());
    }

    #[test]
    fn refuses_the_most_negative_tone_slope() {
        let mut answer = bright(reply(5, 9, 2000), [0; 3]);
        answer[3] = b'3';
        answer.extend([0; 36]);
        answer.extend([4096u32; 64].map(u32::to_le_bytes).concat());
        answer.extend([i32::MIN; 64].map(i32::to_le_bytes).concat());
        answer.extend([0; 64]);
        assert!(decision(&answer).is_err());
    }

    #[test]
    fn a_service_can_decide_on_colours_and_tones() {
        let (path, server) = serve("look", |mut client| {
            let mut greeting = greeting();
            greeting[20] = 5;
            client.write_all(&greeting).unwrap();
            for (sequence, matrix, tone) in [(5, 0.0f32, 0u32), (6, 1.5, 4096), (7, 1.5, 1 << 18)] {
                let mut request = vec![0; 28 + 100];
                client.read_exact(&mut request).unwrap();
                let fields = Fields(&request);
                assert_eq!((&request[..4], fields.long(4), fields.long(24)), (&b"A3Q3"[..], sequence, 100));
                assert_eq!(request[28..], [9; 100]);
                let mut reply = bright(reply(sequence, sequence + 4, 2000), [0; 3]);
                reply[3] = b'3';
                reply.extend([matrix; 9].map(f32::to_le_bytes).concat());
                reply.extend([tone; 128].map(u32::to_le_bytes).concat());
                reply.extend([matrix; 16].map(f32::to_le_bytes).concat());
                client.write_all(&reply).unwrap();
            }
        });
        let mut service = ExposureService::connect(&path, false).unwrap();
        let mut looks = (5..8).map(|sequence| {
            service.submit(sequence, 1000, 64, &[9; 100]).unwrap();
            wait(&mut service).map(|got| (got.light.matrix, got.light.tones, got.light.notes))
        });
        assert_eq!(looks.next().unwrap().unwrap(), (None, None, None), "nothing yet");
        assert_eq!(looks.next().unwrap().unwrap(), (Some([1.5; 9]), Some([4096; 128]), Some([1.5; 16])));
        assert!(looks.next().unwrap().is_err(), "the image processor cannot do this");
        server.join().unwrap();
    }

    #[test]
    fn a_series_of_photos_gets_its_exposures() {
        let (path, server) = serve("photos", |mut client| {
            client.write_all(&greeting()).unwrap();
            let mut request = [0; 28 + STATISTICS];
            client.read_exact(&mut request).unwrap();
            client.write_all(&bright(reply(1, 5, 2000), [70, 180, 1])).unwrap();
            let mut request = [0; 12];
            client.read_exact(&mut request).unwrap();
            assert_eq!(request, *b"A3B1\x01\x00\x01\xe2\x00\x00\x00\x00");
            let mut answer = b"A3E1\0\0\0\0".to_vec();
            for lines in [2000u32, 0, 500, 0] {
                answer.extend([3500, lines, 64, 256].map(u32::to_le_bytes).concat());
                answer.extend([4.0f32, 1.5, 3.5, 2.0].map(f32::to_le_bytes).concat());
            }
            client.write_all(&answer).unwrap();
            client.read_exact(&mut request).unwrap();
            answer[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
            client.write_all(&answer).unwrap();
            client.read_exact(&mut request).unwrap();
            answer[12..16].copy_from_slice(&2000u32.to_le_bytes());
            answer[24..28].copy_from_slice(&f32::NAN.to_le_bytes());
            client.write_all(&answer).unwrap();
        });
        let mut service = ExposureService::connect(&path, false).unwrap();
        service.submit(1, 0, 0, &statistics()).unwrap();
        let photos = service.photos(&[Some(0.0), Some(-3.0), None]).unwrap();
        assert_eq!(
            photos.iter().map(|p| p.map(|p| p.exposure_lines)).collect::<Vec<_>>(),
            [Some(2000), None, Some(500)]
        );
        let first = photos[0].unwrap();
        assert_eq!((first.gain, first.isp_gain, first.safe_gain, first.contrast), (4.0, 1.5, 3.5, 2.0));
        assert!(service.photos(&[None; 5]).is_err());
        assert!(service.photos(&[None]).is_err());
        assert!(service.photos(&[None]).is_err());
        server.join().unwrap();
    }

    #[test]
    fn merged_exposures_come_behind_each_decision() {
        let numbers = |first: u16| -> [u16; 20] { std::array::from_fn(|i| first + i as u16) };
        let bytes = move |first| numbers(first).map(u16::to_le_bytes).concat();
        let (path, server) = serve("merge", move |mut client| {
            client.write_all(&[greeting(), bytes(100)].concat()).unwrap();
            client.read_exact(&mut [0; 8]).unwrap();
            let mut request = vec![0; 28 + STATISTICS];
            client.read_exact(&mut request).unwrap();
            assert_eq!((Fields(&request).long(16), Fields(&request).long(20)), (0, 0));
            let mut reply = bright(reply(5, 9, 2000), [70, 180, 1]);
            reply.splice(DECISION..DECISION, bytes(200));
            reply.extend([LENS, 120, 0].map(u32::to_le_bytes).concat());
            client.write_all(&reply).unwrap();
        });
        let mut service = ExposureService::connect(&path, true).unwrap();
        assert_eq!((service.first.exposure_lines, service.first.merge), (1000, Some(numbers(100))));
        service.flash(false, false).ok();
        (service.flash, service.photos) = (true, true);
        service.flash(false, false).unwrap();
        service.submit(5, 1000, 64, &statistics()).unwrap();
        let got = wait(&mut service).unwrap();
        assert_eq!((got.exposure_lines, got.bright, got.merge), (2000, Some((70, 180)), Some(numbers(200))));
        assert_eq!(service.lamp.map(|l| (l.state, l.ma)), Some((LENS, 120)));
        server.join().unwrap();
    }

    #[test]
    fn a_slow_photo_reply_has_one_deadline() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let mut wire = Wire::new(client).unwrap();
        let worker = thread::spawn(move || {
            server.read_exact(&mut [0]).unwrap();
            for byte in 0..3 {
                thread::sleep(TIMEOUT / 2);
                if server.write_all(&[byte]).is_err() {
                    break;
                }
            }
        });
        assert_eq!(wire.ask(vec![1], 3).unwrap_err().kind(), ErrorKind::TimedOut);
        worker.join().unwrap();
        assert!(wire.receive().is_err());
    }

    #[test]
    fn a_silent_service_never_holds_up_a_frame() {
        let (done, wait_for) = mpsc::channel::<()>();
        let (path, server) = serve("silent", move |mut client| {
            client.write_all(&greeting()).unwrap();
            let _ = wait_for.recv();
        });
        let mut service = ExposureService::connect(&path, false).unwrap();
        let (data, begin) = (statistics(), Instant::now());
        for sequence in 0..20 {
            service.submit(sequence, 0, 0, &data).unwrap();
            assert_eq!(service.receive().unwrap(), None);
        }
        assert!(begin.elapsed() < Duration::from_secs(1), "{:?}", begin.elapsed());
        assert!(wait(&mut service).is_err(), "it has to give up at some time");
        drop(done);
        server.join().unwrap();
    }
}
