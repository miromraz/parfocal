//! The processor for noise, sharpness and tones (IPE) in Titan 170, behind the image
//! processor (IFE). It compares each frame with the one before, so noise averages out.
//! The motion estimator (LRME) tells it what moved between them.
//!
//! Both are converters from memory to memory. The driver is not in mainline yet.

use crate::{
    stock::{
        video::{Video, TF_RESET},
        Shot, Tree,
    },
    Error, Result,
};
use parfocal_v4l2::{Converter, DmaBuf, FourCc, Frame, PixelFormat, Planes};
use std::{
    collections::VecDeque,
    fs,
    os::fd::{AsFd, BorrowedFd},
    path::PathBuf,
};

/// Names of the video nodes.
const PROCESSOR: &str = "qcom-icp-ipe-video";
const ESTIMATOR: &str = "qcom-lrme";
const PAGE: u32 = 4096;
const NV12: FourCc = FourCc(u32::from_le_bytes(*b"NV12"));

/// A picture size that the processor has a program for, with the smaller copies that the
/// image processor stores behind the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Program {
    /// Of its input. The output can have a few more lines, without meaning.
    pub size: (u32, u32),
    /// Bytes of the copies with a quarter and a sixteenth of the width.
    copies: [u32; 2],
    /// The copy in which the estimator looks for motion, and its size in pixels.
    compared: (usize, (u32, u32)),
}

const PREVIEW: Program = Program { size: (1440, 1080), copies: [1536 * 136, 384 * 36], compared: (0, (360, 270)) };
const VIDEO: Program = Program { size: (1920, 1088), copies: [1920 * 136, 576 * 36], compared: (1, (120, 68)) };

impl Program {
    /// The smallest that needs no enlarging.
    pub fn covering(size: (u32, u32)) -> Option<Self> {
        [PREVIEW, VIDEO].into_iter().find(|p| p.size.0 >= size.0 && p.size.1 >= size.1)
    }

    fn picture(&self) -> u32 {
        self.size.0 * self.size.1 * 3 / 2
    }

    /// Where the copies start in the image processor's buffer.
    fn offsets(&self) -> [u32; 2] {
        let first = self.picture().next_multiple_of(PAGE);
        [first, (first + self.copies[0]).next_multiple_of(PAGE)]
    }

    /// Bytes of a buffer with the picture and both copies.
    pub fn room(&self) -> u32 {
        self.offsets()[1] + self.copies[1]
    }
}

struct Job {
    frame: Frame,
    shot: Shot,
    /// It shows another part of the scene than the frame before, so they do not compare.
    cut: bool,
    motion: Motion,
}

enum Motion {
    /// Its copies are not in place.
    Waiting,
    /// The estimator compares it with this frame.
    Estimating(u32),
    /// What moved since that frame, or nothing to go by.
    Known(Option<(u32, Vec<u8>)>),
}

pub(crate) struct Ipe {
    program: Program,
    processor: Converter,
    estimator: Converter,
    settings: Video,
    /// The image processor's buffers, and the two copies of the picture in each.
    inputs: Vec<(DmaBuf, [DmaBuf; 2])>,
    outputs: Vec<DmaBuf>,
    /// With its content's length, which is less than whole pages.
    vectors: (DmaBuf, u32),
    /// Bytes of an output buffer.
    size: u32,
    /// Outputs that nobody uses.
    free: VecDeque<u32>,
    /// Oldest first. The processor works on the first one.
    jobs: VecDeque<Job>,
    /// The output of the running job.
    target: u32,
    /// Buffer and number of the newest frame with copies.
    last: Option<(u32, u32)>,
    /// The frame that the processor remembers.
    remembered: Option<u32>,
}

/// What became free or finished.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Done {
    /// The image processor can fill this buffer again.
    pub input: u32,
    /// `index` names an output.
    pub frame: Frame,
}

impl Ipe {
    /// Whether this phone has the processor.
    pub fn exists() -> bool {
        node(PROCESSOR).is_some() && node(ESTIMATOR).is_some()
    }

