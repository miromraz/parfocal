//! Photos while a stream runs. Its newest raw frames wait here, so that a photo shows the moment
//! when somebody asked for it. A thread develops it, and the stream goes on.

use crate::stream::isp_settings;
use parfocal_3a::{Processing, Tuning};
use parfocal_pipeline::{
    choice::Plan,
    developer::Developer,
    HardwareIspBackend,
};
use parfocal_softisp::output_format;
use parfocal_v4l2::{DmaBuf, Frame, PixelFormat, Rect};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Seek, Write},
    os::fd::{FromRawFd, OwnedFd},
    sync::Arc,
    thread::{self, JoinHandle},
};

/// Buffers for raw frames, and how many of them the driver needs to miss none.
pub(crate) const RAWS: u32 = 5;
const CAPTURING: usize = 3;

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
    /// Made twice as wide and high after the noise was gone.
    pub enlarged: bool,
    /// Start of the frame, in CLOCK_MONOTONIC.
    pub timestamp_ns: i64,
}

/// Gets the photo, or why there is none. It runs in some thread and must not wait.
pub type Reply = Box<dyn FnOnce(io::Result<Photo>) + Send>;

/// The number of pixels that somebody wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Size {
    #[default]
    Normal,
    /// All pixels of a sensor that has four of them for each colour filter. The stream stops for
    /// it. In little light a normal photo is better, and gets enlarged.
    Full,
}

#[derive(Default)]
pub(crate) struct Photos {
    tuning: Option<Arc<[u8]>>,
    wanted: Option<(Reply, bool)>,
    /// Somebody else has it while a photo with all pixels is in the works, which needs a lot of
    /// memory.
    alone: Arc<()>,
    /// Oldest first.
    held: VecDeque<(Frame, Processing)>,
    /// The raw frame that the thread reads.
    lent: Option<u32>,
    worker: Option<JoinHandle<()>>,
}

/// What a stream knows about its frames.
pub(crate) struct Taken<'a> {
    pub tuning: Option<&'a Tuning>,
    pub line_ns: f64,
    pub shown: Rect,
}

impl Photos {
    pub fn new(tuning: Option<Arc<[u8]>>) -> Self {
        Self { tuning, ..Default::default() }
    }

    pub fn busy(&self) -> bool {
        self.wanted.is_some() || self.worker.is_some() || Arc::strong_count(&self.alone) > 1
    }

    /// `enlarge`: with twice the width and height. The caller checks `busy`.
    pub fn ask(&mut self, reply: Reply, enlarge: bool) {
        self.wanted = Some((reply, enlarge));
    }

    /// This is busy until the result is gone.
    pub fn reserve(&self) -> Arc<()> {
        self.alone.clone()
    }

    /// The stream starts over with other buffers. A photo in the thread still gets finished.
    pub fn forget_frames(&mut self) {
        self.held.clear();
        self.lent = None;
    }

    pub fn advance(
        &mut self,
        capture: &mut impl HardwareIspBackend,
        used: impl Fn(u32) -> Processing,
        taken: Taken,
    ) -> io::Result<()> {
        if self.worker.take_if(|w| w.is_finished()).is_some() {
            if let Some(index) = self.lent.take() {
                capture.give_raw(index).map_err(io::Error::other)?;
            }
        }
        while let Some(frame) = capture.take_raw().map_err(io::Error::other)? {
            self.held.push_back((frame, used(frame.sequence)));
            if self.held.len() + CAPTURING + usize::from(self.lent.is_some()) > RAWS as usize {
                let oldest = self.held.pop_front().map(|(frame, _)| frame.index);
                oldest.map_or(Ok(()), |index| capture.give_raw(index)).map_err(io::Error::other)?;
            }
        }
        if self.wanted.is_none() {
            return Ok(());
        }
        let Some((raw, _, buffers)) = capture.raw_frames() else {
            let (reply, _) = self.wanted.take().unwrap();
            reply(Err(io::Error::new(io::ErrorKind::Unsupported, "no raw frames beside this stream")));
            return Ok(());
        };
        let Some((frame, used)) = self.held.pop_back() else { return Ok(()) };
        let buffer = buffers[frame.index as usize].try_clone().map_err(io::Error::other)?;
        let (reply, enlarge) = self.wanted.take().unwrap();
        let photo = Raw {
            frame,
            buffer,
            format: raw,
            used,
            tuning: taken.tuning.cloned(),
            line_ns: taken.line_ns,
            shown: taken.shown,
        };
        let data = self.tuning.clone().unwrap_or_default();
        self.lent = Some(frame.index);
        self.worker = Some(
            thread::Builder::new().name("parfocal-photo".into()).spawn(move || reply(photo.develop(&data, enlarge)))?,
        );
        Ok(())
    }
}

/// A raw frame and all that a photo of it needs.
pub(crate) struct Raw {
    pub frame: Frame,
    pub buffer: DmaBuf,
    pub format: PixelFormat,
    pub used: Processing,
    pub tuning: Option<Tuning>,
    pub line_ns: f64,
    pub shown: Rect,
}

impl Raw {
    /// `stock` is the manufacturer's tuning for this size.
    pub fn develop(self, stock: &[u8], enlarge: bool) -> io::Result<Photo> {
        let Self { frame, buffer, format: raw, used, tuning, line_ns, mut shown } = self;
        let whole = Rect { left: 0, top: 0, width: raw.width, height: raw.height };
        let settings = isp_settings(tuning.as_ref(), &used, line_ns, (whole, None));
        let (mut developer, mut format) = Developer::open(stock, None, raw).map_err(io::Error::other)?;
        if enlarge {
            format = developer.enlarge().map_err(io::Error::other)?;
            let Rect { left, top, width, height } = shown;
            shown = Rect { left: 2 * left, top: 2 * top, width: 2 * width, height: 2 * height };
        }
        let picture = developer.make(&[(&buffer, settings)], &Plan::single()).map_err(io::Error::other)?;
        Ok(Photo {
            picture: copy(&picture, format)?,
            format: output_format(format.width, format.height, format.fourcc)?,
            shown,
            exposure_us: f64::from(used.exposure.lines) * line_ns / 1000.0,
            gain: used.exposure.gain * used.digital_gain,
            frames: 1,
            enlarged: enlarge,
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
