//! The client for a service that moves the lens. See `docs/control-service.md`.

use crate::service::{connect, unknown, Fields, Job, Wire};
use parfocal_3a::{Decision, FocusState};
use parfocal_pipeline::{FocusWindows, PhaseFrame, FOCUS_BLOCK};
use parfocal_v4l2::Rect;
use std::{
    fs::File,
    io::{self, ErrorKind, Read},
    mem,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{fs::FileExt, net::UnixStream},
    },
    path::Path,
    sync::Arc,
};

const GREETING: usize = 96;
const ANSWER: usize = 288;
/// The same from a service that takes everything the driver measured.
const WHOLE_ANSWER: usize = 24 + FOCUS_BLOCK;
const WINDOWS: usize = 25;
/// Pixels in a line of the phase image, and the size of the file for it.
const PHASE_WIDTH: usize = 472;
const PHASE_FILE: u64 = 3_264_512;
/// More than any image from focus pixels has.
const LARGEST_PHASE_FILE: u64 = 1 << 24;
/// Parts of a request's flags.
const CONTRAST: u32 = 1;
const PHASE: u32 = 2 | 4;
const CONTINUOUS: u32 = mode(1, 2);
const SEARCH: u32 = mode(0, 0);
const REST: u32 = mode(0, 7);
/// Stock Android asks this often before the first statistics are there. Without that, the
/// lens starts two frames later.
const EARLY: usize = 3;
/// The first request whose answer counts for `Nearness`, as on stock Android.
const SETTLED: u32 = 30;
/// Bytes of the contrast windows in a request.
const CONTRAST_SIZE: usize = WINDOWS * (4 * 8 + 2 * 4);

const fn mode(mode: u32, command: u32) -> u32 {
    0x100 | (mode << 4) | (command << 12)
}

/// How a frame was taken.
#[derive(Debug, Clone, Copy)]
pub struct Shot {
    pub decision: Decision,
    pub frame_ns: f64,
    /// Lines of the readout.
    pub height: u32,
    pub taken: Taken,
}

/// The settings of the drivers for a frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct Taken {
    pub number: u32,
    pub exposure_lines: u32,
    pub gain_code: u32,
    /// When the lens was sent somewhere, in frames, and the code.
    pub lens: (f64, i32),
}

/// What the service has decided.
#[derive(Debug, Clone, PartialEq)]
pub struct Move {
    /// A code for the lens driver.
    pub lens: Option<i32>,
    pub state: FocusState,
    /// Where and how to measure contrast from now on.
    pub windows: FocusWindows,
}

/// A session with a service for the focus.
pub struct FocusService {
    wire: Wire,
    /// The service reads phase images from here.
    phase: Option<Arc<File>>,
    /// It takes all that the driver measured, and codes of the lens driver.
    whole: bool,
    /// Lowest and highest code of the lens driver.
    range: (i32, i32),
    /// The service's lens position, and its last pair with a code inside `range`.
    position: i32,
    known: (i32, i32),
    sequence: u32,
    /// Search on request only.
    once: bool,
    wanted: bool,
    /// The request that began the last search.
    search: Option<u32>,
    state: FocusState,
    view: [u32; 9],
    watch: Watch,
    nearness: Nearness,
    /// The light index of the newest decision.
    lux: f32,
}

impl FocusService {
    /// `start` is the service's position for the start of a stream and the lens code there.
    pub fn connect(path: &Path, range: (i32, i32), start: (i32, i32)) -> io::Result<Self> {
        let mut socket = connect(path)?;
        let (greeting, phase) = greeting(&mut socket)?;
        let fields = Fields(&greeting);
        let whole = &greeting[..4] == b"A3H4";
        if !whole && &greeting[..4] != b"A3H3" || fields.long(4) != 0 {
            return Err(unknown("greeting"));
        }
        let size = phase.as_ref().map(|f| f.metadata().map_or(0, |m| m.len()));
        if size.is_some_and(|size| if whole { size > LARGEST_PHASE_FILE } else { size != PHASE_FILE }) {
            return Err(unknown("file for phase images"));
        }
        let place = (fields.long(8) as i32).clamp(range.0, range.1);
        let start = if whole { (place, place) } else { start };
        Ok(Self {
            wire: Wire::new(socket)?,
            phase: phase.map(Arc::new),
            whole,
            range,
            position: start.0,
            known: start,
            sequence: 0,
            once: false,
            wanted: false,
            search: None,
            state: FocusState::Scanning,
            view: [0; 9],
            watch: Watch::default(),
            nearness: Nearness::default(),
            lux: 0.0,
        })
    }

    /// The code of the lens driver that a stream begins with.
    pub fn start(&self) -> i32 {
        self.known.1
    }

    /// Search on request only, or all the time. A request can come first.
    pub fn set_once(&mut self, once: bool) {
        if mem::replace(&mut self.once, once) != once {
            self.search = None;
        }
    }

