//! Photos from raw frames that the caller has: from a stream for photos, or from beside a
//! preview or a recording. The processors take jobs of several programs in turn, so this runs
//! beside a stream.

use crate::{
    photo::{check, processors, rehearse, send, DEVELOPER, FINISHER},
    stock::{bps::bps, still::still, video::Controls, Picture, Tree},
    titan170::shot,
    Error, IspSettings, Result,
};
use parfocal_v4l2::{Converter, DmaBuf, PixelFormat};
use std::{
    os::fd::{AsFd, AsRawFd},
    time::Duration,
};

/// How to make a photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// From one raw frame.
    Single,
}

/// The longest time for a job, which takes 0.1 s. The driver itself gives up earlier.
const PATIENCE: Duration = Duration::from_secs(3);

pub struct Developer {
    tree: Tree,
    raw: PixelFormat,
    picture: Picture,
}

impl Developer {
    /// `tuning` is the content of `NAME-photo.tree`, and `raw` describes the frames. Returns
    /// the format of the photos, too.
    pub fn open(tuning: &[u8], raw: PixelFormat) -> Result<(Self, PixelFormat)> {
        let tree = Tree::parse(tuning)?;
        let (_, _, developed, format) = processors(raw)?;
        let picture = Picture { width: raw.width, height: raw.height, passes: developed.len() };
        rehearse(&tree, picture)?;
        Ok((Self { tree, raw, picture }, format))
    }

    /// Make a photo from raw frames, oldest first, each with the settings that it was taken
    /// with. This blocks until the photo is finished. All other memory is free again then.
    pub fn make(&mut self, frames: &[(&DmaBuf, IspSettings)], kind: Kind) -> Result<DmaBuf> {
        let Kind::Single = kind;
        let (raw, settings) = frames.last().ok_or_else(|| Error::Unsupported("a photo without a frame".into()))?;
        self.single(raw, settings)
    }

    fn single(&self, raw: &DmaBuf, settings: &IspSettings) -> Result<DmaBuf> {
        let shot = shot(settings);
        let (developer, finisher, developed, format) = processors(self.raw)?;
        let developed = allocate(&developed)?;
        let photo = allocate(&[format.size])?;
        let raw = [(raw, self.raw.stride * self.raw.height)];
        Step::new(developer, DEVELOPER)?.run(&bps(&self.tree, &shot)?, &raw, &parts(&developed))?;
        let controls = still(&self.tree, &shot, self.picture)?;
        Step::new(finisher, FINISHER)?.run(&controls, &parts(&developed), &parts(&photo))?;
        Ok(photo.into_iter().next().expect("one was allocated").0)
    }
}

/// Memory with the bytes that count of it.
type Memory = Vec<(DmaBuf, u32)>;

fn allocate(sizes: &[u32]) -> Result<Memory> {
    sizes.iter().map(|size| Ok((DmaBuf::allocate(*size as usize)?, *size))).collect()
}

fn parts(memory: &Memory) -> Vec<(&DmaBuf, u32)> {
    memory.iter().map(|(buffer, size)| (buffer, *size)).collect()
}

/// A processor that does one kind of job.
struct Step {
    converter: Converter,
    name: &'static str,
}

impl Step {
    fn new(mut converter: Converter, name: &'static str) -> Result<Self> {
        converter.start(1, 1)?;
        Ok(Self { converter, name })
    }

    /// Do a job and wait for its end.
    fn run(&mut self, controls: &Controls, from: &[(&DmaBuf, u32)], to: &[(&DmaBuf, u32)]) -> Result<()> {
        send(&self.converter, controls)?;
        self.converter.run((0, from), (0, to), 0)?;
        let mut fd = libc::pollfd { fd: self.converter.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
        loop {
            // SAFETY: `fd` is one pollfd and outlives the call.
            let ready = unsafe { libc::poll(&mut fd, 1, PATIENCE.as_millis() as i32) };
            if let Some(good) = self.converter.finish()? {
                return check(good, self.name);
            }
            // A signal can end the wait early.
            if ready == 0 {
                return Err(Error::Unsupported(format!("{} does not finish", self.name)));
            }
        }
    }
}