    /// Returns the format of the output, too.
    pub fn open(program: Program, tree: Tree) -> Result<(Self, PixelFormat)> {
        let settings = Video::new(tree, program.size)?;
        let (processor, [input, output]) = converter(PROCESSOR, program.size, FourCc(0), 0)?;
        let compared = program.copies[program.compared.0];
        let (estimator, [pair, vectors]) = converter(ESTIMATOR, program.compared.1, FourCc(0), 0)?;
        let sizes = [program.picture(), program.copies[0], program.copies[1]];
        let fits = (input.width, input.height) == program.size
            && input.sizes == sizes
            && output.width == program.size.0
            && output.height >= program.size.1
            && output.sizes == [output.stride * output.height * 3 / 2]
            && pair.sizes == [compared; 2]
            && vectors.sizes.len() == 1;
        if !fits {
            return Err(Error::Unsupported(format!("unknown formats {input:?} {output:?} {pair:?} {vectors:?}")));
        }

        let size = output.sizes[0];
        let format =
            PixelFormat { width: output.width, height: output.height, fourcc: NV12, stride: output.stride, size };
        let ipe = Self {
            program,
            processor,
            estimator,
            settings,
            inputs: vec![],
            outputs: vec![],
            vectors: (DmaBuf::allocate(vectors.sizes[0] as usize)?, vectors.sizes[0]),
            size,
            free: VecDeque::new(),
            jobs: VecDeque::new(),
            target: 0,
            last: None,
            remembered: None,
        };
        Ok((ipe, format))
    }

    /// Get ready for frames in `inputs`, buffers with `Program::room` bytes.
    pub fn allocate(&mut self, inputs: &[DmaBuf], outputs: u32) -> Result<()> {
        if inputs.iter().any(|b| b.size() < self.program.room() as usize) {
            return Err(Error::Unsupported("no room for the smaller copies of the picture".into()));
        }
        let memory = |size: u32| DmaBuf::allocate(size as usize);
        let [quarter, sixteenth] = self.program.copies;
        for input in inputs {
            self.inputs.push((input.try_clone()?, [memory(quarter)?, memory(sixteenth)?]));
        }
        for _ in 0..outputs {
            self.outputs.push(memory(self.size)?);
        }
        self.processor.start(inputs.len() as u32, outputs)?;
        Ok(self.estimator.start(inputs.len() as u32, 1)?)
    }

    pub fn outputs(&self) -> &[DmaBuf] {
        &self.outputs
    }

    /// Nobody uses this output any more.
    pub fn give(&mut self, output: u32) -> Result<()> {
        self.free.push_back(output);
        // A frame may have waited for it.
        self.process()
    }

    /// Process a frame of the image processor. Leave its buffer alone until it is `Done`.
    pub fn take(&mut self, frame: Frame, shot: Shot, cut: bool) {
        self.jobs.push_back(Job { frame, shot, cut, motion: Motion::Waiting });
    }