    /// Search now.
    pub fn trigger(&mut self) {
        (self.wanted, self.state) = (true, FocusState::Scanning);
    }

    /// Right after `trigger`, this is a search.
    pub fn state(&self) -> FocusState {
        self.state
    }

    /// The subject is nearer than the lens can focus. Only a service that measures the defocus knows that.
    pub fn too_close(&self) -> bool {
        self.nearness.close
    }

    /// What is shown, and what has to be sharp. Both are parts of the readout.
    pub fn look(&mut self, shown: Rect, touch: Option<Rect>) {
        let part = |r: Rect| [r.left as u32, r.top as u32, r.width, r.height];
        let [x, y, w, h] = touch.map_or([0; 4], part);
        let [left, top, width, height] = part(shown);
        let view = [left, top, width, height, x, y, w, h, u32::from(touch.is_some())];
        if mem::replace(&mut self.view, view) != view {
            self.watch = Watch::default();
            self.wire.send([&b"A3C2"[..], &view.map(u32::to_le_bytes).concat()].concat(), 0);
        }
    }

    /// The faces for all statistics from now on, as an `A3D3` message.
    pub fn faces(&mut self, message: &[u8]) {
        self.wire.send(message.to_vec(), 0);
    }

    /// Begin a stream, before its first frame. `shot` is how that will be taken.
    pub fn begin(&mut self, shot: &Shot) {
        if self.whole {
            return;
        }
        for _ in 0..EARLY {
            self.sequence += 1;
            let mut request = head(self.sequence, if self.once { REST } else { CONTINUOUS }, self.position, shot);
            request.resize(request.len() + CONTRAST_SIZE, 0);
            self.wire.send(request, ANSWER);
        }
    }

    /// The service still works on an earlier frame, so this one would be left out.
    pub fn busy(&self) -> bool {
        self.wire.waiting > 0
    }

    /// Hand over the statistics of a frame, and its phase image if there is one.
    pub fn submit(&mut self, shot: &Shot, statistics: &[u8], phase: Option<PhaseFrame>) -> io::Result<()> {
        self.lux = shot.decision.light.lux;
        let phase = self.phase.clone().zip(phase);
        if self.whole {
            return self.submit_whole(shot, statistics, phase);
        }
        let contrast = contrast(statistics).ok_or_else(|| unknown("focus statistics"))?;
        // Without phase images a service does not notice that the scene has changed.
        let settled = self.state != FocusState::Scanning && !self.once && phase.is_none();
        self.wanted |= self.watch.lost(settled.then_some(contrast.1));
        self.sequence += 1;
        let flags = match (mem::take(&mut self.wanted), self.once) {
            (true, _) => {
                self.search = Some(self.sequence);
                SEARCH
            }
            (_, true) => REST,
            _ => CONTINUOUS,
        };
        let flags = flags | CONTRAST | if phase.is_some() { PHASE } else { 0 };
        let mut request = head(self.sequence, flags, self.position, shot);
        request.extend(contrast.0);
        let before = phase
            .map(|(file, frame)| Box::new(move || unpack(&frame, &file)) as Box<dyn FnOnce() -> io::Result<()> + Send>);
        self.wire.run(Job { before, request, answer: ANSWER });
        Ok(())
    }

    fn submit_whole(
        &mut self,
        shot: &Shot,
        statistics: &[u8],
        phase: Option<(Arc<File>, PhaseFrame)>,
    ) -> io::Result<()> {
        self.sequence += 1;
        let search = mem::take(&mut self.wanted);
        if search {
            self.search = Some(self.sequence);
        }
        let flags = u32::from(phase.is_some()) | (u32::from(search) << 4) | (u32::from(self.once) << 5);
        let Taken { number, exposure_lines, gain_code, lens } = shot.taken;
        let (stride, size) = phase.as_ref().map_or((0, 0), |(_, frame)| (frame.stride as u32, frame.data.len() as u32));
        let mut request = b"A3F2".to_vec();
        let mut add = |values: &[u32]| values.iter().for_each(|v| request.extend(v.to_le_bytes()));
        add(&[self.sequence, flags, number, ((shot.frame_ns / 1e6) as f32).to_bits(), exposure_lines, gain_code]);
        add(&[lens.1 as u32, ((f64::from(number) - lens.0) as f32).to_bits(), stride, size, statistics.len() as u32]);
        request.extend(statistics);
        let write = |(file, frame): (Arc<File>, PhaseFrame)| -> io::Result<()> {
            if frame.data.len() as u64 > file.metadata()?.len() {
                return Err(unknown("phase image"));
            }
            file.write_all_at(&frame.data, 0)
        };
        let before = phase.map(|phase| Box::new(move || write(phase)) as Box<dyn FnOnce() -> io::Result<()> + Send>);
        self.wire.run(Job { before, request, answer: WHOLE_ANSWER });
        Ok(())
    }

    pub fn receive(&mut self) -> io::Result<Option<Move>> {
        let Some(answer) = self.wire.receive()? else { return Ok(None) };
        let fields = Fields(&answer);
        let expected = self.sequence - self.wire.waiting as u32;
        let name = if self.whole { b"A3S2" } else { b"A3S1" };
        if &answer[..4] != name || fields.long(4) != 0 || fields.long(8) != expected {
            return Err(unknown("answer"));
        }
        let position = fields.long(12) as i32;
        let (code, state) = if self.whole { (position, 16) } else { (fields.long(16) as i32, 36) };
        let lens = code.clamp(self.range.0, self.range.1);
        // The service's table goes further than the lens may. Codes and positions are in
        // proportion, so the position where the lens stops lies between two known ones.
        self.position = if lens == code {
            self.known = (position, code);
            position
        } else {
            let (from, at) = self.known;
            let share = f64::from(lens - at) / f64::from(code - at);
            from + (f64::from(position - from) * share).round() as i32
        };
        if !self.whole && fields.long(8) >= SETTLED {
            self.nearness.update(&Sharpness {
                state: fields.long(state),
                position,
                defocus: fields.long(20) as i32,
                confidence: fields.long(24),
                lux: self.lux,
            });
        }
        let done = match fields.long(state) {
            2 => Some(FocusState::Focused),
            3 => Some(FocusState::Failed),
            _ => None,
        };
        // On request, only an answer from after the request counts.
        let follows = !self.once || self.search.is_some_and(|first| fields.long(8) >= first);
        if follows && !self.wanted {
            // A search on request is over once the service says so.
            let keeps = self.once && self.state != FocusState::Scanning;
            self.state = done.unwrap_or(if keeps { self.state } else { FocusState::Scanning });
        }
        let word = |i: usize| u16::from_le_bytes([answer[40 + 2 * i], answer[41 + 2 * i]]);
        let windows = if self.whole {
            FocusWindows::Block(std::array::from_fn(|i| answer[24 + i]))
        } else {
            FocusWindows::Cells {
                cells: std::array::from_fn(|i| [0, 1, 2, 3].map(|j| word(4 * i + j))),
                filter: std::array::from_fn(|i| fields.long(240 + 4 * i)),
            }
        };
        Ok(Some(Move { lens: Some(lens).filter(|_| follows), state: self.state, windows }))
    }
}

/// What the service says about a frame.
#[derive(Clone, Copy)]
struct Sharpness {
    /// 1 searching, 2 sharp, 3 nothing sharp was found.
    state: u32,
    /// In the service's steps, 0 is the nearest.
    position: i32,
    /// Negative if the subject is nearer than the lens is set to.
    defocus: i32,
    confidence: u32,
    lux: f32,
}

/// Whether the subject is too close for the lens. These are the rules by which Samsung's camera offers its
/// macro lens, found in its library by reverse engineering.
#[derive(Default)]
struct Nearness {
    close: bool,
    /// Frames in a row for which each rule holds.
    frames: [u32; 4],
    position: i32,
}

impl Nearness {
    /// From this light index on it is too dark to tell.
    const DARK: f32 = 450.0;

    fn update(&mut self, now: &Sharpness) {
        let Sharpness { state, position, defocus, confidence, lux } = *now;
        let dark = lux >= Self::DARK;
        let (searching, sharp, failed) = (state == 1, state == 2, state == 3);
        let off = defocus.unsigned_abs();
        let rules = if self.close {
            [
                (off <= 100 && confidence >= 1023 && (sharp || searching), 7),
                (off <= 10 && confidence >= 300 && sharp, 30),
                (sharp && position >= 300 && position == self.position, 30),
                (dark, 15),
            ]
        } else {
            [
                (!dark && failed, 7),
                (!dark && searching && defocus < -149, 7),
                (!dark && position == 0 && defocus < -299, 15),
                (false, 1),
            ]
        };
        self.position = position;
        for (frames, (holds, _)) in self.frames.iter_mut().zip(rules) {
            *frames = if holds { *frames + 1 } else { 0 };
        }
        if self.frames.iter().zip(rules).any(|(frames, (_, enough))| *frames >= enough) {
            *self = Self { close: !self.close, ..Self::default() };
        }
    }
}

/// Notices that a settled scene changes.
#[derive(Default)]
struct Watch {
    /// Frames since the lens came to rest, and the contrast after some of them.
    age: u32,
    reference: f32,
    changed: u32,
}

impl Watch {
    /// The lens needs this many frames to stop.
    const SETTLE: u32 = 3;
    const CHANGE: f32 = 0.4;
    const PATIENCE: u32 = 3;