    /// Readable when `advance` has something to do.
    pub fn poll_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        [&self.processor, &self.estimator].into_iter().filter(|c| c.busy()).map(|c| c.as_fd())
    }

    /// Move all jobs along. Call it again until it returns nothing.
    pub fn advance(&mut self) -> Result<Option<Done>> {
        if let Some(good) = self.estimator.finish()? {
            self.estimated(good)?;
        }
        let mut done = None;
        if let Some(good) = self.processor.finish()? {
            let Some(Job { frame, .. }) = self.jobs.pop_front() else { unreachable!("it works on the first job") };
            self.remembered = good.then_some(frame.sequence);
            done = Some(Done {
                input: frame.index,
                frame: Frame { index: self.target, bytes_used: self.size, corrupt: !good, ..frame },
            });
        }
        // The processor first, because a frame's copies have to stay until it is done.
        self.process()?;
        self.estimate()?;
        // The next frame may need no estimate.
        self.process()?;
        Ok(done)
    }

    fn estimated(&mut self, good: bool) -> Result<()> {
        for job in &mut self.jobs {
            if let Motion::Estimating(since) = job.motion {
                // SAFETY: the estimator is done and gets the buffer again only in `estimate`.
                let vectors = unsafe { self.vectors.0.map()? }[..self.vectors.1 as usize].to_vec();
                job.motion = Motion::Known(good.then_some((since, vectors)));
            }
        }
        Ok(())
    }

    /// Put the copies of the next frame in place and look for motion in it.
    ///
    /// The copies stay in the memory that belongs to the frame's buffer. They are replaced
    /// when the buffer comes back with a new frame. By then the processor is done with the
    /// old one, and so is the estimator, because it is idle here.
    fn estimate(&mut self) -> Result<()> {
        if self.estimator.busy() {
            return Ok(());
        }
        let Some(job) = self.jobs.iter_mut().find(|j| matches!(j.motion, Motion::Waiting)) else { return Ok(()) };
        let index = job.frame.index;
        let (picture, copies) = &self.inputs[index as usize];
        {
            // SAFETY: the image processor gets the buffer back only after this job.
            let picture = unsafe { picture.map()? };
            for (copy, (offset, size)) in copies.iter().zip(self.program.offsets().into_iter().zip(self.program.copies))
            {
                // SAFETY: no device uses these copies, see above.
                unsafe { copy.write(&picture[offset as usize..][..size as usize])? };
            }
        }
        let before = self.last.replace((index, job.frame.sequence)).filter(|(old, _)| *old != index && !job.cut);
        job.motion = Motion::Known(None);
        if let Some((old, since)) = before {
            let which = self.program.compared.0;
            let size = self.program.copies[which];
            let pair = [(&copies[which], size), (&self.inputs[old as usize].1[which], size)];
            let vectors = [(&self.vectors.0, self.vectors.1)];
            self.estimator.run((index, &pair), (0, &vectors), job.frame.timestamp_ns)?;
            job.motion = Motion::Estimating(since);
        }
        Ok(())
    }

    /// Start the oldest job when all is ready for it.
    fn process(&mut self) -> Result<()> {
        if self.processor.busy() {
            return Ok(());
        }
        let Some(Job { frame, shot, motion: Motion::Known(motion), .. }) = self.jobs.front_mut() else { return Ok(()) };
        let Some(&target) = self.free.front() else { return Ok(()) };
        // The vectors only help if the processor remembers the frame that they start from.
        let vectors = motion.take().filter(|(since, _)| Some(*since) == self.remembered).map(|(_, vectors)| vectors);
        let mut controls = self.settings.controls(frame.sequence.wrapping_add(1), shot, vectors.as_deref())?;
        if vectors.is_none() {
            controls.push((TF_RESET, vec![0; 4]));
        }
        let controls: Vec<_> = controls.iter().map(|(id, data)| (*id, &data[..])).collect();
        self.processor.set_controls(&controls)?;
        let (picture, copies) = &self.inputs[frame.index as usize];
        let input = [
            (picture, self.program.picture()),
            (&copies[0], self.program.copies[0]),
            (&copies[1], self.program.copies[1]),
        ];
        let output = [(&self.outputs[target as usize], self.size)];
        self.processor.run((frame.index, &input), (target, &output), frame.timestamp_ns)?;
        self.free.pop_front();
        self.target = target;
        Ok(())
    }
}

/// Open the converter with this name for an input of this size and format. A stride of 0
/// leaves that to the driver.
pub(crate) fn converter(
    name: &str,
    (width, height): (u32, u32),
    fourcc: FourCc,
    stride: u32,
) -> Result<(Converter, [Planes; 2])> {
    let path = node(name).ok_or_else(|| Error::Unsupported(format!("no video node is called {name}")))?;
    Ok(Converter::open(&path, Some(PixelFormat { width, height, fourcc, stride, size: 0 }))?)
}

/// The device file of a video node.
fn node(name: &str) -> Option<PathBuf> {
    let all = fs::read_dir("/sys/class/video4linux").ok()?;
    all.flatten()
        .find(|entry| fs::read_to_string(entry.path().join("name")).is_ok_and(|n| n.trim_end() == name))
        .map(|entry| PathBuf::from("/dev").join(entry.file_name()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_cover_the_usual_sizes() {
        let chosen = |w, h| Program::covering((w, h)).map(|p| p.size);
        assert_eq!(chosen(640, 480), Some((1440, 1080)));
        assert_eq!(chosen(1440, 1080), Some((1440, 1080)));
        assert_eq!(chosen(1920, 1080), Some((1920, 1088)));
        assert_eq!((chosen(1600, 1200), chosen(4096, 3072)), (None, None));
        // What the driver of the image processor wants for a picture with its copies.
        assert_eq!((PREVIEW.room(), VIDEO.room()), (2_557_440, 3_416_320));
    }
}