    /// `contrast` is `None` while there is nothing to watch.
    fn lost(&mut self, contrast: Option<f32>) -> bool {
        let Some(contrast) = contrast else {
            *self = Self::default();
            return false;
        };
        self.age += 1;
        if self.age <= Self::SETTLE {
            self.reference = contrast;
            return false;
        }
        let differs = (contrast - self.reference).abs() > Self::CHANGE * self.reference;
        self.changed = if differs { self.changed + 1 } else { 0 };
        if self.changed < Self::PATIENCE {
            return false;
        }
        *self = Self::default();
        true
    }
}

fn head(sequence: u32, flags: u32, position: i32, shot: &Shot) -> Vec<u8> {
    let d = &shot.decision;
    let fps = (1e9 / shot.frame_ns).round() as u32;
    // Brightness in APEX units with the Galaxy A52's aperture. The factor for the gain was
    // fitted to a recording of stock Android.
    let brightness = 2.0 * 1.8f64.log2() + (1e9 / d.exposure_ns as f64).log2() - (8.0 * f64::from(d.gain)).log2();
    let mut request = b"A3F1".to_vec();
    let mut add = |bytes: &[u8]| request.extend(bytes);
    [sequence, flags, position as u32].iter().for_each(|v| add(&v.to_le_bytes()));
    add(&d.light.lux.to_le_bytes());
    add(&(d.light.lux as u32).to_le_bytes());
    add(&d.gain.to_le_bytes());
    add(&fps.to_le_bytes());
    add(&(brightness as f32).to_le_bytes());
    add(&d.exposure_ns.to_le_bytes());
    // How the frame was taken when the first lines of the phase image were there, and at its
    // end. We only see whole frames.
    add(&d.gain.to_le_bytes());
    [fps, shot.height].iter().for_each(|v| add(&v.to_le_bytes()));
    add(&d.gain.to_le_bytes());
    add(&fps.to_le_bytes());
    request
}

/// The block of this type in the driver's statistics.
pub(crate) fn block(statistics: &[u8], wanted: u16) -> Option<&[u8]> {
    let mut rest = statistics.get(8..)?;
    loop {
        let size = Fields(rest.get(..8)?).long(4) as usize;
        let (block, after) = rest.split_at_checked(size.max(8))?;
        if u16::from_le_bytes([block[0], block[1]]) == wanted {
            return Some(block);
        }
        rest = after;
    }
}

/// The contrast block of the statistics in the order that the service wants, and the contrast
/// relative to the brightness.
fn contrast(statistics: &[u8]) -> Option<(Vec<u8>, f32)> {
    let records = block(statistics, 0x8006)?.get(16..).filter(|r| r.len() == 32 * WINDOWS)?;
    // Sums of both directions, their contrast, and the pixels.
    let (mut wide, mut counts, mut seen) = ([[0u64; WINDOWS]; 4], [[0u32; WINDOWS]; 2], 0u32);
    for record in records.chunks_exact(32) {
        let w = [0, 8, 16, 24].map(|at| Fields(record).wide(at));
        let window = ((w[1] >> 54) & 0xff) as usize;
        if window >= WINDOWS || seen & (1 << window) != 0 {
            return None;
        }
        seen |= 1 << window;
        for (values, value) in wide.iter_mut().zip([w[0], w[2], w[1], w[3]]) {
            values[window] = value;
        }
        wide[0][window] &= (1 << 37) - 1;
        wide[1][window] &= (1 << 37) - 1;
        wide[2][window] &= (1 << 40) - 1;
        wide[3][window] &= (1 << 40) - 1;
        counts[0][window] = (w[0] >> 39) as u32 & 0x7f_ffff;
        counts[1][window] = (w[2] >> 39) as u32 & 0x7f_ffff;
    }
    let mut out: Vec<u8> = wide.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
    out.extend(counts.iter().flatten().flat_map(|v| v.to_le_bytes()));
    let sum = |values: &[u64]| values.iter().sum::<u64>() as f32;
    Some((out, sum(&wide[2]) / sum(&wide[0]).max(1.0)))
}

/// Write a phase image with 16 bits for each pixel. The rest of the file stays zero.
fn unpack(frame: &PhaseFrame, file: &File) -> io::Result<()> {
    /// Lines at a time, so that all of it stays in the processor's cache.
    const LINES: usize = 16;
    const LINE: usize = PHASE_WIDTH * 2;
    if frame.stride < PHASE_WIDTH / 4 * 5 || frame.data.len() / frame.stride * LINE > PHASE_FILE as usize {
        return Err(unknown("phase image"));
    }
    let mut out = [0; LINES * LINE];
    for (i, lines) in frame.data.chunks(LINES * frame.stride).enumerate() {
        for (line, out) in lines.chunks_exact(frame.stride).zip(out.chunks_exact_mut(LINE)) {
            unpack_line(&line[..PHASE_WIDTH / 4 * 5], out);
        }
        file.write_all_at(&out[..lines.len() / frame.stride * LINE], (i * LINES * LINE) as u64)?;
    }
    Ok(())
}

/// Four pixels in five bytes become eight bytes: the last of the five has the lowest bits of all.
fn unpack_line(line: &[u8], out: &mut [u8]) {
    let done = unpack_quickly(line, out);
    for (group, out) in line[done * 5..].chunks_exact(5).zip(out[done * 8..].chunks_exact_mut(8)) {
        for (i, out) in out.chunks_exact_mut(2).enumerate() {
            let value = (u16::from(group[i]) << 2) | (u16::from(group[4] >> (2 * i)) & 3);
            out.copy_from_slice(&value.to_le_bytes());
        }
    }
}

/// The same for as many groups as possible, eight pixels at a time. The plain loop needs half of
/// a frame's time on the phone's small cores. Returns how many groups are done.
#[cfg(target_arch = "aarch64")]
fn unpack_quickly(line: &[u8], out: &mut [u8]) -> usize {
    use std::arch::aarch64::*;
    // 255 gives a zero byte.
    const HIGH: [u8; 16] = [0, 255, 1, 255, 2, 255, 3, 255, 5, 255, 6, 255, 7, 255, 8, 255];
    const LOW: [u8; 16] = [4, 255, 4, 255, 4, 255, 4, 255, 9, 255, 9, 255, 9, 255, 9, 255];
    const SHIFT: [i16; 8] = [0, -2, -4, -6, 0, -2, -4, -6];
    let mut done = 0;
    // 16 bytes are read for the 10 that are used.
    for (input, out) in line.windows(16).step_by(10).zip(out.chunks_exact_mut(16)) {
        // SAFETY: every aarch64 processor has NEON. `input`, `out` and the constants have the 16
        // bytes that are read or written, and these loads and stores need no alignment.
        unsafe {
            let bytes = vld1q_u8(input.as_ptr());
            let high = vreinterpretq_u16_u8(vqtbl1q_u8(bytes, vld1q_u8(HIGH.as_ptr())));
            let low = vreinterpretq_u16_u8(vqtbl1q_u8(bytes, vld1q_u8(LOW.as_ptr())));
            let low = vandq_u16(vshlq_u16(low, vld1q_s16(SHIFT.as_ptr())), vdupq_n_u16(3));
            let pixels = vorrq_u16(vshlq_n_u16::<2>(high), low);
            vst1q_u8(out.as_mut_ptr(), vreinterpretq_u8_u16(pixels));
        }
        done += 2;
    }
    done
}

#[cfg(not(target_arch = "aarch64"))]
fn unpack_quickly(_: &[u8], _: &mut [u8]) -> usize {
    0
}

/// The greeting, and the file that comes with its first byte.
fn greeting(socket: &mut UnixStream) -> io::Result<([u8; GREETING], Option<File>)> {
    let mut data = [0; GREETING];
    // Aligned for `cmsghdr`, and room for one descriptor.
    let mut control = [0u64; 8];
    let mut part = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
    // SAFETY: all zero is a valid msghdr. Its pointers are set to memory that outlives the
    // call, with the right lengths.
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    (message.msg_iov, message.msg_iovlen) = (&mut part, 1);
    (message.msg_control, message.msg_controllen) = (control.as_mut_ptr().cast(), mem::size_of_val(&control) as _);
    // SAFETY: see above.
    let got = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) };
    let got = usize::try_from(got).map_err(|_| io::Error::last_os_error())?;
    if got == 0 {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    // SAFETY: the kernel filled `control`, and the macros stay inside its length. The
    // descriptor is new and belongs to nobody else.
    let file = unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        let carries = !header.is_null()
            && ((*header).cmsg_level, (*header).cmsg_type) == (libc::SOL_SOCKET, libc::SCM_RIGHTS)
            && (*header).cmsg_len as usize == libc::CMSG_LEN(mem::size_of::<libc::c_int>() as u32) as usize;
        carries.then(|| File::from_raw_fd(libc::CMSG_DATA(header).cast::<libc::c_int>().read_unaligned()))
    };
    socket.read_exact(&mut data[got..])?;
    Ok((data, file))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::service::tests::{decision_for_tests, serve};
    use std::{
        io::Write,
        os::fd::AsFd,
        thread,
        time::{Duration, Instant},
    };

    fn send_with_file(socket: &UnixStream, data: &[u8], file: &File) {
        let mut control = [0u64; 3];
        let mut part = libc::iovec { iov_base: data.as_ptr().cast_mut().cast(), iov_len: data.len() };
        // SAFETY: as in `greeting`.
        unsafe {
            let mut message: libc::msghdr = mem::zeroed();
            (message.msg_iov, message.msg_iovlen) = (&mut part, 1);
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = libc::CMSG_SPACE(4) as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(4) as _;
            libc::CMSG_DATA(header).cast::<libc::c_int>().write_unaligned(file.as_fd().as_raw_fd());
            assert_eq!(libc::sendmsg(socket.as_raw_fd(), &message, 0), data.len() as isize);
        }
    }

    /// Contrast statistics whose windows come in reverse.
    fn statistics(sharpness: u64) -> Vec<u8> {
        let mut block = [0x8006u32, 816, 25, 0].map(u32::to_le_bytes).concat();
        for i in (0..25u64).rev() {
            let words = [(1000 + i) | ((50 + i) << 39), sharpness | (i << 54), (2000 + i) | ((60 + i) << 39), 9 + i];
            block.extend(words.map(u64::to_le_bytes).concat());
        }
        [[1u32, 8 + 816].map(u32::to_le_bytes).concat(), [0x8001u32, 8].map(u32::to_le_bytes).concat(), block].concat()
    }

    #[test]
    fn a_subject_that_is_too_close_shows_after_some_frames() {
        let say = |state, position, defocus, confidence, lux| Sharpness { state, position, defocus, confidence, lux };
        let turns = |nearness: &mut Nearness, now: Sharpness| {
            let before = nearness.close;
            (1..=40).find(|_| {
                nearness.update(&now);
                nearness.close != before
            })
        };
        let (failed, sharp) = (say(3, 120, 0, 0, 300.0), say(2, 200, 5, 400, 300.0));
        for (now, frame) in [
            (failed, Some(7)),
            (say(1, 50, -150, 900, 300.0), Some(7)),
            (say(1, 50, -149, 900, 300.0), None),
            (say(2, 0, -300, 900, 300.0), Some(15)),
            (say(2, 1, -300, 900, 300.0), None),
            (say(3, 120, 0, 0, 450.0), None),
            (sharp, None),
        ] {
            assert_eq!(turns(&mut Nearness::default(), now), frame);
        }
        for (now, frame) in [
            (say(1, 50, 100, 1023, 300.0), Some(7)),
            (say(1, 50, 101, 1023, 300.0), None),
            (sharp, Some(30)),
            (say(2, 200, 11, 400, 300.0), None),
            // The first one only shows where the lens is.
            (say(2, 300, 50, 0, 300.0), Some(31)),
            (say(3, 120, 0, 0, 450.0), Some(15)),
            (failed, None),
        ] {
            let mut nearness = Nearness::default();
            assert_eq!(turns(&mut nearness, failed), Some(7));
            assert_eq!(turns(&mut nearness, now), frame);
        }
        // One frame in between starts the count again.
        let mut nearness = Nearness::default();
        (0..30).for_each(|i| nearness.update(if i % 7 == 6 { &sharp } else { &failed }));
        assert!(!nearness.close);
    }

    pub fn answer(sequence: u32, position: u32, code: u32, state: u32) -> Vec<u8> {
        let mut data = b"A3S1".to_vec();
        data.extend([0, sequence, position, code, 5, 6, 0, 1, state].map(u32::to_le_bytes).concat());
        data.extend((0..100u16).flat_map(u16::to_le_bytes));
        data.extend((500..512u32).flat_map(u32::to_le_bytes));
        data
    }

    fn shot() -> Shot {
        let taken = Taken { number: 40, exposure_lines: 1000, gain_code: 128, lens: (37.5, 1995) };
        Shot { decision: decision_for_tests(), frame_ns: 33.3e6, height: 3468, taken }
    }

    fn wait(service: &mut FocusService) -> Move {
        let begin = Instant::now();
        loop {
            if let Some(got) = service.receive().unwrap() {
                return got;
            }
            assert!(begin.elapsed() < Duration::from_secs(5), "no answer");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn the_lens_follows_and_stays_in_its_range() {
        let path = std::env::temp_dir().join(format!("parfocal-{}-phase", std::process::id()));
        let shared = File::options().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        shared.set_len(PHASE_FILE).unwrap();
        std::fs::remove_file(&path).unwrap();
        // Lens position and flags of each request, and the answer's position, code and state.
        let script = [
            (365, CONTINUOUS | CONTRAST | PHASE, 300, 374, 1),
            // Further than the lens may go: it stops at 759, which is position 96.
            (300, CONTINUOUS | CONTRAST, 50, 846, 1),
            (96, CONTINUOUS | CONTRAST, 300, 374, 2),
            (300, SEARCH | CONTRAST, 299, 376, 1),
            (299, REST | CONTRAST, 298, 378, 2),
        ];
        let (path, server) = serve("focus", move |mut client| {
            send_with_file(&client, &[&b"A3H3"[..], &[0; 92]].concat(), &shared);
            let mut view = [0; 40];
            client.read_exact(&mut view).unwrap();
            assert_eq!((&view[..4], Fields(&view).long(20), Fields(&view).long(36)), (&b"A3C2"[..], 100, 1));
            for (i, (lens, flags, position, code, state)) in (1..).zip(script) {
                let mut request = [0; 64 + 1000];
                client.read_exact(&mut request).unwrap();
                let fields = Fields(&request);
                assert_eq!((&request[..4], fields.long(4)), (&b"A3F1"[..], i));
                assert_eq!((fields.long(12), fields.long(8)), (lens, flags), "request {i}");
                assert_eq!((fields.float(16), fields.long(20), fields.long(28)), (250.5, 250, 30));
                assert_eq!((fields.wide(36), fields.long(52)), (20_000_000, 3468));
                // The sums of the first window, and the count of the last.
                assert_eq!((fields.wide(64), fields.wide(64 + 200), fields.long(64 + 900 - 4)), (1000, 2000, 74));
                if i == 1 {
                    let mut pixels = [0; 8];
                    shared.read_exact_at(&mut pixels, 944).unwrap();
                    assert_eq!(
                        pixels.chunks(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect::<Vec<_>>(),
                        [1023, 4, 1, 2]
                    );
                }
                client.write_all(&answer(i, position, code, state)).unwrap();
            }
        });
        let mut service = FocusService::connect(&path, (187, 759), (365, 251)).unwrap();
        let rect = |left, width| Rect { left, top: 0, width, height: 90 };
        service.look(rect(0, 4000), Some(rect(100, 90)));
        service.look(rect(0, 4000), Some(rect(100, 90)));
        let mut data = vec![0; 2 * 592];
        data[592..597].copy_from_slice(&[255, 1, 0, 0, 0b10_01_00_11]);
        let frame = PhaseFrame { stride: 592, data };
        service.submit(&shot(), &statistics(77), Some(frame)).unwrap();
        assert!(service.busy());
        let got = wait(&mut service);
        assert_eq!((got.lens, got.state), (Some(374), FocusState::Scanning));
        let FocusWindows::Cells { cells, filter } = got.windows else { panic!("other windows") };
        assert_eq!((cells[24], filter[11]), ([96, 97, 98, 99], 511));
        for (lens, state) in [(759, FocusState::Scanning), (374, FocusState::Focused)] {
            service.submit(&shot(), &statistics(77), None).unwrap();
            let got = wait(&mut service);
            assert_eq!((got.lens, got.state), (Some(lens), state));
        }
        // An app wants to search by itself. Both reach us together, in this order.
        service.trigger();
        service.set_once(true);
        for state in [FocusState::Scanning, FocusState::Focused] {
            service.submit(&shot(), &statistics(77), None).unwrap();
            assert_eq!(wait(&mut service).state, state);
        }
        server.join().unwrap();
    }

    #[test]
    fn a_service_can_take_all_that_the_driver_measured() {
        let path = std::env::temp_dir().join(format!("parfocal-{}-whole", std::process::id()));
        let shared = File::options().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        shared.set_len(5000).unwrap();
        std::fs::remove_file(&path).unwrap();
        // Flags of each request, and the answer's code and state.
        let script = [(1u32, 2100u32, 1u32), (0, 9000, 2), (0x10, 2000, 2), (0x20, 2000, 2), (0x30, 2050, 3)];
        let (path, server) = serve("focus-whole", move |mut client| {
            let greeting = [&b"A3H4"[..], &[0, 1995u32].map(u32::to_le_bytes).concat(), &[0; 84]].concat();
            send_with_file(&client, &greeting, &shared);
            for (i, (flags, code, state)) in (1..).zip(script) {
                let mut request = [0; 48 + 11];
                client.read_exact(&mut request).unwrap();
                let fields = Fields(&request);
                let (stride, size) = if flags & 1 != 0 { (2520, 5000) } else { (0, 0) };
                assert_eq!((&request[..4], &request[48..]), (&b"A3F2"[..], &b"measurement"[..]));
                assert_eq!([4, 8, 12, 20, 24, 28].map(|at| fields.long(at)), [i, flags, 40, 1000, 128, 1995]);
                assert_eq!((fields.float(16), fields.float(32)), (33.3, 2.5));
                assert_eq!([36, 40, 44].map(|at| fields.long(at)), [stride, size, 11]);
                if flags & 1 != 0 {
                    let mut last = [0; 1];
                    shared.read_exact_at(&mut last, 4999).unwrap();
                    assert_eq!(last, [7]);
                }
                let mut answer = [&b"A3S2"[..], &[0, i, code, state, 0].map(u32::to_le_bytes).concat()].concat();
                answer.extend([9; FOCUS_BLOCK]);
                client.write_all(&answer).unwrap();
            }
        });
        let mut service = FocusService::connect(&path, (1447, 2334), (0, 0)).unwrap();
        service.begin(&shot());
        assert_eq!((service.start(), service.busy()), (1995, false));
        let ask = |service: &mut FocusService, phase| {
            service.submit(&shot(), b"measurement", phase).unwrap();
            let got = wait(service);
            assert_eq!(got.windows, FocusWindows::Block([9; FOCUS_BLOCK]));
            (got.lens, got.state)
        };
        let phase = PhaseFrame { stride: 2520, data: vec![7; 5000] };
        assert_eq!(ask(&mut service, Some(phase)), (Some(2100), FocusState::Scanning));
        assert_eq!(ask(&mut service, None), (Some(2334), FocusState::Focused), "it stays in its range");
        service.trigger();
        assert_eq!(ask(&mut service, None), (Some(2000), FocusState::Focused));
        service.set_once(true);
        // Nobody asked yet, so the lens stays.
        assert_eq!(ask(&mut service, None), (None, FocusState::Focused));
        service.trigger();
        assert_eq!(ask(&mut service, None), (Some(2050), FocusState::Failed));
        server.join().unwrap();
    }

    /// PARFOCAL_FOCUS_SERVICE is the socket. PARFOCAL_FOCUS_RECORDING is a directory with a line
    /// in `frames.txt` for each frame: number, light index, gain, frames per second, exposure in
    /// nanoseconds, brightness and stock's lens position. `N.qcis` are the statistics, `N.y10p`
    /// the phase images. PARFOCAL_FACES is a file with an `A3D3` message to send before each frame.
    #[test]
    #[ignore = "needs a recording and the service that decided on it"]
    fn the_lens_goes_where_it_went_in_the_recording() {
        let path = |name: &str| std::path::PathBuf::from(std::env::var_os(name).unwrap());
        let recording = path("PARFOCAL_FOCUS_RECORDING");
        let mut service = FocusService::connect(&path("PARFOCAL_FOCUS_SERVICE"), (0, 1023), (365, 251)).unwrap();
        let (mut same, mut all) = (0, 0);
        let faces = std::env::var_os("PARFOCAL_FACES").map(|file| std::fs::read(file).unwrap());
        service.begin(&shot());
        while service.busy() {
            assert_eq!(wait(&mut service).lens, Some(251));
        }
        for line in std::fs::read_to_string(recording.join("frames.txt")).unwrap().lines() {
            let v: Vec<f64> = line.split_whitespace().map(|v| v.parse().unwrap()).collect();
            let mut shot = Shot { frame_ns: 1e9 / v[3], ..shot() };
            (shot.decision.light.lux, shot.decision.gain, shot.decision.exposure_ns) =
                (v[1] as f32, v[2] as f32, v[4] as u64);
            let statistics = std::fs::read(recording.join(format!("{}.qcis", v[0]))).unwrap();
            let phase = std::fs::read(recording.join(format!("{}.y10p", v[0]))).ok();
            let brightness = f32::from_le_bytes(head(0, 0, 0, &shot)[32..36].try_into().unwrap());
            let phase = phase.map(|data| PhaseFrame { stride: 592, data });
            let seen = phase.is_some();
            faces.iter().for_each(|message| service.faces(message));
            service.submit(&shot, &statistics, phase).unwrap();
            wait(&mut service);
            println!(
                "{}: phase image {seen}, brightness {brightness:.3} for {:.3}, lens {} for {}",
                v[0], v[5], service.position, v[6]
            );
            if v[6] >= 0.0 {
                (same, all) = (same + usize::from(f64::from(service.position) == v[6]), all + 1);
            }
        }
        println!("{same} of {all} lens positions as recorded");
        assert!(all > 0 && same == all);
    }

    #[test]
    fn a_line_is_unpacked() {
        let pixels: Vec<u16> = (0..PHASE_WIDTH).map(|i| (i * 397 % 1024) as u16).collect();
        let packed = |p: &[u16]| {
            let low = p.iter().rev().fold(0, |low, v| (low << 2) | (v & 3) as u8);
            [(p[0] >> 2) as u8, (p[1] >> 2) as u8, (p[2] >> 2) as u8, (p[3] >> 2) as u8, low]
        };
        let line: Vec<u8> = pixels.chunks(4).flat_map(packed).collect();
        let mut out = vec![0; PHASE_WIDTH * 2];
        unpack_line(&line, &mut out);
        assert_eq!(out, pixels.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>());
    }

    #[test]
    fn a_new_scene_is_noticed_without_phase_images() {
        let mut watch = Watch::default();
        assert!((0..20).all(|_| !watch.lost(Some(1.0))));
        assert!(!watch.lost(Some(1.5)) && !watch.lost(Some(1.0)), "one frame is not enough");
        assert_eq!([1.5; 3].map(|v| watch.lost(Some(v))), [false, false, true]);
        assert_eq!([None, Some(1.0)].map(|v| watch.lost(v)), [false, false]);
    }
}
